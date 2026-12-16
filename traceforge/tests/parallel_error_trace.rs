//! Shows that the error trace written by parallel exploration belongs to the
//! failure that `verify` reports.
//!
//! The program is the one of `parallel_stop_on_failure.rs`: seven threads each
//! send one message and the main thread does seven non-blocking receives. Here
//! the assert fails whenever all seven messages are received, which happens in
//! 5040 of the 130922 executions, one per order. Under parallel exploration
//! many workers can find a failure at about the same time, and each failure
//! names its own order. The test replays the trace file and checks that the
//! replayed failure names the same order as the failure `verify` reported.
//!
//! In the last test each failing execution sleeps before the assert, so that
//! several workers are failing at the same time and race to write the trace.

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::time::Duration;

use serial_test::serial;
use traceforge::{channel, replay, thread, verify, Config, SchedulePolicy};

const SENDERS: usize = 7;
const RUNS: usize = 10;

fn program(slow_failure: bool) {
    let (tx, rx) = channel::Builder::<usize>::new().build();
    for i in 0..SENDERS {
        let tx = tx.clone();
        thread::spawn(move || tx.send_msg(i));
    }
    let received: Vec<usize> = (0..SENDERS).filter_map(|_| rx.recv_msg()).collect();
    let all_received = received.len() == SENDERS;
    if all_received && slow_failure {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!all_received, "received every message in the order {:?}", received);
}

#[derive(Clone, Copy)]
enum Exploration {
    Sequential,
    Parallel,
    /// Parallel, with `with_split_revisits_across_workers`.
    ParallelWithSplit,
}

fn config(exploration: Exploration, trace: &str) -> Config {
    let builder = Config::builder()
        .with_policy(SchedulePolicy::LTR)
        .with_error_trace(trace);
    let parallel = |builder: traceforge::ConfigBuilder| {
        builder
            .with_partitioned_parallelization(true)
            .with_partitioned_num_threads(4)
    };
    match exploration {
        Exploration::Sequential => builder.build(),
        Exploration::Parallel => parallel(builder).build(),
        Exploration::ParallelWithSplit => parallel(builder)
            .with_split_revisits_across_workers(true)
            .build(),
    }
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "<non-string panic payload>".to_string())
}

/// The assert's message, without the `main-thread-ThreadId(N)` prefix, which
/// differs between `verify` and `replay`.
fn assert_message(payload: &(dyn Any + Send)) -> Result<String, String> {
    let message = panic_message(payload);
    message
        .lines()
        .find_map(|line| {
            line.find("received every message in the order")
                .map(|start| line[start..].to_string())
        })
        .ok_or(message)
}

fn trace_path(label: &str, run: usize) -> PathBuf {
    std::env::temp_dir().join(format!(
        "traceforge-parallel-error-trace-{}-{}-{}.json",
        std::process::id(),
        label,
        run
    ))
}

/// Runs `verify`, then replays the trace file it wrote. Returns the two assert
/// messages, or a description of what went wrong instead.
fn verify_then_replay(
    exploration: Exploration,
    slow_failure: bool,
    run: usize,
) -> Result<(String, String), String> {
    let label = match exploration {
        Exploration::Sequential => "sequential",
        Exploration::Parallel => "parallel",
        Exploration::ParallelWithSplit => "parallel-split",
    };
    let label = format!("{}{}", label, if slow_failure { "-slow" } else { "" });
    let path = trace_path(&label, run);
    let path_str = path.to_str().unwrap().to_string();
    let _ = std::fs::remove_file(&path);

    let conf = config(exploration, &path_str);
    let verified = match catch_unwind(AssertUnwindSafe(|| {
        verify(conf, move || program(slow_failure))
    })) {
        Ok(_) => return Err("verify reported no failure".to_string()),
        Err(payload) => assert_message(payload.as_ref())
            .map_err(|m| format!("verify panicked with an unexpected message: {}", m))?,
    };
    if !path.exists() {
        return Err(format!("verify wrote no trace file at {}", path_str));
    }

    let replay_path = path_str.clone();
    let replayed = match catch_unwind(AssertUnwindSafe(|| {
        replay(move || program(slow_failure), &replay_path)
    })) {
        Ok(()) => return Err(format!("replay reported no failure (verify: {})", verified)),
        Err(payload) => assert_message(payload.as_ref()).map_err(|m| {
            format!(
                "replay panicked with an unexpected message: {} (verify: {})",
                m, verified
            )
        })?,
    };
    let _ = std::fs::remove_file(&path);
    Ok((verified, replayed))
}

fn assert_trace_matches_reported_failure(exploration: Exploration, slow_failure: bool) {
    let mut problems = Vec::new();
    for run in 0..RUNS {
        match verify_then_replay(exploration, slow_failure, run) {
            Ok((verified, replayed)) => {
                println!("run {}: verify: {} | replay: {}", run, verified, replayed);
                if verified != replayed {
                    problems.push(format!(
                        "run {}: verify reported \"{}\" but the trace replays \"{}\"",
                        run, verified, replayed
                    ));
                }
            }
            Err(problem) => {
                println!("run {}: {}", run, problem);
                problems.push(format!("run {}: {}", run, problem));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "{} of {} runs went wrong:\n{}",
        problems.len(),
        RUNS,
        problems.join("\n")
    );
}

/// Control: sequential exploration stops at its first failure, so the trace
/// always belongs to it.
#[test]
#[serial]
fn sequential_error_trace_replays_the_reported_failure() {
    assert_trace_matches_reported_failure(Exploration::Sequential, false);
}

#[test]
#[serial]
fn parallel_error_trace_replays_the_reported_failure() {
    assert_trace_matches_reported_failure(Exploration::Parallel, false);
}

/// Several workers fail at about the same time: only the first may write the
/// trace, and its failure must be the one reported.
#[test]
#[serial]
fn parallel_error_trace_replays_the_reported_failure_when_workers_fail_together() {
    assert_trace_matches_reported_failure(Exploration::Parallel, true);
}

/// The same with the revisits of current states handed out as well, so that
/// workers stop while tasks are being split off and spawned.
#[test]
#[serial]
fn parallel_error_trace_replays_the_reported_failure_with_split_revisits() {
    assert_trace_matches_reported_failure(Exploration::ParallelWithSplit, false);
    assert_trace_matches_reported_failure(Exploration::ParallelWithSplit, true);
}
