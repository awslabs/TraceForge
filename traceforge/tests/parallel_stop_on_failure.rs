//! Shows whether parallel exploration stops at a failure, as sequential
//! exploration does.
//!
//! Seven threads each send one message, and the main thread does seven
//! non-blocking receives, so there are 130922 executions. The assert fails in a
//! single execution: the one where the main thread receives every message in a
//! given order. Sequential exploration (LTR) reaches it after a small part of
//! the executions, so it stops after a small part of the time of a full
//! exploration. Parallel exploration should also stop soon after a worker finds
//! the failure, instead of taking about as long as a full exploration.
//!
//! The two tests differ in which worker finds the failure. The root worker
//! keeps exploring its own state and hands the saved states of backward
//! revisits to rayon tasks. Here the root explored about 13300 executions; it
//! found the failure of the first test and a task found the one of the second,
//! for every warmup size we tried (1 to 100): the warmup changes when work is
//! handed out, not which work the root keeps.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use serial_test::serial;
use traceforge::{channel, thread, verify, Config, SchedulePolicy};

const SENDERS: usize = 7;

fn program(failing_order: Option<[usize; SENDERS]>) {
    let (tx, rx) = channel::Builder::<usize>::new().build();
    for i in 0..SENDERS {
        let tx = tx.clone();
        thread::spawn(move || tx.send_msg(i));
    }
    // Non-blocking receives. With blocking ones, LTR runs all the senders
    // before the first receive, and parallel exploration finds nothing to hand
    // to other workers.
    let received: Vec<Option<usize>> = (0..SENDERS).map(|_| rx.recv_msg()).collect();
    if let Some(order) = failing_order {
        let order: Vec<Option<usize>> = order.into_iter().map(Some).collect();
        assert_ne!(received, order, "received every message in the order {:?}", order);
    }
}

fn config(parallel: bool) -> Config {
    let builder = Config::builder().with_policy(SchedulePolicy::LTR);
    if parallel {
        builder
            .with_partitioned_parallelization(true)
            .with_partitioned_num_threads(4)
            .build()
    } else {
        builder.build()
    }
}

/// Runs `verify`, and returns how long it took and whether it found the failure.
fn run(parallel: bool, failing_order: Option<[usize; SENDERS]>) -> (Duration, bool) {
    let start = Instant::now();
    let result = catch_unwind(AssertUnwindSafe(|| {
        verify(config(parallel), move || program(failing_order))
    }));
    (start.elapsed(), result.is_err())
}

/// Compares the time of sequential and parallel exploration with and without
/// the assert that fails when the messages are received in `failing_order`.
fn assert_stops_soon_after_failure(failing_order: [usize; SENDERS]) {
    let (sequential_full, sequential_full_failed) = run(false, None);
    let (sequential_assert, sequential_assert_failed) = run(false, Some(failing_order));
    let (parallel_full, parallel_full_failed) = run(true, None);
    let (parallel_assert, parallel_assert_failed) = run(true, Some(failing_order));

    let reported = |failed: bool| if failed { "failure reported" } else { "no failure reported" };
    println!("failing order {:?}", failing_order);
    println!("                without assert   with assert");
    println!(
        "sequential      {:>14?}   {:>11?} ({})",
        sequential_full,
        sequential_assert,
        reported(sequential_assert_failed)
    );
    println!(
        "parallel        {:>14?}   {:>11?} ({})",
        parallel_full,
        parallel_assert,
        reported(parallel_assert_failed)
    );

    assert!(!sequential_full_failed && !parallel_full_failed);
    assert!(
        sequential_assert_failed,
        "sequential exploration did not report the failure"
    );
    assert!(
        parallel_assert_failed,
        "parallel exploration did not report the failure"
    );
    // Sequential exploration stops at the failure, after a small part of the
    // executions.
    assert!(
        sequential_assert * 4 < sequential_full,
        "sequential exploration took {:?} with the assert, {:?} without",
        sequential_assert,
        sequential_full
    );
    // Parallel exploration should stop soon after the failure too.
    assert!(
        parallel_assert * 4 < parallel_full,
        "parallel exploration took {:?} with the assert, {:?} without",
        parallel_assert,
        parallel_full
    );
}

/// The failing execution is the 4644th in sequential order, so the root
/// worker finds it.
#[test]
#[serial]
fn parallel_exploration_stops_soon_after_a_root_failure() {
    assert_stops_soon_after_failure([6, 5, 4, 3, 2, 1, 0]);
}

/// The failing execution is the 19297th in sequential order, past the root
/// worker's part, so a rayon task finds it.
#[test]
#[serial]
fn parallel_exploration_stops_soon_after_a_task_failure() {
    assert_stops_soon_after_failure([5, 6, 4, 3, 2, 1, 0]);
}
