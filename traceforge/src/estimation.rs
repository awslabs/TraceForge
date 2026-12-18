//! Estimates of the number of executions that `verify` explores, without exploring them all.
//!
//! # How `verify` explores
//!
//! Must, the engine of `verify`, holds a stack of states, each an execution graph with a revisit
//! queue: the alternatives left to explore, each under the stamp of the event at which it arises.
//! Stamps grow along an execution. Under the stamp of a receive, there is one alternative for each
//! other send that it could read. Under the stamp of a send, there is one for each earlier receive
//! that could read it instead (a backward revisit), and one that drops it if it is lossy. Under
//! the stamp of a nondet choice or a sample, there is one that tries the next value, and is queued
//! again for the value after.
//!
//! After an execution, Must pops an alternative with the highest stamp and applies it. A forward
//! revisit changes the graph in place: it changes the event, and cuts the events after it. A
//! backward revisit cuts the graph down to a prefix, which can remove events that the remaining
//! alternatives need, so Must first pushes the state on the stack, to come back to it. Then the
//! program runs again: it replays the graph, and goes on to a new execution, which queues its own
//! alternatives, under new and higher stamps. When the queue is empty, Must pops the stack.
//!
//! # The tree
//!
//! This exploration is a tree. A node is an execution up to one of its choice points: a stamp of
//! its queue at its end. Its children are the execution going on as it did, and a new execution
//! for each alternative queued under that stamp, each value of a nondet choice or a sample
//! counting as one (`Pin`). Since Must pops the highest stamp first, it
//! explores everything that a child leads to before the next alternative under the stamp: that
//! is the subtree of the child. The leaves are the executions; `verify` counts the complete and
//! blocked ones.
//!
//! The estimators keep the state that Must holds at the end of each execution that they run, the
//! graph with its queue (a `Snapshot`), and make a node of a snapshot and one of its stamps (a
//! `Node`). The nodes along an execution share its snapshot. A child is computed from a copy of
//! the graph of its parent, by applying its alternative with the code of Must (`try_revisit`)
//! and running the program. So the stack is never needed: the snapshot of the parent plays the
//! role of the state that Must would have pushed.
//!
//! # The estimators
//!
//! Knuth's estimator follows one random path from the root, choosing uniformly among the children
//! of each node, and returns the product of the numbers of children along the path. A leaf is
//! reached with the inverse of that product as probability, so the estimate is unbiased.
//! Stochastic enumeration (Balasubramanian et al., "State Space Estimation for DPOR-Based Model
//! Checkers", PLDI 2026) follows up to `budget` nodes of each depth instead of one, which
//! typically makes a trial less variable but costs more executions. With a budget of 1 it is
//! Knuth's estimator; with an unlimited one, it explores the whole tree. The tree is never
//! built: a trial computes a child only when it picks it.
//!
//! # The order of the threads
//!
//! The estimators run the threads in a random order (`SchedulePolicy::Arbitrary`), whatever
//! the config says. In left-to-right order, a thread that receives before the messages it
//! could read are sent makes the tree very lopsided, and the estimates very imprecise. In a
//! random order the tree is random too, but every order gives a tree with as many leaves as
//! `verify` explores, so the estimates stay unbiased. One exception: the order changes the
//! values that `sample` draws, so when those values change what the program does, the
//! estimates are of the executions that the values drawn in a random order give.
//!
//! # Time
//!
//! An estimate also predicts how long a sequential `verify` would take. The trials time the work
//! that `verify` does for each of their executions, and weight it as they weight the executions.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::seq::index;
use rand::SeedableRng;
use rand_pcg::Pcg64Mcg;

use crate::event_label::LabelEnum;
use crate::exec_graph::ExecutionGraph;
use crate::must::Must;
use crate::revisit::RevisitEnum;
use crate::runtime::execution::Execution;
use crate::runtime::thread::continuation::{ContinuationPool, CONTINUATION_POOL};
use crate::{Config, SchedulePolicy};

/// The revisit queue of Must: the alternatives left to explore, by the stamp of the event at which
/// they arise.
type RQueue = BTreeMap<usize, Vec<RevisitEnum>>;

/// An estimate of the executions that [`crate::verify`] explores.
#[derive(Clone, Debug, Default)]
pub struct Estimate {
    /// Estimated number of complete executions, as in `Stats::execs`.
    pub execs: f64,
    /// Estimated number of blocked executions, as in `Stats::block`.
    pub blocked: f64,
    /// Standard error of `execs + blocked` over the trials. It can understate the error a lot
    /// when rare trials, far above the others, carry much of the estimate.
    pub std_error: f64,
    /// Number of independent trials averaged.
    pub trials: usize,
    /// Number of executions of the program that the estimator ran.
    pub executions: usize,
    /// Estimated time of `verify` exploring sequentially, on one thread, with the threads of the
    /// program in a random order. The trials time the work that `verify` does for each of their
    /// executions (applying the revisit that leads to it, running it, ending it), and weight it
    /// as they weight the executions. Parallel exploration takes less.
    pub sequential_verify_time: Duration,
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
/// Runs the threads in a random order, whatever the schedule policy of `config`, and fails as
/// [`stochastic_estimate`] does.
pub fn estimate<F>(config: Config, f: F, trials: usize) -> Estimate
where
    F: Fn() + Send + Sync + 'static,
{
    stochastic_estimate(config, f, trials, 1)
}

/// Estimates the number of executions that `verify` explores with stochastic enumeration:
/// each trial follows up to `budget` paths of the exploration tree at once. Unbiased; the
/// paper suggests a budget of 20 and a few hundred trials, and large programs can need more.
/// With `budget = usize::MAX`, a single trial explores the whole tree and returns the
/// exact counts, but keeps a whole depth of the tree in memory. Runs the threads in a random
/// order, whatever the schedule policy of `config`.
///
/// Like `verify`, panics if an execution fails. The failure reports a seed: the same estimate,
/// with that seed in `config`, fails in its first trial.
pub fn stochastic_estimate<F>(config: Config, f: F, trials: usize, budget: usize) -> Estimate
where
    F: Fn() + Send + Sync + 'static,
{
    assert!(trials > 0, "estimation needs at least one trial");
    assert!(budget > 0, "estimation needs a budget of at least one path");
    // Independent trials, each estimating the counts and the time from random paths down the
    // tree.
    let (results, executions) = with_explorer(config, f, |explorer, seeds| {
        let results: Vec<TrialEstimate> = (0..trials)
            .map(|_| explorer.trial(budget, seeds.next()))
            .collect();
        (results, explorer.executions)
    });

    // Each trial is unbiased, so their mean is too; their spread gives its standard error.
    let n = trials as f64;
    let execs = results.iter().map(|r| r.execs).sum::<f64>() / n;
    let blocked = results.iter().map(|r| r.blocked).sum::<f64>() / n;
    let seconds = results.iter().map(|r| r.seconds).sum::<f64>() / n;
    let mean = execs + blocked;
    let std_error = if trials > 1 {
        let var = results
            .iter()
            .map(|r| (r.execs + r.blocked - mean).powi(2))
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
        sequential_verify_time: Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX),
    }
}

/// Runs `body` with an explorer of `f` under `config`, in a random order of the threads, and
/// the seeds of the trials.
fn with_explorer<F, R>(
    mut config: Config,
    f: F,
    body: impl FnOnce(&mut Explorer<F>, &mut Seeds) -> R,
) -> R
where
    F: Fn() + Send + Sync + 'static,
{
    assert!(
        !config.parallel && !config.partitioned_parallelization,
        "estimation does not support parallel exploration"
    );
    config.schedule_policy = SchedulePolicy::Arbitrary;
    // Trials end by themselves; no progress reports.
    config.max_iterations = None;
    config.progress_report = usize::MAX;

    let mut seeds = Seeds::new(config.seed);
    let mut explorer = Explorer {
        must: Rc::new(RefCell::new(Must::new(config, false))),
        f: Arc::new(f),
        executions: 0,
    };
    // Must runs the executions of the program, which reaches it, and the stacks for its threads,
    // through these thread-locals.
    Must::set_current(Some(explorer.must.clone()));
    let pool = ContinuationPool::new();
    let result = CONTINUATION_POOL.set(&pool, || body(&mut explorer, &mut seeds));
    // Otherwise the stacks of the pool stay mapped, and many estimates exhaust the mappings
    // that a process can have (`vm.max_map_count`).
    pool.drain_and_free();
    explorer.must.borrow_mut().run_metrics_at_end();
    // As `test` does, so that this Must does not outlive the estimate.
    Must::set_current(None);
    result
}

/// The seeds of the trials of an estimate: the seed of the config, then seeds that SplitMix64
/// derives from it. A trial draws the order of its threads and its paths from its seed, which is
/// the seed that a failure in the trial reports, so an estimate with that seed fails in its
/// first trial.
struct Seeds {
    first: Option<u64>,
    /// The state of SplitMix64.
    state: u64,
}

impl Seeds {
    fn new(seed: u64) -> Self {
        Self {
            first: Some(seed),
            state: seed ^ SEEDS,
        }
    }

    fn next(&mut self) -> u64 {
        self.first.take().unwrap_or_else(|| {
            self.state = self.state.wrapping_add(GOLDEN_GAMMA);
            mix(self.state)
        })
    }
}

/// The increment of SplitMix64: odd, so that its states, and so its outputs, do not repeat for
/// 2^64 steps.
const GOLDEN_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;

/// The output function of SplitMix64: a bijection that mixes the bits of its input well. Seeds
/// are derived with it, rather than drawn from a generator of the kind that they seed, which
/// `rand_core` warns can correlate the generators.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Mixed into a seed before deriving another from it, so that seeds with different roles
/// differ: `SEEDS` for the seeds of the trials of an estimate, and `PATHS` for the rng of the
/// paths of a trial, whose rng of Must takes the seed of the trial itself.
const SEEDS: u64 = 0xD1B5_4A32_D192_ED03;
const PATHS: u64 = 0x8CB9_2BA7_2F3D_8DD7;

/// The estimates of one trial: the complete and blocked executions, and the seconds that a
/// sequential `verify` takes.
struct TrialEstimate {
    execs: f64,
    blocked: f64,
    seconds: f64,
}

/// How an execution ended. `verify` counts complete and blocked executions, and not the ones
/// that the consistency model rules out.
#[derive(Clone, Copy)]
enum Leaf {
    Complete,
    Blocked,
    Inconsistent,
}

/// An execution that has ended, with the alternatives that `verify` would explore after it: the
/// state that Must holds at its end.
struct Snapshot {
    graph: ExecutionGraph,
    rqueue: RQueue,
    /// The keys of `rqueue`, ascending: the choice points of the execution.
    stamps: Vec<usize>,
    leaf: Leaf,
    /// The time that `verify` spends on the execution: applying the revisit that leads to it,
    /// running it and ending it, without the work that only the estimator does.
    time: Duration,
}

/// A node of the tree: the execution of `snapshot` up to its choice point `stamps[cursor]`. The
/// nodes along one execution share its snapshot.
struct Node {
    snapshot: Rc<Snapshot>,
    cursor: usize,
}

impl Node {
    /// Past the last choice point: the execution itself.
    fn is_leaf(&self) -> bool {
        self.cursor == self.snapshot.stamps.len()
    }
}

enum Child {
    /// The execution of the node, continuing as it did: the same snapshot, at the next choice
    /// point.
    Taken,
    /// An alternative that `verify` would explore later: the revisit `rev` at `stamp`, after `pin`
    /// restricts it to a single alternative.
    Other {
        stamp: usize,
        rev: RevisitEnum,
        pin: Pin,
    },
}

/// `verify` explores the values of a nondet choice, or of a sample, with one revisit that it
/// queues again after each value. The estimator makes a child of each value instead, by pinning
/// the revisit to that value.
enum Pin {
    None,
    /// One value of a choice, of the several that its revisit explores in turn.
    Choice(usize),
    /// The sample that the revisit reaches after skipping this many.
    Sample(usize),
}

/// What the trials of an estimate share: Must, which runs the executions, and the program.
struct Explorer<F> {
    must: Rc<RefCell<Must>>,
    f: Arc<F>,
    executions: usize,
}

impl<F> Explorer<F>
where
    F: Fn() + Send + Sync + 'static,
{
    /// The root of the tree that `seed` draws: Must, reseeded with it, draws the order of the
    /// threads in every execution of the trial.
    fn root(&mut self, seed: u64) -> Node {
        // From an empty graph, with the order of the threads drawn from `seed`: the first
        // execution of the program is the root.
        self.must.borrow_mut().reset_for_sample(seed);
        Node {
            snapshot: Rc::new(self.run_execution(Duration::ZERO)),
            cursor: 0,
        }
    }

    /// One trial of stochastic enumeration on the tree that `seed` draws, so that a tree on which
    /// the estimates are poor spoils only the trials that draw it.
    ///
    /// The trial goes down the tree one depth at a time, keeping a level of at most `budget` nodes
    /// of the same depth. `weight` estimates how many nodes the tree has at that depth, so each of
    /// the `n` nodes of the level stands for `weight / n` of them: a leaf adds that many
    /// executions to the estimate, and that many times its own time. The next level is `budget`
    /// children of the level, drawn uniformly, or all of them if there are fewer. It stands for
    /// all the children, so the weight grows by the number of children per node of the level.
    fn trial(&mut self, budget: usize, seed: u64) -> TrialEstimate {
        // The rng that picks the paths; the order of the threads has its own.
        let mut rng = Pcg64Mcg::seed_from_u64(mix(seed ^ PATHS));
        // Start at the root, which stands for itself alone.
        let mut level = vec![self.root(seed)];
        let mut weight = 1.0;
        let (mut execs, mut blocked, mut seconds) = (0.0, 0.0, 0.0);
        loop {
            // Each node of the level stands for `weight / n` nodes of its depth. A leaf, a finished
            // execution, adds that many executions and that much time to the estimate; any other
            // node puts its children in the pool of the next depth.
            let n = level.len() as f64;
            let mut pool: Vec<(usize, Child)> = Vec::new();
            for (i, node) in level.iter().enumerate() {
                if node.is_leaf() {
                    match node.snapshot.leaf {
                        Leaf::Complete => execs += weight / n,
                        Leaf::Blocked => blocked += weight / n,
                        Leaf::Inconsistent => {}
                    }
                    // Its time counts even if the consistency model rules it out: `verify` runs it.
                    seconds += weight / n * node.snapshot.time.as_secs_f64();
                } else {
                    pool.extend(self.children(node).into_iter().map(|c| (i, c)));
                }
            }
            // Only leaves in the level: the trial is done.
            if pool.is_empty() {
                return TrialEstimate {
                    execs,
                    blocked,
                    seconds,
                };
            }
            // Keep `budget` children, drawn uniformly, or all of them if there are fewer.
            let picked: Vec<usize> = if pool.len() <= budget {
                (0..pool.len()).collect()
            } else {
                index::sample(&mut rng, pool.len(), budget).into_vec()
            };
            // They stand for all the children: `pool.len() / n` per node of this depth, on average.
            weight *= pool.len() as f64 / n;
            // Compute the children kept, which runs the program once for each new execution.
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

    /// The children of `node`: its own execution, and each alternative at its choice point.
    fn children(&mut self, node: &Node) -> Vec<Child> {
        let snapshot = &node.snapshot;
        let stamp = snapshot.stamps[node.cursor];
        // First child: the execution goes on as it did.
        let mut children = vec![Child::Taken];
        // Then one child per alternative that `verify` keeps for this choice point.
        for rev in &snapshot.rqueue[&stamp] {
            let other = |pin| Child::Other {
                stamp,
                rev: rev.clone(),
                pin,
            };
            match (rev, snapshot.graph.label(rev.pos())) {
                // A nondet choice: one child per value not tried yet.
                (RevisitEnum::ForwardRevisit(_), LabelEnum::Choice(ch)) => {
                    children.extend(ch.available().iter().map(|&v| other(Pin::Choice(v))));
                }
                // A sample: one child per value not tried yet.
                (RevisitEnum::ForwardRevisit(_), LabelEnum::Sample(s)) => {
                    children.extend((0..s.remaining()).map(|k| other(Pin::Sample(k))));
                }
                // Another set of messages for an inbox, which `verify` skips if it turns out to be
                // inconsistent (the only alternative that it skips): a child only if it applies.
                (RevisitEnum::ForwardRevisit(_), LabelEnum::Inbox(_)) => {
                    if self.apply(snapshot.graph.clone(), stamp, rev.clone()).0 {
                        children.push(other(Pin::None));
                    }
                }
                // A single alternative: another message for a receive to read, possibly one sent
                // later in the execution (a backward revisit), a lost message, the other branch of
                // a Boolean nondet...
                _ => children.push(other(Pin::None)),
            }
        }
        children
    }

    /// Computes `child` of `node`. For an alternative, applies its revisit to the graph of the
    /// node, as `verify` would, and runs the execution that results.
    fn materialize(&mut self, node: &Node, child: &Child) -> Node {
        // The first child is the same execution at its next choice point: nothing to run.
        let Child::Other { stamp, rev, pin } = child else {
            return Node {
                snapshot: node.snapshot.clone(),
                cursor: node.cursor + 1,
            };
        };
        // Any other child is a new execution: the execution of the node up to its choice point,
        // which then takes the alternative. On a copy: the other children need the graph as it is.
        let mut graph = node.snapshot.graph.clone();
        match (pin, graph.label_mut(rev.pos())) {
            // A nondet choice: `v` is the only value left to try.
            (Pin::Choice(v), LabelEnum::Choice(ch)) => ch.set_available(vec![*v]),
            // A sample: skip `k` values, so that the alternative takes the next one.
            (Pin::Sample(k), LabelEnum::Sample(s)) => (0..*k).for_each(|_| {
                s.next();
            }),
            (Pin::None, _) => {}
            _ => unreachable!("a pin matches the label of its revisit"),
        }
        // `children` left out the alternatives that `verify` skips, so this one applies. If it did
        // not, the trial would have counted a child that `verify` never explores: fail rather
        // than bias the estimate.
        let (applied, revisit_time) = self.apply(graph, *stamp, rev.clone());
        assert!(applied, "revisit {} <= {} does not apply", rev.pos(), rev.rev());
        // Run the program to the end of the new execution, a node at its first choice point.
        Node {
            snapshot: Rc::new(self.run_execution(revisit_time)),
            cursor: 0,
        }
    }

    /// Makes `graph`, with `rev` applied, the current graph of Must, with nothing left to
    /// explore after it. Returns whether `verify` would apply `rev` rather than skip it, and the
    /// time that applying it took. Applying `rev` through `Must::try_revisit` makes the child the
    /// execution that `verify` would explore.
    fn apply(&mut self, graph: ExecutionGraph, stamp: usize, rev: RevisitEnum) -> (bool, Duration) {
        let mut must = self.must.borrow_mut();
        // Must holds `graph` with `rev` as its only alternative left, and applies it as `verify`
        // would.
        must.load_state_stack(vec![(graph, BTreeMap::from([(stamp, vec![rev])]))]);
        let start = Instant::now();
        let applied = must.try_revisit();
        let time = start.elapsed();
        // Forget what that leaves for later, the state pushed on the stack before a backward
        // revisit and the next value of a sample: the trial reaches those as other children.
        must.drain_saved_states();
        must.current_graph_and_rqueue_mut().1.clear();
        (applied, time)
    }

    /// Runs the program once: Must replays the prefix in its current graph, then schedules the
    /// threads in a random order. Takes the resulting graph and revisit queue out of Must.
    /// `revisit_time` is the time that applying the revisit that leads to the execution took.
    fn run_execution(&mut self, revisit_time: Duration) -> Snapshot {
        self.executions += 1;
        let start = Instant::now();
        let execution = Execution::new(Rc::clone(&self.must));
        Must::begin_execution(&self.must);
        let f = Arc::clone(&self.f);
        // The threads of the program replay the events of the graph of Must, then go on, in a
        // random order, to the end of the execution, while Must records the alternatives.
        execution.run(move || f());

        // Classify the execution as `verify` counts it.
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
        // End it as `verify` does, which runs the checks of the monitors.
        Must::finish_execution(&self.must);
        let time = revisit_time + start.elapsed();

        // Keep the execution and its alternatives, to compute its children later.
        let mut must = self.must.borrow_mut();
        let (graph, rqueue) = must.current_graph_and_rqueue_mut();
        let graph = std::mem::take(graph);
        let rqueue = std::mem::take(rqueue);
        Snapshot {
            stamps: rqueue.keys().copied().collect(),
            graph,
            rqueue,
            leaf,
            time,
        }
    }
}

#[cfg(test)]
mod tests;
