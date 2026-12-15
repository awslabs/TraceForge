use traceforge::*;
use traceforge::{channel, thread, Config, Nondet};
use std::collections::HashMap;

fn program() {
    let (tx, rx) = channel::Builder::<String>::new().build();

    // Worker function that both threads will execute
    fn worker(tx: channel::Sender<String>, new_tx: channel::Sender<String>, thread_name: &str) {
        for i in 0..2 {
            if named_nondet("worker_choice") {
                tx.send_msg(format!("{}_iter{}", thread_name, i));
            }
        }
        let h3 = thread::spawn(move || additional_worker(new_tx, "thread1"));
        h3.join().unwrap();
    }

    let (new_tx, new_rx) = channel::Builder::<String>::new().build();

    // Worker function that both threads will execute
    fn additional_worker(tx: channel::Sender<String>, thread_name: &str) {
        for i in 0..1 {
            tx.send_msg(format!("{}_iter{}", thread_name, i));
        }
    }

    // Spawn the worker threads
    let tx2 = tx.clone();
    let new_tx2 = new_tx.clone();
    let new_tx3 = new_tx.clone();

    let h1 = thread::spawn(move || worker(tx, new_tx, "thread1"));
    let h2 = thread::spawn(move || worker(tx2, new_tx2, "thread2"));

    let h5 = thread::spawn(move || additional_worker(new_tx3, "thread1"));

    // Receive all messages (max 4 possible)
    for _ in 0..2 {
        new_rx.recv_msg_block();
    }
    // Receive all messages (max 4 possible)
    for _ in 0..4 {
        rx.recv_msg_block();
    }

    h1.join().unwrap();
    h2.join().unwrap();
    h5.join().unwrap();
}

#[test]
fn parallel_revisit_queue_rayon_named_nondet_two_threads_both_predetermined() {
    // Test RevisitQueueRayon strategy: rayon work-stealing with persistent Must reuse

    let mut choices = HashMap::new();
    choices.insert(
        "worker_choice".to_string(),
        vec![
            vec![true, false], // Thread 0: send on iter 0, don't send on iter 1
            vec![false, true], // Thread 1: don't send on iter 0, send on iter 1
        ],
    );

    for _ in 0..100 {
        let stats = verify(
            Config::builder()
                .with_verbose(0)
                .with_policy(SchedulePolicy::Arbitrary)
                .with_predetermined_choices(choices.clone())
                .with_partitioned_parallelization(true)
                .with_partitioned_branching(BranchingStrategy::RevisitQueueRayon)
                .with_iterations_until_split(5)
                .build(),
            || program(),
        );
        assert!(
            stats.execs + stats.block == 12,
            "Expected 12 total executions, got {} (execs={}, block={})",
            stats.execs + stats.block,
            stats.execs,
            stats.block
        );
    }
}

/// Only nondet choices over ranges, so there are no backward revisits: work
/// can only be shared by splitting the untried values of choices.
fn choices_only_program() {
    let h = thread::spawn(|| {
        let a = (0..=3usize).nondet();
        let _b = (0..=a).nondet(); // range depends on an earlier choice
    });
    let _c = (0..=4usize).nondet();
    let _d = (2..5usize).nondet();
    h.join().unwrap();
}

/// Nondet choices mixed with messages, so that splitting choice values
/// interacts with backward revisits and saved states.
fn choices_and_messages_program() {
    let (tx, rx) = channel::Builder::<usize>::new().build();
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let tx = tx.clone();
            thread::spawn(move || {
                let v = (0..=2usize).nondet();
                tx.send_msg(v);
                if v > 0 {
                    tx.send_msg((0..v).nondet());
                }
            })
        })
        .collect();
    let a = rx.recv_msg_block();
    let _ = (0..=a).nondet();
    for h in handles {
        h.join().unwrap();
    }
}

/// Checks that parallel exploration with split_revisits_across_workers
/// explores exactly the executions of sequential exploration, i.e. splitting
/// choice values neither loses nor duplicates executions. Uses a warmup of 1
/// and short intervals so that splits happen as often as possible.
fn assert_split_matches_sequential(program: fn()) {
    let sequential = verify(Config::builder().build(), program);
    for policy in [SchedulePolicy::LTR, SchedulePolicy::Arbitrary] {
        for _ in 0..20 {
            let stats = verify(
                Config::builder()
                    .with_policy(policy)
                    .with_partitioned_parallelization(true)
                    .with_partitioned_branching(BranchingStrategy::RevisitQueueRayon)
                    .with_partitioned_num_threads(4)
                    .with_warmup(1)
                    .with_iterations_until_split(2)
                    .with_split_revisits_across_workers(true)
                    .build(),
                program,
            );
            assert_eq!(
                (stats.execs, stats.block),
                (sequential.execs, sequential.block),
                "(execs, block) differ from sequential exploration with {:?}",
                policy
            );
        }
    }
}

#[test]
fn parallel_split_choice_values_choices_only() {
    let sequential = verify(Config::builder().build(), choices_only_program);
    // (1 + 2 + 3 + 4) values for the spawned thread, 5 * 3 for the main thread
    assert_eq!(sequential.execs, 10 * 15);
    assert_split_matches_sequential(choices_only_program);
}

#[test]
fn parallel_split_choice_values_with_messages() {
    assert_split_matches_sequential(choices_and_messages_program);
}

#[test]
fn parallel_revisit_queue_rayon_batched_named_nondet_two_threads_both_predetermined() {
    // Test RevisitQueueRayon with batch_size=3

    let mut choices = HashMap::new();
    choices.insert(
        "worker_choice".to_string(),
        vec![
            vec![true, false],
            vec![false, true],
        ],
    );

    for _ in 0..100 {
        let stats = verify(
            Config::builder()
                .with_verbose(0)
                .with_policy(SchedulePolicy::Arbitrary)
                .with_predetermined_choices(choices.clone())
                .with_partitioned_parallelization(true)
                .with_partitioned_branching(BranchingStrategy::RevisitQueueRayon)
                .with_iterations_until_split(5)
                .with_state_batch_size(3)
                .build(),
            || program(),
        );
        assert!(
            stats.execs + stats.block == 12,
            "Expected 12 total executions, got {} (execs={}, block={})",
            stats.execs + stats.block,
            stats.execs,
            stats.block
        );
    }
}
