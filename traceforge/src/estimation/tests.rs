//! Exact analysis of the estimators on the exploration tree.
//!
//! A Knuth trial ends at a leaf with probability `1/w`, where `w` is the product of the
//! out-degrees on the path to the leaf, and then returns `w`. On a given tree, a full traversal
//! that records `w` for every leaf therefore gives the exact distribution of the estimate: its
//! mean is the number of leaves, and its second moment is `Σ w`. Each trial draws its own tree,
//! from the random order of the threads, so the second moment of a trial is the mean of the
//! second moments of the trees, which the mean over the trees of a few traversals approximates.

use std::collections::BTreeMap;
use std::time::Instant;

use super::*;
use crate::thread::{self, ThreadId};
use crate::{channel, nondet, recv_msg_block, send_msg, verify, Nondet};

fn config() -> Config {
    Config::builder().with_seed(1).build()
}

/// The number of trees, with seeds `0..TREES`, of the exact analyses.
const TREES: u64 = 8;

impl<F> Explorer<F>
where
    F: Fn() + Send + Sync + 'static,
{
    /// Pushes, for every complete or blocked leaf below `node`, the weight of its path.
    fn leaf_weights(&mut self, node: &Node, weight: f64, weights: &mut Vec<f64>) {
        if node.is_leaf() {
            if !matches!(node.snapshot.leaf, Leaf::Inconsistent) {
                weights.push(weight);
            }
            return;
        }
        let children = self.children(node);
        let weight = weight * children.len() as f64;
        for child in &children {
            let child = self.materialize(node, child);
            self.leaf_weights(&child, weight, weights);
        }
    }
}

/// The exact distribution of Knuth's estimate of `execs + blocked` on each of `TREES` trees.
struct Knuth {
    /// The weights of the leaves of each tree.
    trees: Vec<Vec<f64>>,
}

impl Knuth {
    fn of<F>(f: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        let trees: Vec<Vec<f64>> = with_explorer(config(), f, |explorer, _| {
            (0..TREES)
                .map(|seed| {
                    let root = explorer.root(seed);
                    let mut weights = Vec::new();
                    explorer.leaf_weights(&root, 1.0, &mut weights);
                    weights
                })
                .collect()
        });
        assert!(
            trees.iter().all(|t| t.len() == trees[0].len()),
            "trees with different numbers of leaves"
        );
        Self { trees }
    }

    fn leaves(&self) -> f64 {
        self.trees[0].len() as f64
    }

    fn second_moment(&self) -> f64 {
        mean(&self.second_moments())
    }

    fn second_moments(&self) -> Vec<f64> {
        self.trees.iter().map(|t| t.iter().sum()).collect()
    }

    /// Standard deviation of one trial, relative to the mean.
    fn cv(&self) -> f64 {
        self.relative(self.second_moment())
    }

    /// The smallest and the largest relative standard deviation of one trial on a tree.
    fn cv_range(&self) -> (f64, f64) {
        let cvs = self.second_moments().into_iter().map(|m| self.relative(m));
        cvs.fold((f64::INFINITY, 0.0), |(lo, hi), cv| (lo.min(cv), hi.max(cv)))
    }

    fn relative(&self, second_moment: f64) -> f64 {
        (second_moment / self.leaves().powi(2) - 1.0).max(0.0).sqrt()
    }

    /// Probability that one trial returns less than the mean.
    fn p_under(&self) -> f64 {
        let n = self.leaves() * (1.0 - 1e-12);
        let p_under = |t: &Vec<f64>| {
            let p = 1.0 - t.iter().filter(|&&w| w >= n).map(|w| 1.0 / w).sum::<f64>();
            p.max(0.0)
        };
        mean(&self.trees.iter().map(p_under).collect::<Vec<f64>>())
    }
}

/// The estimate of `execs + blocked` of each of `trials` trials, and the executions they ran.
fn trial_estimates<F>(f: F, trials: usize, budget: usize) -> (Vec<f64>, usize)
where
    F: Fn() + Send + Sync + 'static,
{
    with_explorer(config(), f, |explorer, seeds| {
        let estimates = (0..trials)
            .map(|_| {
                let trial = explorer.trial(budget, seeds.next());
                trial.execs + trial.blocked
            })
            .collect();
        (estimates, explorer.executions)
    })
}

fn mean(xs: &[f64]) -> f64 {
    xs.iter().sum::<f64>() / xs.len() as f64
}

/// Sample standard deviation, relative to `of`.
fn sample_cv(xs: &[f64], of: f64) -> f64 {
    let m = mean(xs);
    let var = xs.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (xs.len() as f64 - 1.0);
    var.sqrt() / of
}

fn exhaustive<F>(f: F) -> usize
where
    F: Fn() + Send + Sync + 'static,
{
    let stats = verify(config(), f);
    stats.execs + stats.block
}

// Programs.

/// `threads` threads each choose one of `k` values: a tree in which all leaves are at the
/// same depth and all nodes of a depth have the same out-degree.
fn balanced(threads: usize, k: usize) {
    for _ in 0..threads {
        thread::spawn(move || {
            let _ = (0..k).nondet();
        });
    }
}

/// One non-blocking receive and `n` sends: the "hairbrush" tree of the paper, when the receive
/// runs before the sends.
fn hairbrush(n: usize) {
    let (tx, rx) = channel::Builder::<usize>::new().build();
    for i in 0..n {
        let tx = tx.clone();
        thread::spawn(move || tx.send_msg(i));
    }
    let _ = rx.recv_msg();
}

/// `n` senders and `n` non-blocking receives, by the main thread, which spawns the senders.
fn senders(n: usize) {
    let (tx, rx) = channel::Builder::<usize>::new().build();
    for i in 0..n {
        let tx = tx.clone();
        thread::spawn(move || tx.send_msg(i));
    }
    for _ in 0..n {
        let _ = rx.recv_msg();
    }
}

/// `senders(n)`, with the receives in a thread spawned after the senders, which so tends to
/// run after them.
fn senders_receiver_last(n: usize) {
    let (tx, rx) = channel::Builder::<usize>::new().build();
    for i in 0..n {
        let tx = tx.clone();
        thread::spawn(move || tx.send_msg(i));
    }
    thread::spawn(move || {
        for _ in 0..n {
            let _ = rx.recv_msg();
        }
    });
}

/// `n` senders and `n` blocking receives: `n!` executions.
fn permutations(n: usize, receiver_last: bool) {
    let (tx, rx) = channel::Builder::<usize>::new().build();
    let receive = move || {
        for _ in 0..n {
            let _ = rx.recv_msg_block();
        }
    };
    let spawn_senders = || {
        for i in 0..n {
            let tx = tx.clone();
            thread::spawn(move || tx.send_msg(i));
        }
    };
    if receiver_last {
        spawn_senders();
        thread::spawn(receive);
    } else {
        thread::spawn(receive);
        spawn_senders();
    }
}

#[derive(Clone, PartialEq, Debug)]
enum CoordinatorMsg {
    Init(Vec<ThreadId>),
    Yes,
    No,
}

#[derive(Clone, PartialEq, Debug)]
enum ParticipantMsg {
    Prepare(ThreadId),
    Commit,
    Abort,
}

fn coordinator() {
    let CoordinatorMsg::Init(ps) = recv_msg_block() else {
        panic!()
    };
    ps.iter()
        .for_each(|id| send_msg(*id, ParticipantMsg::Prepare(thread::current().id())));
    let mut num_yes = 0;
    for _ in 0..ps.len() {
        if recv_msg_block::<CoordinatorMsg>() == CoordinatorMsg::Yes {
            num_yes += 1;
        }
    }
    let decision = if num_yes == ps.len() {
        ParticipantMsg::Commit
    } else {
        ParticipantMsg::Abort
    };
    ps.iter().for_each(|id| send_msg(*id, decision.clone()));
}

fn participant() {
    let ParticipantMsg::Prepare(cid) = recv_msg_block() else {
        panic!()
    };
    let response = nondet();
    send_msg(cid, if response { CoordinatorMsg::Yes } else { CoordinatorMsg::No });
    let _: ParticipantMsg = recv_msg_block();
}

/// The two-phase commit of `tests/two_pc.rs`: `2^n * n!` executions.
fn two_pc(n: usize, coordinator_last: bool) {
    let c = (!coordinator_last).then(|| thread::spawn(coordinator));
    let ps: Vec<_> = (0..n).map(|_| thread::spawn(participant)).collect();
    let c = c.unwrap_or_else(|| thread::spawn(coordinator));
    send_msg(
        c.thread().id(),
        CoordinatorMsg::Init(ps.iter().map(|h| h.thread().id()).collect()),
    );
}

// Checks of properties that hold whatever random numbers are drawn.

#[test]
fn knuth_has_no_variance_on_a_balanced_tree() {
    let knuth = Knuth::of(|| balanced(3, 4));
    assert_eq!(knuth.leaves(), 64.0);
    assert!(knuth.cv() < 1e-12, "cv {}", knuth.cv());
    let (estimates, _) = trial_estimates(|| balanced(3, 4), 50, 1);
    assert!(estimates.iter().all(|&e| e == 64.0), "{estimates:?}");
}

/// A failure reports the seed of Must, which a trial sets to its own seed. A trial depends only
/// on its seed, and an estimate with that seed starts with it, so it fails the same way.
#[test]
fn a_failure_reports_a_seed_that_fails_in_the_first_trial() {
    let program = || senders(4);
    for seed in [0, 1, 2] {
        // A trial with `seed`, after other trials.
        let (later, reported) = with_explorer(config(), program, |explorer, seeds| {
            for _ in 0..3 {
                explorer.trial(2, seeds.next());
            }
            let before = explorer.executions;
            let trial = explorer.trial(2, seed);
            let reported = explorer.must.borrow().config().seed;
            ((trial.execs, trial.blocked, explorer.executions - before), reported)
        });
        assert_eq!(reported, seed);
        // The first trial of an estimate with `seed`.
        let config = Config::builder().with_seed(seed).build();
        let first = with_explorer(config, program, |explorer, seeds| {
            let first_seed = seeds.next();
            assert_eq!(first_seed, seed);
            let trial = explorer.trial(2, first_seed);
            (trial.execs, trial.blocked, explorer.executions)
        });
        assert_eq!(later, first, "seed {seed}");
    }
}

// Reports. Run with `cargo test --lib estimation -- --ignored --nocapture`.

/// For each program: the exact count, the relative standard deviation of one Knuth trial
/// (over `TREES` trees, and its range on a tree) and the chance that it underestimates, and the
/// trials and executions that ±20% at 95% would take; then the same, measured, for Knuth and
/// for stochastic enumeration.
#[test]
#[ignore]
fn report_variance() {
    fn row<F>(name: &str, f: F)
    where
        F: Fn() + Send + Sync + Clone + 'static,
    {
        let start = Instant::now();
        let exact = exhaustive(f.clone()) as f64;
        let verify_time = start.elapsed();
        let knuth = Knuth::of(f.clone());
        assert_eq!(knuth.leaves(), exact, "{name}: the tree differs from verify");
        println!("{name}: {exact} executions, verify {verify_time:.2?}");

        let (estimates, executions) = trial_estimates(f.clone(), 2000, 1);
        let per_trial = executions as f64 / 2000.0;
        let trials_needed = (1.96 * knuth.cv() / 0.2).powi(2);
        let (lo, hi) = knuth.cv_range();
        println!(
            "  knuth  {TREES} trees: cv {:>9.2} (per tree {lo:.2}..{hi:.2}), P(under) {:.3}, ±20% needs {:>12.0} trials = {:>14.0} executions",
            knuth.cv(),
            knuth.p_under(),
            trials_needed,
            trials_needed * per_trial,
        );
        println!(
            "  knuth  2000 trials: error {:+7.1}%, sample cv {:>9.2}",
            (mean(&estimates) / exact - 1.0) * 100.0,
            sample_cv(&estimates, exact),
        );
        for budget in [5, 20, 50] {
            let trials = 500;
            let (estimates, executions) = trial_estimates(f.clone(), trials, budget);
            let cv = sample_cv(&estimates, exact);
            let per_trial = executions as f64 / trials as f64;
            let under = estimates.iter().filter(|&&e| e < exact * (1.0 - 1e-9)).count() as f64
                / trials as f64;
            println!(
                "  B={budget:<3}  {trials} trials: error {:+7.1}%, sample cv {cv:>9.2}, P(under) {under:.3}, {per_trial:>6.0} executions/trial, ±20% needs ~{:>12.0} executions",
                (mean(&estimates) / exact - 1.0) * 100.0,
                (1.96 * cv / 0.2).powi(2) * per_trial,
            );
        }
    }
    row("balanced(4, 10)", || balanced(4, 10));
    for n in [10, 20] {
        row(&format!("hairbrush({n})"), move || hairbrush(n));
    }
    for n in [5, 6, 7] {
        row(&format!("senders({n})"), move || senders(n));
        row(&format!("senders_receiver_last({n})"), move || senders_receiver_last(n));
    }
    for n in [5, 6, 7, 8] {
        row(&format!("permutations({n})"), move || permutations(n, false));
        row(&format!("permutations({n}, receiver last)"), move || permutations(n, true));
    }
    for n in [5, 6, 7] {
        row(&format!("two_pc({n})"), move || two_pc(n, false));
        row(&format!("two_pc({n}, coordinator last)"), move || two_pc(n, true));
    }
}

/// For the first choice points of the first execution of the tree of seed 0: the kind of each
/// child and the number of leaves below it.
#[test]
#[ignore]
fn report_spine() {
    fn kind(snapshot: &Snapshot, child: &Child) -> &'static str {
        match child {
            Child::Taken => "taken",
            Child::Other {
                rev: RevisitEnum::BackwardRevisit(_),
                ..
            } => "backward",
            Child::Other { rev, .. } => match snapshot.graph.label(rev.pos()) {
                LabelEnum::RecvMsg(_) => "rf",
                LabelEnum::Choice(_) | LabelEnum::CToss(_) => "nondet",
                _ => "other",
            },
        }
    }
    fn spine<F>(name: &str, f: F, depth: usize)
    where
        F: Fn() + Send + Sync + 'static,
    {
        println!("{name}:");
        with_explorer(config(), f, |explorer, _| {
            let root = explorer.root(0);
            for cursor in 0..depth.min(root.snapshot.stamps.len()) {
                let node = Node {
                    snapshot: root.snapshot.clone(),
                    cursor,
                };
                let children: Vec<String> = explorer
                    .children(&node)
                    .iter()
                    .map(|c| {
                        let child = explorer.materialize(&node, c);
                        let mut weights = Vec::new();
                        explorer.leaf_weights(&child, 1.0, &mut weights);
                        format!("{} {}", kind(&node.snapshot, c), weights.len())
                    })
                    .collect();
                println!("  depth {cursor:>2}: {}", children.join(", "));
            }
        });
    }
    spine("senders(5)", || senders(5), 20);
    spine("senders_receiver_last(5)", || senders_receiver_last(5), 20);
    spine("two_pc(4)", || two_pc(4, false), 30);
    spine("two_pc(4, coordinator last)", || two_pc(4, true), 30);
}

impl<F> Explorer<F>
where
    F: Fn() + Send + Sync + 'static,
{
    /// Returns the number of complete or blocked leaves below `node`, and adds to `parts`,
    /// under the kind of each choice point below `node`, its share of the variance of Knuth's
    /// estimate: `weight * (d * Σ L_c² - L²)`, with `L_c` the leaves below its `d` children.
    fn variance_parts(
        &mut self,
        node: &Node,
        weight: f64,
        parts: &mut BTreeMap<&'static str, f64>,
    ) -> f64 {
        if node.is_leaf() {
            return if matches!(node.snapshot.leaf, Leaf::Inconsistent) { 0.0 } else { 1.0 };
        }
        let children = self.children(node);
        let d = children.len() as f64;
        let kind = choice_kind(&node.snapshot, &children);
        let leaves: Vec<f64> = children
            .iter()
            .map(|c| {
                let child = self.materialize(node, c);
                self.variance_parts(&child, weight * d, parts)
            })
            .collect();
        let total: f64 = leaves.iter().sum();
        let part = weight * (d * leaves.iter().map(|l| l * l).sum::<f64>() - total * total);
        *parts.entry(kind).or_default() += part;
        total
    }
}

fn choice_kind(snapshot: &Snapshot, children: &[Child]) -> &'static str {
    let mut kind = "other";
    for child in children {
        if let Child::Other { rev, .. } = child {
            match (rev, snapshot.graph.label(rev.pos())) {
                (RevisitEnum::BackwardRevisit(_), _) => return "send with backward revisits",
                (_, LabelEnum::RecvMsg(_)) => kind = "receive with other senders",
                (_, LabelEnum::Choice(_) | LabelEnum::CToss(_)) => kind = "nondet",
                _ => {}
            }
        }
    }
    kind
}

/// The share of each kind of choice point in the variance of Knuth's estimate, over `TREES`
/// trees.
#[test]
#[ignore]
fn report_variance_sources() {
    fn sources<F>(name: &str, f: F)
    where
        F: Fn() + Send + Sync + Clone + 'static,
    {
        let parts = with_explorer(config(), f.clone(), |explorer, _| {
            let mut parts = BTreeMap::new();
            for seed in 0..TREES {
                let root = explorer.root(seed);
                explorer.variance_parts(&root, 1.0, &mut parts);
            }
            parts
        });
        let variance = parts.values().sum::<f64>() / TREES as f64;
        let knuth = Knuth::of(f);
        let exact_variance = knuth.second_moment() - knuth.leaves().powi(2);
        assert!((variance - exact_variance).abs() <= 1e-6 * exact_variance.max(1.0));
        let shares: Vec<String> = parts
            .iter()
            .map(|(kind, part)| {
                let share = 100.0 * part / TREES as f64 / variance.max(1e-300);
                format!("{kind} {share:.1}%")
            })
            .collect();
        println!(
            "{name}: {} executions, cv {:.2}: {}",
            knuth.leaves(),
            knuth.cv(),
            shares.join(", ")
        );
    }
    for n in [5, 6] {
        sources(&format!("senders({n})"), move || senders(n));
        sources(&format!("senders_receiver_last({n})"), move || senders_receiver_last(n));
        sources(&format!("permutations({n})"), move || permutations(n, false));
        sources(&format!("permutations({n}, receiver last)"), move || permutations(n, true));
        sources(&format!("two_pc({n})"), move || two_pc(n, false));
        sources(&format!("two_pc({n}, coordinator last)"), move || two_pc(n, true));
    }
}

