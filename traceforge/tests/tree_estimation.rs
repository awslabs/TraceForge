//! Tests of `estimate` (Knuth) and `stochastic_estimate` (stochastic enumeration).
//!
//! With an unlimited budget, stochastic enumeration explores the whole exploration tree, so it
//! must return exactly the counts of `verify`: this checks the tree for every kind of choice.

use rand::distr::{Bernoulli, Uniform};
use serial_test::serial;
use traceforge::monitor_types::*;
use traceforge::thread::{self, ThreadId};
use traceforge::*;
use traceforge_macros::monitor;

fn assert_exact<F>(config: Config, f: F)
where
    F: Fn() + Send + Sync + Clone + 'static,
{
    let stats = verify(config.clone(), f.clone());
    let est = stochastic_estimate(config, f, 1, usize::MAX);
    // The weights are ratios, which floating point need not represent exactly.
    assert_eq!(
        (est.execs.round(), est.blocked.round()),
        (stats.execs as f64, stats.block as f64),
        "estimate (execs, blocked) differs from verify"
    );
}

fn default() -> Config {
    Config::builder().with_seed(1).build()
}

/// `n` threads each send one message; the main thread does `n` non-blocking receives.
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

fn srs_rss_rr() {
    let t1 = thread::spawn(move || {
        let _: u32 = recv_msg_block();
        let _: u32 = recv_msg_block();
    });
    let t1id = t1.thread().id();
    let t2 = thread::spawn(move || {
        let m: (ThreadId, u32) = recv_msg_block();
        send_msg(m.0, 2u32);
        send_msg(t1id, 3u32);
    });
    let t2id = t2.thread().id();
    let t3 = thread::spawn(move || {
        send_msg(t2id, (thread::current().id(), 1u32));
        let _: u32 = recv_msg_block();
        send_msg(t1id, 4u32);
    });
    let _ = t1.join();
    let _ = t2.join();
    let _ = t3.join();
}

/// Two senders, one of them sending twice, and three receives.
fn two_senders() {
    let (tx, rx) = channel::Builder::<u32>::new().build();
    let tx2 = tx.clone();
    thread::spawn(move || {
        tx.send_msg(1);
        tx.send_msg(2);
    });
    thread::spawn(move || tx2.send_msg(3));
    for _ in 0..3 {
        let _ = rx.recv_msg();
    }
}

#[test]
fn exact_receives() {
    for n in 1..=5 {
        assert_exact(default(), move || senders(n));
    }
    assert_exact(default(), srs_rss_rr);
    assert_exact(default(), two_senders);
}

#[test]
fn exact_under_each_consistency_model() {
    for cons in [ConsType::Bag, ConsType::FIFO, ConsType::Causal, ConsType::Mailbox] {
        let config = || Config::builder().with_cons_type(cons).with_seed(1).build();
        assert_exact(config(), srs_rss_rr);
        assert_exact(config(), two_senders);
        assert_exact(config(), || senders(3));
    }
}

/// The estimators run the threads in a random order, so the tree depends on the seed, but it
/// has as many leaves as `verify` explores for every seed.
#[test]
fn exact_for_every_seed() {
    fn check<F>(f: F)
    where
        F: Fn() + Send + Sync + Clone + 'static,
    {
        for seed in 0..5 {
            assert_exact(Config::builder().with_seed(seed).build(), f.clone());
        }
    }
    check(|| senders(4));
    check(srs_rss_rr);
    check(two_senders);
    check(|| inbox_program(3, 2, (0, None)));
    check(|| {
        let (tx, rx) = channel::Builder::<usize>::new().build();
        let tx2 = tx.clone();
        thread::spawn(move || {
            if <bool>::nondet() {
                tx.send_msg((0..4usize).nondet());
            }
        });
        thread::spawn(move || tx2.send_msg((10..=12usize).nondet()));
        assume!(rx.recv_msg_block() != 11);
        let _ = rx.recv_msg();
    });
}

/// `n` receivers, each with its own sender.
fn receivers_with_their_senders(n: usize) {
    let mut handles = Vec::new();
    for _ in 0..n {
        let receiver = thread::spawn(|| {
            let _: u32 = recv_msg_block();
        });
        let tid = receiver.thread().id();
        handles.push(thread::spawn(move || send_msg(tid, 1u32)));
        handles.push(receiver);
    }
    for h in handles {
        let _ = h.join();
    }
}

/// `n` senders and a receiver, spawned before them, of `n` messages.
fn senders_to_one_receiver(n: usize) {
    let receiver = thread::spawn(move || {
        for _ in 0..n {
            let _: u32 = recv_msg_block();
        }
    });
    let rid = receiver.thread().id();
    let senders: Vec<_> = (0..n)
        .map(|_| thread::spawn(move || send_msg(rid, 1u32)))
        .collect();
    let _ = receiver.join();
    for s in senders {
        let _ = s.join();
    }
}

/// A sender of `n` messages to a receiver, then of one to a sink, which also receives one from
/// another sender.
fn senders_to_a_sink(n: usize) {
    let sink = thread::spawn(|| {
        let _: u32 = recv_msg_block();
        let _: u32 = recv_msg_block();
    });
    let sink_id = sink.thread().id();
    let receiver = thread::spawn(move || {
        for _ in 0..n {
            let _: u32 = recv_msg_block();
        }
    });
    let receiver_id = receiver.thread().id();
    let a = thread::spawn(move || {
        for _ in 0..n {
            send_msg(receiver_id, 0u32);
        }
        send_msg(sink_id, 1u32);
    });
    let b = thread::spawn(move || send_msg(sink_id, 2u32));
    for h in [sink, receiver, a, b] {
        let _ = h.join();
    }
}

#[test]
fn exact_with_joins() {
    for n in [1, 3, 5] {
        assert_exact(default(), move || receivers_with_their_senders(n));
        assert_exact(default(), move || senders_to_one_receiver(n));
        assert_exact(default(), move || senders_to_a_sink(n));
    }
}

#[test]
fn exact_with_blocked_executions() {
    // Two blocking receives and one sender always block.
    assert_exact(default(), || {
        let (tx, rx) = channel::Builder::<u32>::new().build();
        thread::spawn(move || tx.send_msg(1));
        let _ = rx.recv_msg_block();
        let _ = rx.recv_msg_block();
    });
    assert_exact(default(), || {
        let (tx, rx) = channel::Builder::<u32>::new().build();
        let tx2 = tx.clone();
        thread::spawn(move || tx.send_msg(1));
        thread::spawn(move || tx2.send_msg(2));
        assume!(rx.recv_msg_block() == 2);
        let _ = rx.recv_msg();
    });
}

#[test]
fn exact_with_nondet_choices() {
    assert_exact(default(), || {
        let (tx, rx) = channel::Builder::<usize>::new().build();
        let tx2 = tx.clone();
        thread::spawn(move || {
            if <bool>::nondet() {
                tx.send_msg((0..4usize).nondet());
            }
        });
        thread::spawn(move || tx2.send_msg((10..=12usize).nondet()));
        let _ = rx.recv_msg();
        let _ = rx.recv_msg();
    });
}

#[test]
fn exact_with_named_nondet() {
    assert_exact(default(), || {
        let (tx, rx) = channel::Builder::<String>::new().build();
        fn worker(tx: channel::Sender<String>, name: &str) {
            for i in 0..2 {
                if named_nondet("worker_choice") {
                    tx.send_msg(format!("{}_{}", name, i));
                }
            }
        }
        let tx2 = tx.clone();
        let h1 = thread::spawn(move || worker(tx, "t1"));
        let h2 = thread::spawn(move || worker(tx2, "t2"));
        h1.join().unwrap();
        h2.join().unwrap();
        for _ in 0..4 {
            rx.recv_msg_block();
        }
    });
}

#[test]
fn exact_with_samples() {
    assert_exact(default(), || {
        let _: u32 = sample(Uniform::new(0, 100).unwrap(), 10);
    });
    assert_exact(default(), || {
        if nondet() {
            let _: u32 = sample(Uniform::new(0, 100).unwrap(), 4);
        }
    });
    // Not checked: a program whose sampled values change what it does, since its counts depend
    // on the values, and the random order of the threads changes them.
    assert_exact(default(), || {
        let tid = thread::spawn(|| {
            let _: bool = recv_msg_block();
        })
        .thread()
        .id();
        let s: bool = sample(Bernoulli::new(0.6).unwrap(), 3);
        send_msg(tid, s);
    });
}

/// `senders` threads send one message each to a thread that runs `inbox` with `bounds`
/// `times` times.
fn inbox_program(senders: u32, times: u32, bounds: (usize, Option<usize>)) {
    let inbox_thread = thread::spawn(move || {
        for _ in 0..times {
            let _ = inbox_with_bounds(bounds.0, bounds.1);
        }
    });
    let inbox_tid = inbox_thread.thread().id();
    let mut sender_threads = Vec::new();
    for _ in 0..senders {
        let tid = inbox_tid.clone();
        sender_threads.push(thread::spawn(move || send_msg(tid, 1u32)));
    }
    for t in sender_threads {
        let _ = t.join();
    }
    let _ = inbox_thread.join();
}

#[test]
fn exact_with_inbox() {
    assert_exact(default(), || inbox_program(3, 2, (0, None)));
    assert_exact(default(), || inbox_program(3, 1, (2, None)));
    assert_exact(default(), || inbox_program(1, 1, (2, None)));
    assert_exact(default(), || inbox_program(3, 2, (0, Some(1))));
    assert_exact(default(), || inbox_program(3, 2, (1, Some(1))));
}

#[test]
fn exact_with_lossy_channels() {
    for budget in 1..3 {
        let config = Config::builder()
            .with_lossy(budget)
            .with_cons_type(ConsType::FIFO)
            .with_seed(1)
            .build();
        assert_exact(config, || {
            let (sender, receiver) = channel::Builder::<u32>::new().build();
            thread::spawn(move || {
                let _ = receiver.recv_msg();
                let _ = receiver.recv_msg();
            });
            let senderp = sender.clone();
            thread::spawn(move || sender.send_lossy_msg(1));
            thread::spawn(move || senderp.send_lossy_msg(2));
        });
    }
}

#[test]
fn exact_with_futures() {
    assert_exact(default(), || {
        future::block_on(async {
            let main_tid = thread::current().id();
            send_msg(main_tid, 1u32);
            let fut = future::spawn(async move {
                send_msg(main_tid, 2u32);
            });
            let _: u32 = recv_msg_block();
            let _ = fut.await;
        });
    });
}

#[monitor(M1)]
#[derive(Clone, Debug, Default)]
pub struct CountingMonitor {
    seen: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct M1;

impl Monitor for CountingMonitor {}

impl Observer<M1> for CountingMonitor {
    fn notify(&mut self, _who: ThreadId, _whom: ThreadId, _what: &M1) -> MonitorResult {
        self.seen += 1;
        Ok(())
    }
}

impl Acceptor<M1> for CountingMonitor {}

#[test]
#[serial]
fn exact_with_monitors() {
    assert_exact(default(), || {
        let mon = start_monitor_counting_monitor(CountingMonitor::default());
        let receiver = thread::spawn(|| {
            let _: M1 = recv_msg_block();
            let _: M1 = recv_msg_block();
            let _: Option<M1> = recv_msg();
        });
        let rid = receiver.thread().id();
        thread::spawn(move || {
            send_msg(rid, M1);
            send_msg(rid, M1);
        });
        thread::spawn(move || send_msg(rid, M1));
        let _ = receiver.join();
        terminate_monitor_counting_monitor(mon.thread().id());
        let _ = mon.join();
    });
}

#[test]
fn estimates_are_reproducible_for_a_seed() {
    let config = || Config::builder().with_seed(7).build();
    let a = stochastic_estimate(config(), || senders(4), 20, 5);
    let b = stochastic_estimate(config(), || senders(4), 20, 5);
    assert_eq!((a.execs, a.blocked), (b.execs, b.blocked));
}

/// Running mean against trials on the program of `parallel_stop_on_failure.rs`, which has
/// 130922 executions. Run with `--ignored --nocapture`.
#[test]
#[ignore]
fn convergence() {
    const EXACT: f64 = 130922.0;
    for budget in [1, 5, 20, 50] {
        for trials in [10, 50, 100, 200, 500] {
            let start = std::time::Instant::now();
            let est = stochastic_estimate(default(), || senders(7), trials, budget);
            println!(
                "budget {budget:>2} trials {trials:>3}: estimate {:>9.0} ({:+.1}%), std error {:>8.0}, {:>7} executions, {:?}",
                est.total(),
                (est.total() / EXACT - 1.0) * 100.0,
                est.std_error,
                est.executions,
                start.elapsed(),
            );
        }
    }
}
