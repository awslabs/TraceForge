//! Tests of `sample`.

use rand::distr::{Bernoulli, Uniform};
use traceforge::{cover, recv_msg_block, send_msg, thread, Config};

#[test]
fn sample_basic() {
    let n = 10;
    let stats = traceforge::verify(Config::builder().build(), move || {
        let s: u32 = traceforge::sample(Uniform::new(0, 100).unwrap(), n);
        println!("HERE {s}");
    });
    println!("Stats: {} {}", stats.execs, stats.block);
    assert_eq!(stats.execs, n);
}
/// `sample(d, n)` explores `n` values, each in one execution. The distribution draws 0, 1, 2...,
/// whatever the rng, so the values are known.
#[test]
fn sample_explores_each_value_once() {
    use rand::distr::Distribution;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;
    static DRAWS: AtomicU32 = AtomicU32::new(0);
    static SEEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    struct Counter;
    impl Distribution<u32> for Counter {
        fn sample<R: rand::Rng + ?Sized>(&self, _: &mut R) -> u32 {
            DRAWS.fetch_add(1, Ordering::Relaxed)
        }
    }
    let stats = traceforge::verify(Config::builder().build(), || {
        let v: u32 = traceforge::sample(Counter, 4);
        SEEN.lock().unwrap().push(v);
    });
    let mut seen = SEEN.lock().unwrap().clone();
    seen.sort();
    assert_eq!(stats.execs, 4);
    assert_eq!(seen, [0, 1, 2, 3]);
}

#[test]
fn sample_with_nondet_choice() {
    let n = 10;
    let stats = traceforge::verify(Config::builder().with_verbose(1).build(), move || {
        if traceforge::nondet() {
            let s: u32 = traceforge::sample(Uniform::new(0, 100).unwrap(), n);
            println!("HERE {s}");
        }
    });
    println!("Stats: {} {}", stats.execs, stats.block);
    assert_eq!(stats.execs, n + 1);
}
#[test]
fn sample_with_comm() {
    let n = 10;
    let stats = traceforge::verify(Config::builder().with_verbose(1).build(), move || {
        let tid = thread::spawn(|| {
            let r: u32 = recv_msg_block();
            let t: u32 = traceforge::sample(Uniform::new(0, 1).unwrap(), r as usize);
            println!("t = {t}");
        })
        .thread()
        .id();
        let s: u32 = traceforge::sample(Uniform::new(1, 6).unwrap(), n);
        send_msg(tid, s);
    });
    println!("Stats: {} {}", stats.execs, stats.block);
    // No count to check: it depends on the values sampled.
}

#[test]
fn sample_with_bernoulli() {
    let n = 10;
    let stats = traceforge::verify(Config::builder().with_verbose(1).build(), move || {
        let tid = thread::spawn(|| {
            let r: bool = recv_msg_block();
            cover!("R", r);
        })
        .thread()
        .id();
        let s: bool = traceforge::sample(Bernoulli::new(0.6).unwrap(), n);
        send_msg(tid, s);
    });
    println!(
        "Stats: {} {} r={}",
        stats.execs,
        stats.block,
        stats.coverage.covered("R".to_owned())
    );
    assert_eq!(stats.execs, n);
}
