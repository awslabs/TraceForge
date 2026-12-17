//! State-space estimation by Knuth's estimator and stochastic enumeration over the tree
//! explored by `verify` (Balasubramanian et al., "State Space Estimation for DPOR-Based
//! Model Checkers", PLDI 2026). Verification pushes every alternative of an event at the
//! stamp of that event, and stamps grow, so the rqueue at the end of an execution lists the
//! choice points of that execution in the order it met them.
//!
//! The estimators run the threads in a random order (`SchedulePolicy::Arbitrary`), whatever
//! the config says. In left-to-right order, a thread that receives before the messages it
//! could read are sent makes the tree very lopsided, and the estimates very imprecise. In a
//! random order the tree is random too, but every order gives a tree with as many leaves as
//! `verify` explores, so the estimates stay unbiased. One exception: the order changes the
//! values that `sample` draws, so when those values change what the program does, the
//! estimates are of the executions that the values drawn in a random order give.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use rand::seq::index;
use rand::{Rng, SeedableRng};
use rand_pcg::Pcg64Mcg;

use crate::event_label::LabelEnum;
use crate::exec_graph::ExecutionGraph;
use crate::must::Must;
use crate::revisit::RevisitEnum;
use crate::runtime::execution::Execution;
use crate::runtime::thread::continuation::{ContinuationPool, CONTINUATION_POOL};
use crate::{Config, ExplorationMode, SchedulePolicy};

type RQueue = BTreeMap<usize, Vec<RevisitEnum>>;

/// An estimate of the executions that [`crate::verify`] explores.
#[derive(Clone, Debug, Default)]
pub struct Estimate {
    /// Estimated number of complete executions, as in `Stats::execs`.
    pub execs: f64,
    /// Estimated number of blocked executions, as in `Stats::block`.
    pub blocked: f64,
    /// Standard error of `execs + blocked` over the trials.
    pub std_error: f64,
    /// Number of independent trials averaged.
    pub trials: usize,
    /// Number of executions of the program that the estimator ran.
    pub executions: usize,
}

impl Estimate {
    /// Estimated number of executions, complete or blocked.
    pub fn total(&self) -> f64 {
        self.execs + self.blocked
    }
}

/// Estimates the number of executions that `verify` explores with Knuth's estimator: each
/// trial follows one uniformly random path of the exploration tree. Unbiased, but with high
/// variance; for the same number of executions, [`stochastic_estimate`] is more precise on some
/// programs and less on others.
/// Runs the threads in a random order, whatever the schedule policy of `config`.
pub fn estimate<F>(config: Config, f: F, trials: usize) -> Estimate
where
    F: Fn() + Send + Sync + 'static,
{
    stochastic_estimate(config, f, trials, 1)
}

/// Estimates the number of executions that `verify` explores with stochastic enumeration:
/// each trial follows up to `budget` paths of the exploration tree at once. Unbiased; the
/// paper suggests a budget of 20 and a few hundred trials. With `budget = usize::MAX` a single
/// trial explores the whole tree and returns the exact counts. Runs the threads in a random
/// order, whatever the schedule policy of `config`.
pub fn stochastic_estimate<F>(config: Config, f: F, trials: usize, budget: usize) -> Estimate
where
    F: Fn() + Send + Sync + 'static,
{
    assert!(trials > 0, "estimation needs at least one trial");
    assert!(budget > 0, "estimation needs a budget of at least one path");
    let (results, executions) = with_explorer(config, f, |explorer, rng| {
        let results: Vec<(f64, f64)> = (0..trials).map(|_| explorer.trial(budget, rng)).collect();
        (results, explorer.executions)
    });

    let n = trials as f64;
    let execs = results.iter().map(|r| r.0).sum::<f64>() / n;
    let blocked = results.iter().map(|r| r.1).sum::<f64>() / n;
    let mean = execs + blocked;
    let std_error = if trials > 1 {
        let var = results
            .iter()
            .map(|r| (r.0 + r.1 - mean).powi(2))
            .sum::<f64>()
            / (n - 1.0);
        (var / n).sqrt()
    } else {
        0.0
    };
    Estimate {
        execs,
        blocked,
        std_error,
        trials,
        executions,
    }
}

/// Runs `body` with an explorer of `f` under `config`, in a random order of the threads, and
/// the rng that draws the paths.
fn with_explorer<F, R>(
    mut config: Config,
    f: F,
    body: impl FnOnce(&mut Explorer<F>, &mut Pcg64Mcg) -> R,
) -> R
where
    F: Fn() + Send + Sync + 'static,
{
    assert!(
        !config.parallel && !config.partitioned_parallelization,
        "estimation does not support parallel exploration"
    );
    config.mode = ExplorationMode::Verification;
    config.schedule_policy = SchedulePolicy::Arbitrary;
    config.max_iterations = None;
    config.progress_report = usize::MAX;

    let mut rng = Pcg64Mcg::seed_from_u64(config.seed);
    let mut explorer = Explorer {
        must: Rc::new(RefCell::new(Must::new(config, false))),
        f: Arc::new(f),
        executions: 0,
    };
    Must::set_current(Some(explorer.must.clone()));
    let result = CONTINUATION_POOL.set(&ContinuationPool::new(), || body(&mut explorer, &mut rng));
    explorer.must.borrow_mut().run_metrics_at_end();
    result
}

#[derive(Clone, Copy)]
enum Leaf {
    Complete,
    Blocked,
    Inconsistent,
}

/// The end of one execution, with the alternatives that verification would explore later.
struct Snapshot {
    graph: ExecutionGraph,
    rqueue: RQueue,
    /// The keys of `rqueue`, ascending: the choice points of the execution.
    stamps: Vec<usize>,
    leaf: Leaf,
}

/// A node of the exploration tree: the execution of `snapshot`, up to its choice point `cursor`.
struct Node {
    snapshot: Rc<Snapshot>,
    cursor: usize,
}

impl Node {
    fn is_leaf(&self) -> bool {
        self.cursor == self.snapshot.stamps.len()
    }
}

enum Child {
    /// The alternative that the execution of the node took.
    Taken,
    /// The revisit `rev` at `stamp`, after `pin` restricts it to a single alternative.
    Other {
        stamp: usize,
        rev: RevisitEnum,
        pin: Pin,
    },
}

enum Pin {
    None,
    /// One value of a choice, of the several that its revisit explores in turn.
    Choice(usize),
    /// The sample that the revisit reaches after skipping this many.
    Sample(usize),
}

struct Explorer<F> {
    must: Rc<RefCell<Must>>,
    f: Arc<F>,
    executions: usize,
}

impl<F> Explorer<F>
where
    F: Fn() + Send + Sync + 'static,
{
    /// The root of the tree that Must draws from `seed`: its executions run the threads in the
    /// order that the rng of Must draws.
    fn root(&mut self, seed: u64) -> Node {
        self.must.borrow_mut().reset_for_sample(seed);
        Node {
            snapshot: Rc::new(self.run_execution()),
            cursor: 0,
        }
    }

    /// Algorithm S of the paper; returns the estimated complete and blocked executions. Each
    /// trial draws its own tree, so that a tree on which the estimates are poor spoils only the
    /// trials that draw it.
    fn trial(&mut self, budget: usize, rng: &mut Pcg64Mcg) -> (f64, f64) {
        let seed = rng.next_u64();
        let mut level = vec![self.root(seed)];
        let mut weight = 1.0;
        let (mut execs, mut blocked) = (0.0, 0.0);
        loop {
            let n = level.len() as f64;
            let mut pool: Vec<(usize, Child)> = Vec::new();
            for (i, node) in level.iter().enumerate() {
                if node.is_leaf() {
                    match node.snapshot.leaf {
                        Leaf::Complete => execs += weight / n,
                        Leaf::Blocked => blocked += weight / n,
                        Leaf::Inconsistent => {}
                    }
                } else {
                    pool.extend(self.children(node).into_iter().map(|c| (i, c)));
                }
            }
            if pool.is_empty() {
                return (execs, blocked);
            }
            let picked: Vec<usize> = if pool.len() <= budget {
                (0..pool.len()).collect()
            } else {
                index::sample(rng, pool.len(), budget).into_vec()
            };
            weight *= pool.len() as f64 / n;
            let next: Vec<Node> = picked
                .into_iter()
                .map(|k| {
                    let (i, child) = &pool[k];
                    self.materialize(&level[*i], child)
                })
                .collect();
            level = next;
        }
    }

    fn children(&mut self, node: &Node) -> Vec<Child> {
        let snapshot = &node.snapshot;
        let stamp = snapshot.stamps[node.cursor];
        let mut children = vec![Child::Taken];
        for rev in &snapshot.rqueue[&stamp] {
            let other = |pin| Child::Other {
                stamp,
                rev: rev.clone(),
                pin,
            };
            match (rev, snapshot.graph.label(rev.pos())) {
                (RevisitEnum::ForwardRevisit(_), LabelEnum::Choice(ch)) => {
                    children.extend(ch.available().iter().map(|&v| other(Pin::Choice(v))));
                }
                // One alternative for each value not explored yet.
                (RevisitEnum::ForwardRevisit(_), LabelEnum::Sample(s)) => {
                    children.extend((0..s.remaining()).map(|k| other(Pin::Sample(k))));
                }
                // The only revisit that verification can skip when it pops it.
                (RevisitEnum::ForwardRevisit(_), LabelEnum::Inbox(_)) => {
                    if self.apply(snapshot.graph.clone(), stamp, rev.clone()) {
                        children.push(other(Pin::None));
                    }
                }
                _ => children.push(other(Pin::None)),
            }
        }
        children
    }

    fn materialize(&mut self, node: &Node, child: &Child) -> Node {
        let Child::Other { stamp, rev, pin } = child else {
            return Node {
                snapshot: node.snapshot.clone(),
                cursor: node.cursor + 1,
            };
        };
        let mut graph = node.snapshot.graph.clone();
        match (pin, graph.label_mut(rev.pos())) {
            (Pin::Choice(v), LabelEnum::Choice(ch)) => ch.set_available(vec![*v]),
            (Pin::Sample(k), LabelEnum::Sample(s)) => (0..*k).for_each(|_| {
                s.next();
            }),
            (Pin::None, _) => {}
            _ => unreachable!("a pin matches the label of its revisit"),
        }
        let applied = self.apply(graph, *stamp, rev.clone());
        assert!(applied, "revisit {} <= {} does not apply", rev.pos(), rev.rev());
        Node {
            snapshot: Rc::new(self.run_execution()),
            cursor: 0,
        }
    }

    /// Makes `graph`, with `rev` applied, the current graph of Must, with nothing left to
    /// explore after it. Returns false if verification would skip `rev`.
    fn apply(&mut self, graph: ExecutionGraph, stamp: usize, rev: RevisitEnum) -> bool {
        let mut must = self.must.borrow_mut();
        must.load_state_stack(vec![(graph, BTreeMap::from([(stamp, vec![rev])]))]);
        let applied = must.try_revisit();
        must.drain_saved_states();
        must.current_graph_and_rqueue_mut().1.clear();
        applied
    }

    fn run_execution(&mut self) -> Snapshot {
        self.executions += 1;
        let execution = Execution::new(Rc::clone(&self.must));
        Must::begin_execution(&self.must);
        let f = Arc::clone(&self.f);
        execution.run(move || f());

        let leaf = {
            let mut must = self.must.borrow_mut();
            if !must.is_consistent() {
                Leaf::Inconsistent
            } else if must.current_graph_and_rqueue_mut().0.check_blocked().is_some() {
                Leaf::Blocked
            } else {
                Leaf::Complete
            }
        };
        Must::finish_execution(&self.must);

        let mut must = self.must.borrow_mut();
        let (graph, rqueue) = must.current_graph_and_rqueue_mut();
        let graph = std::mem::take(graph);
        let rqueue = std::mem::take(rqueue);
        Snapshot {
            stamps: rqueue.keys().copied().collect(),
            graph,
            rqueue,
            leaf,
        }
    }
}

#[cfg(test)]
mod tests;
