//! `estimate` and `stochastic_estimate` on the larger protocols of `two_pc.rs` and
//! `rupaxos.rs`. Run with `cargo test --test estimation_benchmarks -- --ignored --nocapture`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use traceforge::thread::{self, ThreadId};
use traceforge::*;

/// Prints one line per (budget, trials) pair: the estimate, its error against `exact` if
/// known, its standard error, the time it predicts for a sequential `verify`, and the
/// executions and time it took.
fn report<F>(name: &str, config: fn() -> Config, f: F, exact: Option<f64>, runs: &[(usize, usize)])
where
    F: Fn() + Send + Sync + Clone + 'static,
{
    for &(budget, trials) in runs {
        let start = Instant::now();
        let est = stochastic_estimate(config(), f.clone(), trials, budget);
        let error = exact.map_or(String::new(), |x| {
            format!(" ({:+6.1}%)", (est.total() / x - 1.0) * 100.0)
        });
        println!(
            "{name}: budget {budget:>3} trials {trials:>5}: estimate {:>14.0}{error}, std error {:>5.1}%, sequential verify {:.1?}, {:>8} executions, {:.2?}",
            est.total(),
            est.std_error / est.total() * 100.0,
            est.sequential_verify_time,
            est.executions,
            start.elapsed(),
        );
    }
}

fn report_verify<F>(name: &str, config: fn() -> Config, f: F) -> f64
where
    F: Fn() + Send + Sync + 'static,
{
    let start = Instant::now();
    let stats = verify(config(), f);
    let total = (stats.execs + stats.block) as f64;
    println!(
        "{name}: verify: {} execs, {} blocked, {:.2?}",
        stats.execs,
        stats.block,
        start.elapsed()
    );
    total
}

/// One of the estimates of [`repeated`].
struct Run {
    total: f64,
    execs: f64,
    std_error: f64,
    executions: usize,
    secs: f64,
}

/// Runs `reps` independent estimates, with seeds `1..=reps`, on all cores.
fn repeated<F>(f: &F, budget: usize, trials: usize, reps: usize) -> Vec<Run>
where
    F: Fn() + Send + Sync + Clone + 'static,
{
    let next = AtomicUsize::new(0);
    let runs = Mutex::new(Vec::with_capacity(reps));
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..threads.min(reps) {
            s.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed >= reps {
                    break;
                }
                let config = Config::builder()
                    .with_cons_type(ConsType::FIFO)
                    .with_seed(seed as u64 + 1)
                    .build();
                let start = Instant::now();
                let est = stochastic_estimate(config, f.clone(), trials, budget);
                runs.lock().unwrap().push(Run {
                    total: est.total(),
                    execs: est.execs,
                    std_error: est.std_error,
                    executions: est.executions,
                    secs: start.elapsed().as_secs_f64(),
                });
            });
        }
    });
    runs.into_inner().unwrap()
}

/// Prints, for each (budget, trials), how `reps` independent estimates spread
/// around the exact counts `(execs, blocked)`: the 10th, 50th and 90th percentiles of the
/// error, the share of estimates within ±20% (of all executions, and of the complete ones
/// alone), the share whose 95% confidence interval contains the exact count, the error of the
/// mean of all estimates, and the executions and time of one estimate, with all of them
/// running at once.
fn evaluate<F>(name: &str, f: F, exact: (f64, f64), runs: &[(usize, usize)], reps: usize)
where
    F: Fn() + Send + Sync + Clone + 'static,
{
    let (exact_execs, exact_blocked) = exact;
    let exact_total = exact_execs + exact_blocked;
    println!("{name}: {exact_total} executions ({exact_execs} complete, {exact_blocked} blocked)");
    for &(budget, trials) in runs {
        let runs = repeated(&f, budget, trials, reps);
        let n = runs.len() as f64;
        let share = |pred: &dyn Fn(&Run) -> bool| {
            runs.iter().filter(|r| pred(r)).count() as f64 / n * 100.0
        };
        let mut errors: Vec<f64> = runs.iter().map(|r| r.total / exact_total - 1.0).collect();
        errors.sort_by(f64::total_cmp);
        let pct = |p: f64| errors[((errors.len() - 1) as f64 * p).round() as usize] * 100.0;
        let within = share(&|r| (r.total / exact_total - 1.0).abs() <= 0.2);
        let within_complete = share(&|r| (r.execs / exact_execs - 1.0).abs() <= 0.2);
        // With a tolerance for estimates that are exact but for rounding.
        let covered = share(&|r| {
            (r.total - exact_total).abs() <= 1.96 * r.std_error + 1e-9 * exact_total
        });
        let mean_error = runs.iter().map(|r| r.total).sum::<f64>() / n / exact_total - 1.0;
        let executions = runs.iter().map(|r| r.executions as f64).sum::<f64>() / n;
        let secs = runs.iter().map(|r| r.secs).sum::<f64>() / n;
        println!(
            "  B={budget:<4} T={trials:<5} error p10 {:>+6.0}% p50 {:>+6.0}% p90 {:>+6.0}% | within 20%: {:>3.0}% (complete {:>3.0}%) | CI covers {:>3.0}% | mean {:>+6.1}% | {:>8.0} executions ({:.3}% of verify), {:.1}s concurrent",
            pct(0.1),
            pct(0.5),
            pct(0.9),
            within,
            within_complete,
            covered,
            mean_error * 100.0,
            executions,
            executions / exact_total * 100.0,
            secs,
        );
    }
}

const RUNS: &[(usize, usize)] = &[(1, 1000), (20, 50), (20, 200), (50, 200)];

// Two-phase commit, as in `two_pc.rs`.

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
        match recv_msg_block() {
            CoordinatorMsg::Yes => num_yes += 1,
            CoordinatorMsg::No => (),
            _ => panic!(),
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
    match recv_msg_block() {
        ParticipantMsg::Commit => assert!(response),
        ParticipantMsg::Abort => (),
        _ => panic!(),
    }
}

/// With `coordinator_last`, the coordinator is spawned after the participants, so it tends to
/// run after them: the same executions, explored in a different order.
fn two_pc(num_ps: u32, coordinator_last: bool) {
    let c = (!coordinator_last).then(|| thread::spawn(coordinator));
    let ps: Vec<_> = (0..num_ps).map(|_| thread::spawn(participant)).collect();
    let c = c.unwrap_or_else(|| thread::spawn(coordinator));
    send_msg(
        c.thread().id(),
        CoordinatorMsg::Init(ps.iter().map(|h| h.thread().id()).collect()),
    );
}

fn fifo() -> Config {
    Config::builder().with_cons_type(ConsType::FIFO).build()
}

#[test]
#[ignore]
fn two_pc_estimates() {
    for coordinator_last in [false, true] {
        for n in [5u32, 6, 7, 8, 10] {
            let name = format!("2pc n={n} coordinator_last={coordinator_last}");
            // 2^n * n!, as asserted by `two_pc.rs`.
            let exact = 2f64.powi(n as i32) * (1..=n).map(f64::from).product::<f64>();
            println!("{name}: exact {exact}");
            if n <= 7 {
                let total = report_verify(&name, fifo, move || two_pc(n, coordinator_last));
                assert_eq!(total, exact);
            }
            report(&name, fifo, move || two_pc(n, coordinator_last), Some(exact), RUNS);
        }
    }
}

/// The (budget, trials) pairs of the evaluations, and the number of estimates of each.
const EVALUATION_RUNS: &[(usize, usize)] = &[(1, 1000), (1, 10000), (20, 200), (50, 200), (200, 100)];
const REPS: usize = 40;

#[test]
#[ignore]
fn two_pc_evaluation() {
    for coordinator_last in [false, true] {
        for n in [8u32, 10] {
            let exact = 2f64.powi(n as i32) * (1..=n).map(f64::from).product::<f64>();
            evaluate(
                &format!("2pc n={n} coordinator_last={coordinator_last}"),
                move || two_pc(n, coordinator_last),
                (exact, 0.0),
                EVALUATION_RUNS,
                REPS,
            );
        }
    }
}

// The Paxos-like protocol of `rupaxos.rs` (Fig. 1 and 3 of
// https://doi.org/10.1145/3428278), with its options as parameters, and without its agreement
// check: the check fails with two rounds of the correct protocol, there as here, and checks do
// not change the executions explored, as long as they hold.

type Log = String;

#[derive(Clone, Copy, Debug)]
struct Paxos {
    rounds: usize,
    /// The bug of Fig. 3, with the rounds that `rupaxos.rs` skips to make it manifest.
    buggy: bool,
    /// Each receive takes only the messages of the current phase.
    decompose: bool,
}

impl Paxos {
    fn correct(rounds: usize) -> Self {
        Self {
            rounds,
            buggy: false,
            decompose: false,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
enum Round {
    Ack,
    Propose,
    Promise,
}

#[derive(Clone, PartialEq, Debug)]
enum Message {
    Init(Vec<ThreadId>),
    Prepare { phase: u64, sender: ThreadId },
    Ack { phase: u64, last: u64, log: Log },
    Propose { phase: u64, log: Log },
    Promise { phase: u64, log: Log },
    Fail,
}

struct State {
    paxos: Paxos,
    last: u64,
    phase: u64,
    leader: Option<ThreadId>,
    log: Log,
    step: Option<Round>,
    nodes: Vec<ThreadId>,
    output: Vec<Log>,
}

fn receive(decompose: bool, phase: u64) -> Message {
    if decompose {
        let phase = phase as u32;
        recv_tagged_msg_block(move |_, tag| tag == Some(phase))
    } else {
        recv_msg_block()
    }
}

impl State {
    fn receive(&self) -> Message {
        receive(self.paxos.decompose, self.phase)
    }

    fn send(&self, to: ThreadId, msg: Message) {
        if self.paxos.decompose {
            send_tagged_msg(to, self.phase as u32, msg);
        } else {
            send_msg(to, msg);
        }
    }

    fn broadcast(&self, msg: Message) {
        self.nodes.iter().for_each(|id| self.send(*id, msg.clone()));
    }

    fn leader_of_phase(&self) -> ThreadId {
        match self.phase {
            1 => self.nodes[0],
            2 | 3 => self.nodes[1],
            4 => self.nodes[2],
            _ => panic!(),
        }
    }
}

fn prepare(state: &mut State) {
    if state.leader_of_phase() == thread::current().id() {
        state.broadcast(Message::Prepare {
            phase: state.phase + 1,
            sender: thread::current().id(),
        });
    }
    if let Message::Prepare { phase, sender } = state.receive() {
        if phase >= state.phase {
            if state.paxos.buggy {
                state.last = state.phase;
            }
            state.phase = phase;
            state.leader = Some(sender);
            state.step = Some(Round::Ack);
        }
    }
}

fn ack(state: &mut State) {
    if state.step != Some(Round::Ack) {
        return;
    }
    let leader = state.leader.unwrap();
    let sent = nondet();
    state.send(
        leader,
        if sent {
            Message::Ack {
                phase: state.phase,
                last: state.last,
                log: state.log.clone(),
            }
        } else {
            Message::Fail
        },
    );
    if !sent {
        return;
    }
    if thread::current().id() == leader {
        let mut num_acks = 0;
        let mut log = String::new();
        let mut last_seen = 0;
        for _ in 0..state.nodes.len() {
            if let Message::Ack { phase, last, log: l } = state.receive() {
                if phase == state.phase {
                    num_acks += 1;
                    if last > last_seen {
                        last_seen = last;
                        log = l;
                    }
                }
            }
        }
        if state.phase == 2 || state.phase == 4 {
            assume!(num_acks > state.nodes.len() / 2);
        }
        if num_acks > state.nodes.len() / 2 {
            state.log = format!("{}{}", log, thread::current().id());
            state.step = Some(Round::Propose);
        }
    } else {
        state.step = Some(Round::Propose);
    }
}

fn propose(state: &mut State) {
    if state.step != Some(Round::Propose) {
        return;
    }
    if thread::current().id() == state.leader.unwrap() {
        state.broadcast(Message::Propose {
            phase: state.phase,
            log: state.log.clone(),
        });
    }
    if let Message::Propose { log, .. } = state.receive() {
        state.log = log;
        state.step = Some(Round::Promise);
        if !state.paxos.buggy {
            state.last = state.phase;
        }
    }
}

fn promise(state: &mut State) {
    if state.step != Some(Round::Promise) {
        return;
    }
    state.broadcast(Message::Promise {
        phase: state.phase,
        log: state.log.clone(),
    });
    let mut num_proms = 0;
    for _ in 0..state.nodes.len() {
        if let Message::Promise { .. } = state.receive() {
            num_proms += 1;
        }
    }
    if num_proms > state.nodes.len() / 2 {
        state.output.push(state.log.clone());
    }
}

fn fsm(paxos: Paxos) -> Vec<Log> {
    let Message::Init(nodes) = receive(paxos.decompose, 0) else {
        assume!(false);
        panic!()
    };
    let mut state = State {
        paxos,
        last: 1,
        phase: 1,
        leader: None,
        log: String::new(),
        step: None,
        nodes,
        output: Vec::new(),
    };
    for round in 0..paxos.rounds {
        let me = thread::current().id();
        let skip = (me == state.nodes[0] && (round == 1 || round == 2))
            || (me == state.nodes[1] && round == 3)
            || (me == state.nodes[2] && round == 0);
        if paxos.buggy && skip {
            continue;
        }
        prepare(&mut state);
        ack(&mut state);
        propose(&mut state);
        promise(&mut state);
    }
    state.output
}

fn rupaxos(paxos: Paxos) {
    let nodes: Vec<_> = (0..3).map(|_| thread::spawn(move || fsm(paxos))).collect();
    let ids: Vec<ThreadId> = nodes.iter().map(|h| h.thread().id()).collect();
    ids.iter().for_each(|id| send_tagged_msg(*id, 0, Message::Init(ids.clone())));
    for h in nodes {
        let _ = h.join();
    }
}

fn fifo_parallel() -> Config {
    Config::builder()
        .with_cons_type(ConsType::FIFO)
        .with_partitioned_parallelization(true)
        .with_partitioned_num_threads(std::thread::available_parallelism().map_or(1, |n| n.get()))
        .build()
}

#[test]
#[ignore]
fn rupaxos_estimates() {
    // The model defines leaders up to phase 4, which three rounds exceed.
    for rounds in [1, 2] {
        let name = format!("rupaxos rounds={rounds}");
        let paxos = Paxos::correct(rounds);
        let exact = report_verify(&name, fifo_parallel, move || rupaxos(paxos));
        let runs = [RUNS, &[(200, 100)]].concat();
        report(&name, fifo, move || rupaxos(paxos), Some(exact), &runs);
    }
}

/// A quick estimate of the size of each variant, to choose the ones that `verify` can count.
#[test]
#[ignore]
fn rupaxos_sizes() {
    let variants = [
        ("correct", Paxos::correct(1)),
        ("correct", Paxos::correct(2)),
        ("decomposed", Paxos { decompose: true, ..Paxos::correct(2) }),
        ("decomposed", Paxos { decompose: true, ..Paxos::correct(3) }),
        ("decomposed", Paxos { decompose: true, ..Paxos::correct(4) }),
        ("buggy", Paxos { buggy: true, ..Paxos::correct(4) }),
        ("buggy decomposed", Paxos { buggy: true, decompose: true, ..Paxos::correct(4) }),
    ];
    for (name, paxos) in variants {
        let start = Instant::now();
        let est = stochastic_estimate(fifo(), move || rupaxos(paxos), 50, 20);
        println!(
            "{name} rounds={}: ~{:.3e} executions ({:.3e} complete), {:.2?}",
            paxos.rounds,
            est.total(),
            est.execs,
            start.elapsed()
        );
    }
}

/// The exact counts of a variant, given by `RUPAXOS` as `rounds[,buggy][,decomposed]`.
#[test]
#[ignore]
fn rupaxos_verify() {
    let spec = std::env::var("RUPAXOS").expect("RUPAXOS=rounds[,buggy][,decomposed]");
    let mut parts = spec.split(',');
    let mut paxos = Paxos::correct(parts.next().unwrap().parse().unwrap());
    for part in parts {
        match part {
            "buggy" => paxos.buggy = true,
            "decomposed" => paxos.decompose = true,
            _ => panic!("unknown option {part}"),
        }
    }
    report_verify(&format!("{paxos:?}"), fifo_parallel, move || rupaxos(paxos));
}

#[test]
#[ignore]
fn rupaxos_evaluation() {
    // From `rupaxos_verify`.
    let variants = [
        (Paxos::correct(1), (1_299.0, 201.0)),
        (Paxos::correct(2), (6_281_830.0, 9_587_836.0)),
        (
            Paxos {
                decompose: true,
                ..Paxos::correct(2)
            },
            (5_489_994.0, 2_643_504.0),
        ),
    ];
    for (paxos, exact) in variants {
        evaluate(
            &format!("{paxos:?}"),
            move || rupaxos(paxos),
            exact,
            EVALUATION_RUNS,
            REPS,
        );
    }
}

/// How close `sequential_verify_time` is to the time of a sequential `verify`, both with the
/// threads in a random order, over 10 estimates. `PROGRAM` picks the program:
/// `2pc7`, `paxos2` or `paxos2-decomposed`. The sequential `verify` of RU-Paxos takes minutes;
/// `VERIFY_EXECUTIONS` and `VERIFY_SECONDS` give its count and time from an earlier run instead.
#[test]
#[ignore]
fn sequential_verify_time_evaluation() {
    fn compare<F>(name: &str, f: F, budget: usize, trials: usize)
    where
        F: Fn() + Send + Sync + Clone + 'static,
    {
        let config = |seed| {
            Config::builder()
                .with_cons_type(ConsType::FIFO)
                .with_policy(SchedulePolicy::Arbitrary)
                .with_seed(seed)
                .build()
        };
        let (count, seconds) = match std::env::var("VERIFY_SECONDS") {
            Ok(s) => {
                let count: f64 = std::env::var("VERIFY_EXECUTIONS")
                    .expect("VERIFY_EXECUTIONS, with VERIFY_SECONDS")
                    .parse()
                    .unwrap();
                (count, s.parse::<f64>().unwrap())
            }
            Err(_) => {
                let start = Instant::now();
                let stats = verify(config(1), f.clone());
                ((stats.execs + stats.block) as f64, start.elapsed().as_secs_f64())
            }
        };
        println!(
            "{name}: sequential verify: {count} executions in {seconds:.1}s, {:.1} µs per execution",
            seconds / count * 1e6
        );
        let error = |x: f64, of: f64| (x / of - 1.0) * 100.0;
        for seed in 1..=10 {
            let start = Instant::now();
            let est = stochastic_estimate(config(seed), f.clone(), trials, budget);
            let time = est.sequential_verify_time.as_secs_f64();
            println!(
                "  seed {seed:>2}: {:>12.0} executions ({:+4.0}%), {:>6.1} µs per execution ({:+4.0}%), sequential verify {:>7.1}s ({:+4.0}%), estimate took {:.1?}",
                est.total(),
                error(est.total(), count),
                time / est.total() * 1e6,
                error(time / est.total(), seconds / count),
                time,
                error(time, seconds),
                start.elapsed(),
            );
        }
    }
    match std::env::var("PROGRAM").expect("PROGRAM=2pc7|paxos2|paxos2-decomposed").as_str() {
        "2pc7" => compare("2pc n=7", || two_pc(7, false), 1, 10_000),
        "paxos2" => compare("rupaxos rounds=2", || rupaxos(Paxos::correct(2)), 200, 100),
        "paxos2-decomposed" => compare(
            "rupaxos rounds=2 decomposed",
            || {
                rupaxos(Paxos {
                    decompose: true,
                    ..Paxos::correct(2)
                })
            },
            200,
            100,
        ),
        other => panic!("unknown program {other}"),
    }
}
