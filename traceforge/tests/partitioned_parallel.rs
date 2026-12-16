use traceforge::*;
use traceforge::{channel, thread, Config, Nondet};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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

/// Parallel exploration on 4 threads with split_revisits_across_workers, a
/// warmup of 1 and short intervals, so that splits happen as often as possible.
fn split_config(policy: SchedulePolicy) -> Config {
    Config::builder()
        .with_policy(policy)
        .with_partitioned_parallelization(true)
        .with_partitioned_branching(BranchingStrategy::RevisitQueueRayon)
        .with_partitioned_num_threads(4)
        .with_warmup(1)
        .with_iterations_until_split(2)
        .with_split_revisits_across_workers(true)
        .build()
}

/// Checks that parallel exploration with split_revisits_across_workers
/// explores exactly the executions of sequential exploration, under both
/// schedule policies: splitting neither loses nor duplicates executions.
fn assert_split_matches_sequential(program: fn()) {
    let sequential = verify(Config::builder().build(), program);
    for policy in [SchedulePolicy::LTR, SchedulePolicy::Arbitrary] {
        for _ in 0..20 {
            let stats = verify(split_config(policy), program);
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
fn parallel_split_single_range_explores_each_value_once() {
    // A single range choice: its values are dealt across the workers, and
    // under both policies each must be explored exactly once.
    for policy in [SchedulePolicy::LTR, SchedulePolicy::Arbitrary] {
        for _ in 0..5 {
            let values = Arc::new(Mutex::new(Vec::new()));
            let sink = values.clone();
            let stats = verify(split_config(policy), move || {
                let x = (0..1000usize).nondet();
                sink.lock().unwrap().push(x);
            });
            assert_eq!((stats.execs, stats.block), (1000, 0), "{:?}", policy);
            let mut values = values.lock().unwrap().clone();
            values.sort_unstable();
            assert_eq!(values, (0..1000).collect::<Vec<_>>(), "{:?}", policy);
        }
    }
}

/// Only Boolean choices: no backward revisits and no range choices, so all
/// the work is in forward revisits of the current state.
fn booleans_only_program() {
    let handles: Vec<_> = (0..3)
        .map(|_| {
            thread::spawn(|| {
                let _ = <bool>::nondet();
                let _ = <bool>::nondet();
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

/// Receives that read messages already sent: under LTR, all the sends happen
/// before the first receive, so there are no backward revisits.
fn receives_only_program() {
    let main = thread::main_thread_id();
    let handles: Vec<_> = (0..5usize)
        .map(|i| thread::spawn(move || send_msg(main, i)))
        .collect();
    for _ in 0..5 {
        let _: usize = recv_msg_block();
    }
    for h in handles {
        h.join().unwrap();
    }
}

/// From tests/inbox/min_max.rs (`run_two_nonblocking_max_one`, 3 senders):
/// two inboxes that take at most one message each.
fn inbox_program() {
    let inbox_thread = thread::spawn(|| {
        let _ = inbox_with_bounds(0, Some(1));
        let _ = inbox_with_bounds(0, Some(1));
    });
    let inbox_tid = inbox_thread.thread().id();
    let senders: Vec<_> = (0..3)
        .map(|_| {
            let tid = inbox_tid.clone();
            thread::spawn(move || send_msg(tid, 1u32))
        })
        .collect();
    for sender in senders {
        let _ = sender.join();
    }
    let _ = inbox_thread.join();
}

/// Range choices, Booleans and messages together.
fn mixed_program() {
    let (tx, rx) = channel::Builder::<usize>::new().build();
    let handles: Vec<_> = (0..2usize)
        .map(|i| {
            let tx = tx.clone();
            thread::spawn(move || {
                let v = if <bool>::nondet() { (0..3usize).nondet() } else { 10 + i };
                tx.send_msg(v);
            })
        })
        .collect();
    let a = rx.recv_msg_block();
    if <bool>::nondet() {
        let _ = (0..=a % 3).nondet();
    }
    let _ = rx.recv_msg_block();
    for h in handles {
        h.join().unwrap();
    }
}

/// A backward revisit below forward revisits: under LTR, the receive of `a`
/// reads nothing, then `b`'s send revisits it, and then main makes 4 Boolean
/// choices, at higher stamps than the send.
fn backward_revisit_below_booleans_program() {
    let a = thread::spawn(|| {
        let _: Option<u32> = recv_msg();
    });
    let a_id = a.thread().id();
    let b = thread::spawn(move || send_msg(a_id, 1u32));
    b.join().unwrap();
    for _ in 0..4 {
        let _ = <bool>::nondet();
    }
    a.join().unwrap();
}

#[test]
fn parallel_split_current_state_booleans_only() {
    let sequential = verify(Config::builder().build(), booleans_only_program);
    assert_eq!((sequential.execs, sequential.block), (1 << 6, 0));
    assert_split_matches_sequential(booleans_only_program);
}

#[test]
fn parallel_split_current_state_receives_only() {
    let sequential = verify(Config::builder().build(), receives_only_program);
    assert_eq!((sequential.execs, sequential.block), (5 * 4 * 3 * 2, 0));
    assert_split_matches_sequential(receives_only_program);
}

#[test]
fn parallel_split_current_state_inbox() {
    let sequential = verify(Config::builder().build(), inbox_program);
    // The first inbox takes nothing (then the second takes nothing or one of
    // 3 messages) or one of the 3 messages (then the second takes nothing or
    // one of the other 2): (1 + 3) + 3 * (1 + 2).
    assert_eq!((sequential.execs, sequential.block), (13, 0));
    assert_split_matches_sequential(inbox_program);
}

#[test]
fn parallel_split_current_state_mixed() {
    assert_split_matches_sequential(mixed_program);
}

#[test]
fn parallel_split_current_state_backward_revisit() {
    let sequential = verify(Config::builder().build(), backward_revisit_below_booleans_program);
    // The receive reads nothing or the message, times 2^4 for the Booleans.
    assert_eq!((sequential.execs, sequential.block), (2 << 4, 0));
    assert_split_matches_sequential(backward_revisit_below_booleans_program);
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
