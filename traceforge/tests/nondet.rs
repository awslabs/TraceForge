use traceforge::*;
use traceforge::{thread, Nondet, Config};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[test]
fn test_nondet() {
    verify(Config::builder().build(), || {
        let start = 4;
        let end = 6;
        let numbers = start..end;
        let n1 = numbers.nondet();

        assert!(n1 >= start);
        assert!(n1 < end);

        // Show that the type system allows us to use the same range to extract
        // another nondet value. This is possible because the Nondet<T> type
        // from TraceForge takes a reference.
        let _n2 = numbers.nondet();
    });
}

#[test]
fn test_named_nondet_without_predetermined() {
    // Test that named_nondet works like regular nondet when no predetermined values are set
    let stats = verify(Config::builder().build(), || {
        let choice = named_nondet("test_choice");
        // Should explore both true and false
        if choice {
            // one path
        } else {
            // another path
        }
    });
    // Should explore 2 executions (true and false)
    assert_eq!(stats.execs, 2);
}

#[test]
fn test_named_nondet_with_predetermined_single_thread() {
    // Test predetermined values in a single thread
    let mut choices = HashMap::new();
    choices.insert(
        "my_choice".to_string(),
        vec![
            vec![true, false, true], // Thread 0 (main): occurrences 0, 1, 2
        ],
    );

    let stats = verify(
        Config::builder()
            .with_predetermined_choices(choices)
            .build(),
        || {
            let c1 = named_nondet("my_choice"); // Should be true
            let c2 = named_nondet("my_choice"); // Should be false
            let c3 = named_nondet("my_choice"); // Should be true

            assert!(c1);
            assert!(!c2);
            assert!(c3);
        },
    );
    // Should explore only 1 execution (predetermined path)
    assert_eq!(stats.execs, 1);
}

#[test]
fn test_named_nondet_with_predetermined_multiple_threads() {
    // Test predetermined values across multiple threads
    let mut choices = HashMap::new();
    choices.insert(
        "worker_choice".to_string(),
        vec![
            vec![true],  // First thread to call named_nondet
            vec![false], // Second thread to call named_nondet
        ],
    );

    let stats = verify(
        Config::builder()
            .with_predetermined_choices(choices)
            .build(),
        || {
            let h1 = thread::spawn(|| {
                let choice = named_nondet("worker_choice");
                choice
            });

            let h2 = thread::spawn(|| {
                let choice = named_nondet("worker_choice");
                choice
            });

            let r1 = h1.join().unwrap();
            let r2 = h2.join().unwrap();

            // One thread should get true, the other false
            // (order depends on which calls named_nondet first)
            assert!(r1 != r2);
        },
    );
    assert!(stats.execs >= 1);
}

#[test]
fn test_named_nondet_mixed_predetermined_and_free() {
    // Test that unspecified choices fall back to nondeterministic exploration
    let mut choices = HashMap::new();
    choices.insert(
        "fixed_choice".to_string(),
        vec![vec![true]], // Only thread 0, only occurrence 0
    );

    let stats = verify(
        Config::builder()
            .with_predetermined_choices(choices)
            .build(),
        || {
            let fixed = named_nondet("fixed_choice"); // Predetermined: true
            let free = named_nondet("free_choice"); // Not predetermined: should explore both

            assert!(fixed); // Always true

            if free {
                // Explore this path
            } else {
                // And this path
            }
        },
    );
    // Should explore 2 executions (free choice explores both true and false)
    assert_eq!(stats.execs, 2);
}

#[test]
fn test_named_nondet_occurrence_tracking() {
    // Test that occurrence counting works correctly (e.g., in a loop)
    let mut choices = HashMap::new();
    choices.insert(
        "loop_choice".to_string(),
        vec![vec![true, true, false]], // Three occurrences
    );

    let stats = verify(
        Config::builder()
            .with_predetermined_choices(choices)
            .build(),
        || {
            let mut count = 0;
            for _ in 0..3 {
                if named_nondet("loop_choice") {
                    count += 1;
                }
            }
            // Should execute as: true, true, false → count = 2
            assert_eq!(count, 2);
        },
    );
    assert_eq!(stats.execs, 1);
}

#[test]
fn test_named_nondet_two_threads_full_nondeterminism() {
    // Test with two threads, each making choices in a loop, fully nondeterministic
    // Messages are sent only when choice is true
    use traceforge::channel;
    use traceforge::SchedulePolicy;

    for _ in 0..10 {
        let stats = verify(
            Config::builder()
                .with_policy(SchedulePolicy::Arbitrary)
                .build(),
            || {
                let (tx, rx) = channel::Builder::<String>::new().build();

                // Worker function that both threads will execute
                fn worker(tx: channel::Sender<String>, thread_name: &str) {
                    for i in 0..2 {
                        if named_nondet("worker_choice") {
                            tx.send_msg(format!("{}_iter{}", thread_name, i));
                        }
                    }
                }

                // Spawn the worker threads
                // Move tx into threads directly without keeping copy in main thread
                let tx2 = tx.clone();

                let h1 = thread::spawn(move || worker(tx, "thread1"));
                let h2 = thread::spawn(move || worker(tx2, "thread2"));

                h1.join().unwrap();
                h2.join().unwrap();

                // Receive all messages (max 4 possible)
                for _ in 0..4 {
                    rx.recv_msg_block();
                }
            },
        );
        // Each thread sends at most two messages and they are symmetric
        // When both threads send two messages => 6 completed executions: 6 (receive order)
        // When one thread sends no message and the other two => 2 blocked executions: 1 (receive order) x 2 (which thread sends no message)
        // When one thread sends 1 message and the other 2 messages => 12 blocked executions: 3 (receive order) x 2 (which message is dropped) x 2 (which thread sends one message)
        // When each thread sends 1 message => 8 blocked executions: 2 (receive order) x 2 (which message is dropped in one thread) x 2 (which message is dropped in the other thread)
        // When one thread sends 1 message and the other none => 4 blocked executions: 1 (receive order) x 2 (which message is dropped in one thread) x 2 (which thread sends one message)
        // When no thread sends a message => 1 blocked executions
        assert_eq!(stats.execs, 6);
        assert_eq!(stats.block, 27);
    }
}

#[test]
fn test_named_nondet_two_threads_one_predetermined() {
    // Test with one thread predetermined and one thread free
    use traceforge::channel;
    use traceforge::SchedulePolicy;

    // init_log();
    let mut choices = HashMap::new();
    choices.insert(
        "worker_choice".to_string(),
        vec![
            vec![true, false], // Thread 0 (first to call): true then false
                               // Thread 1 (second to call): not predetermined, will explore all options
        ],
    );

    for _ in 0..10 {
        let stats = verify(
            Config::builder()
                .with_policy(SchedulePolicy::Arbitrary)
                .with_verbose(0)
                .with_predetermined_choices(choices.clone())
                .build(),
            || {
                let (tx, rx) = channel::Builder::<String>::new().build();

                // Worker function that both threads will execute
                fn worker(tx: channel::Sender<String>, thread_name: &str) {
                    for i in 0..2 {
                        if named_nondet("worker_choice") {
                            tx.send_msg(format!("{}_iter{}", thread_name, i));
                        }
                    }
                }

                // Spawn the worker threads
                // Move tx into threads directly without keeping copy in main thread
                let tx2 = tx.clone();

                let h1 = thread::spawn(move || worker(tx, "thread1"));
                let h2 = thread::spawn(move || worker(tx2, "thread2"));

                h1.join().unwrap();
                h2.join().unwrap();

                // Receive all messages (max 4 possible)
                for i in 0..4 {
                    rx.recv_msg_block();
                    traceforge::assert(i < 3);
                }
            },
        );

        // One thread is predetermined
        // When one thread sends 1 message and the other 2 messages => 3 blocked executions: 3 (receive order)
        // When each thread sends 1 message => 4 blocked executions: 2 (receive order) x 2 (which message is dropped in one thread)
        // When one thread sends 1 message and the other none => 1 blocked executions: 1 (receive order)
        assert_eq!(stats.execs, 0);
        assert_eq!(stats.block, 8);
    }
}

#[test]
fn test_named_nondet_two_threads_both_predetermined() {
    // Test with both threads having predetermined values
    use traceforge::channel;
    use traceforge::SchedulePolicy;

    let mut choices = HashMap::new();
    choices.insert(
        "worker_choice".to_string(),
        vec![
            vec![true, false], // Thread 0: send on iter 0, don't send on iter 1
            vec![false, true], // Thread 1: don't send on iter 0, send on iter 1
        ],
    );

    for _ in 0..10 {
        let stats = verify(
            Config::builder()
                .with_policy(SchedulePolicy::Arbitrary)
                .with_predetermined_choices(choices.clone())
                .build(),
            || {
                let (tx, rx) = channel::Builder::<String>::new().build();

                // Worker function that both threads will execute
                fn worker(tx: channel::Sender<String>, thread_name: &str) {
                    for i in 0..2 {
                        if named_nondet("worker_choice") {
                            tx.send_msg(format!("{}_iter{}", thread_name, i));
                        }
                    }
                }

                // Spawn the worker threads
                // Move tx into threads directly without keeping copy in main thread
                let tx2 = tx.clone();

                let h1 = thread::spawn(move || worker(tx, "thread1"));
                let h2 = thread::spawn(move || worker(tx2, "thread2"));

                h1.join().unwrap();
                h2.join().unwrap();

                // Receive all messages (max 4 possible)
                for i in 0..4 {
                    rx.recv_msg_block();
                    traceforge::assert(i < 2);
                }
            },
        );

        // Two threads are predetermined
        // Each thread sends 1 message => 2 blocked executions: 2 (receive order)
        assert_eq!(stats.execs, 0);
        assert_eq!(stats.block, 2);
    }
}

#[test]
fn test_named_nondet_two_threads_both_predetermined_with_blocked_executions() {
    // Test with both threads having predetermined values
    use traceforge::channel;
    use traceforge::SchedulePolicy;

    // init_log();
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
                .with_policy(SchedulePolicy::Arbitrary)
                .with_predetermined_choices(choices.clone())
                .build(),
            || {
                let (tx, rx) = channel::Builder::<String>::new().build();

                // Worker function that both threads will execute
                fn worker(tx: channel::Sender<String>, thread_name: &str) {
                    assume!(<bool>::nondet());
                    for i in 0..2 {
                        if named_nondet("worker_choice") {
                            tx.send_msg(format!("{}_iter{}", thread_name, i));
                        }
                    }
                }

                // Spawn the worker threads
                // Move tx into threads directly without keeping copy in main thread
                let tx2 = tx.clone();

                let h1 = thread::spawn(move || worker(tx, "thread1"));
                let h2 = thread::spawn(move || worker(tx2, "thread2"));

                h1.join().unwrap();
                h2.join().unwrap();

                // Receive all messages (max 4 possible)
                for i in 0..4 {
                    rx.recv_msg_block();
                    traceforge::assert(i < 2);
                }
            },
        );

        // Two threads are predetermined, once they pass their non-determinstic assume
        // Each thread sends 1 message => 2 blocked executions: 2 (receive order)
        // Only one thread is unblocked => 2 blocked executions: 2 (which thread is unblocked)
        // Both threads are blocked
        assert_eq!(stats.execs, 0);
        assert_eq!(stats.block, 5);
    }
}

#[test]
fn test_named_nondet_two_threads_mixed_names() {
    // Test with two threads using different named choices
    use traceforge::channel;
    use traceforge::SchedulePolicy;

    //init_log();
    let mut choices = HashMap::new();
    // Provide predetermined values
    choices.insert(
        "choice_a".to_string(),
        vec![
            vec![true, true], // always send
        ],
    );
    choices.insert(
        "choice_b".to_string(),
        vec![
            vec![false, false], // never send
        ],
    );

    for _ in 0..10 {
        let stats = verify(
            Config::builder()
                .with_policy(SchedulePolicy::Arbitrary)
                .with_verbose(0)
                .with_predetermined_choices(choices.clone())
                .build(),
            || {
                let (tx, rx) = channel::Builder::<String>::new().build();

                // Spawn the worker threads
                // Move tx into threads directly without keeping copy in main thread
                let tx2 = tx.clone();

                let h1 = thread::spawn(move || {
                    for i in 0..2 {
                        if named_nondet("choice_a") {
                            tx.send_msg(format!("thread1_iter{}", i));
                        }
                    }
                });

                let h2 = thread::spawn(move || {
                    for i in 0..2 {
                        if named_nondet("choice_b") {
                            tx2.send_msg(format!("thread2_iter{}", i));
                        }
                    }
                });

                h1.join().unwrap();
                h2.join().unwrap();

                // Collect exactly 2 messages (choice_a always true: thread1 sends iter0 and iter1)
                let msg1 = rx.recv_msg_block();
                let msg2 = rx.recv_msg_block();
                let messages = vec![msg1, msg2];

                // Thread 1 sends 2 messages (choice_a is always true)
                // Thread 2 sends 0 messages (choice_b is always false)
                assert_eq!(messages.len(), 2);

                assert!(
                    messages.iter().all(|m| m.contains("thread1")),
                    "All messages should be from thread1: {:?}",
                    messages
                );
            },
        );

        // Both threads are predetermined, exploring only one interleaving
        assert!(stats.execs == 1);
    }
}

/// Runs `choose` as the program to verify under `config`, and returns the
/// value it returned in each execution, in the order of the executions.
fn explored_values<T: Send + 'static>(config: Config, choose: fn() -> T) -> Vec<T> {
    let values = Arc::new(Mutex::new(Vec::new()));
    let sink = values.clone();
    verify(config, move || {
        let value = choose();
        sink.lock().unwrap().push(value);
    });
    let mut values = values.lock().unwrap();
    std::mem::take(&mut *values)
}

fn arbitrary_with_seed(seed: u64) -> Config {
    Config::builder()
        .with_policy(SchedulePolicy::Arbitrary)
        .with_seed(seed)
        .build()
}

const SEEDS: [u64; 5] = [0, 1, 7, 42, 123_456_789];

#[test]
fn test_nondet_range_order_is_reproducible_for_a_seed() {
    // Under Arbitrary, the order in which the values of a range are explored
    // is drawn from the seeded rng, so it must be the same in every run with
    // the same seed.
    let first = explored_values(arbitrary_with_seed(42), || (0..20usize).nondet());
    assert_eq!(first.len(), 20);
    for _ in 0..5 {
        assert_eq!(
            explored_values(arbitrary_with_seed(42), || (0..20usize).nondet()),
            first
        );
    }
}

/// Rebuilds, from the draws of the seeded rng, the values that
/// `x = (0..10).nondet()` takes in each execution of a program run under
/// Arbitrary with seed 42, where `x` comes after a Boolean choice if
/// `bool_first`. Then `x` explores its values twice: before and after the
/// Boolean is flipped.
///
/// The scheduler and the worklist draw from the same rng under Arbitrary:
/// once per scheduling decision, and once per popped revisit. `sched` gives
/// the number of scheduling decisions in each execution before the first
/// choice, between the two choices, and after the last one. Choices draw when
/// they are handled and when a forward revisit picks among at least two
/// values; if `draw_on_replay`, also each time they are replayed.
fn modelled_x_order(bool_first: bool, sched: [usize; 3], draw_on_replay: bool) -> Vec<usize> {
    use rand::{RngExt, SeedableRng};
    let mut rng = rand_pcg::Pcg64Mcg::seed_from_u64(42);
    // What the scheduler draws to pick among one runnable thread.
    let schedule = |rng: &mut rand_pcg::Pcg64Mcg, n: usize| {
        for _ in 0..n {
            rand::seq::index::sample(rng, 1, 1);
        }
    };
    let draw_bool = |rng: &mut rand_pcg::Pcg64Mcg| rng.random_range(0..=1) == 0;
    let draw_x = |rng: &mut rand_pcg::Pcg64Mcg| rng.random_range(0..=9usize);
    // Popping a revisit that is alone at the top stamp.
    let pop = |rng: &mut rand_pcg::Pcg64Mcg| rng.random_range(0..1usize);

    let mut explored = Vec::new();
    for pass in 0..if bool_first { 2 } else { 1 } {
        // The first execution of the pass, in which x is handled.
        schedule(&mut rng, sched[0]);
        if bool_first {
            if pass == 0 {
                draw_bool(&mut rng);
            } else if draw_on_replay {
                draw_bool(&mut rng);
            }
            schedule(&mut rng, sched[1]);
        }
        let init = draw_x(&mut rng);
        schedule(&mut rng, sched[2]);
        explored.push(init);
        // The untried values, descending at first, picked by index and
        // removed with `swap_remove`, as the choice label does.
        let mut untried: Vec<usize> = (0..10).rev().filter(|&v| v != init).collect();
        while !untried.is_empty() {
            pop(&mut rng); // x's revisit
            let idx = if untried.len() > 1 { rng.random_range(0..untried.len()) } else { 0 };
            explored.push(untried.swap_remove(idx));
            schedule(&mut rng, sched[0]);
            if bool_first {
                if draw_on_replay {
                    draw_bool(&mut rng);
                }
                schedule(&mut rng, sched[1]);
            }
            if draw_on_replay {
                draw_x(&mut rng);
            }
            schedule(&mut rng, sched[2]);
        }
        if bool_first && pass == 0 {
            pop(&mut rng); // the Boolean's flip
        }
    }
    explored
}

/// Checks that `explored`, the values of x in each execution, match
/// `modelled_x_order` without replay draws for some numbers of scheduling
/// decisions, and with replay draws for none, so as not to hard-code the
/// scheduler's numbers. Each draw takes one step of the rng, so the two models
/// never make the same sequence of draws: with replay draws, every execution
/// after the first takes more steps.
fn assert_replays_do_not_draw(bool_first: bool, explored: &[usize]) {
    let settings = || {
        let between = if bool_first { 0..=3 } else { 0..=0 };
        (0..=3).flat_map(move |before| {
            between
                .clone()
                .flat_map(move |mid| (0..=3).map(move |after| [before, mid, after]))
        })
    };
    assert!(
        settings().any(|sched| modelled_x_order(bool_first, sched, false) == explored),
        "{:?} matches no order in which replays do not draw from the rng",
        explored
    );
    assert!(
        !settings().any(|sched| modelled_x_order(bool_first, sched, true) == explored),
        "{:?} matches an order in which replays draw from the rng",
        explored
    );
}

#[test]
fn test_nondet_range_replay_does_not_draw_from_the_seeded_rng() {
    // Under Arbitrary, x must not draw when it is replayed, which it is in
    // every execution after the first.
    let explored = explored_values(arbitrary_with_seed(42), || (0..10usize).nondet());
    assert_eq!(explored.len(), 10);
    assert_replays_do_not_draw(false, &explored);
}

#[test]
fn test_nondet_bool_replay_does_not_draw_from_the_seeded_rng() {
    // The same for a Boolean, replayed while x explores its values. The
    // second pass of x also checks that the last pick of the first pass, with
    // a single value left, did not draw.
    let explored = explored_values(arbitrary_with_seed(42), || {
        let _ = <bool>::nondet();
        (0..10usize).nondet()
    });
    assert_eq!(explored.len(), 20);
    assert_replays_do_not_draw(true, &explored);
}

#[test]
fn test_nondet_range_ltr_explores_values_in_ascending_order() {
    // Under LTR (the default), choices do not draw from the rng, so the order
    // is the same for every seed.
    for seed in SEEDS {
        let config = Config::builder().with_seed(seed).build();
        assert_eq!(
            explored_values(config, || (0..20usize).nondet()),
            (0..20).collect::<Vec<_>>(),
            "seed {}",
            seed
        );
    }
}

#[test]
fn test_nondet_inclusive_range_ltr_explores_values_in_ascending_order() {
    for seed in SEEDS {
        let config = Config::builder().with_seed(seed).build();
        assert_eq!(
            explored_values(config, || (7..=25usize).nondet()),
            (7..=25).collect::<Vec<_>>(),
            "seed {}",
            seed
        );
    }
}

#[test]
#[allow(deprecated)]
fn test_nondet_bool_ltr_explores_false_then_true() {
    // All three ways to make a Boolean choice: `<bool>::nondet()`, `nondet()`,
    // and `named_nondet` without predetermined values.
    let programs: [(&str, fn() -> bool); 3] = [
        ("<bool>::nondet()", || <bool>::nondet()),
        ("nondet()", || nondet()),
        ("named_nondet", || named_nondet("free_choice")),
    ];
    for (name, program) in programs {
        for seed in SEEDS {
            let config = Config::builder().with_seed(seed).build();
            assert_eq!(
                explored_values(config, program),
                vec![false, true],
                "{} with seed {}",
                name,
                seed
            );
        }
    }
}

#[test]
fn test_nondet_ltr_exploration_does_not_depend_on_the_seed() {
    // Booleans and ranges, in two threads: the whole sequence of executions is
    // the same for every seed.
    fn program() -> (bool, usize, bool) {
        let h = thread::spawn(|| (<bool>::nondet(), (3..6usize).nondet()));
        let c = <bool>::nondet();
        let (a, b) = h.join().unwrap();
        (a, b, c)
    }
    let first = explored_values(Config::builder().with_seed(SEEDS[0]).build(), program);
    assert_eq!(first.len(), 2 * 3 * 2);
    assert_eq!(first[0], (false, 3, false));
    for seed in &SEEDS[1..] {
        let config = Config::builder().with_seed(*seed).build();
        assert_eq!(explored_values(config, program), first, "seed {}", seed);
    }
}

#[test]
fn test_nondet_bool_arbitrary_first_value_depends_on_the_seed() {
    let mut first_values = Vec::new();
    for seed in 0..20 {
        let explored = explored_values(arbitrary_with_seed(seed), || <bool>::nondet());
        assert_eq!(explored.len(), 2, "seed {}", seed);
        assert_ne!(explored[0], explored[1], "seed {}", seed);
        first_values.push(explored[0]);
    }
    assert!(
        first_values.contains(&false) && first_values.contains(&true),
        "first values over seeds 0..20: {:?}",
        first_values
    );
}

#[test]
fn test_nondet_arbitrary_order_is_reproducible_for_a_seed() {
    fn program() -> (bool, usize, bool) {
        let a = <bool>::nondet();
        let b = (0..5usize).nondet();
        (a, b, <bool>::nondet())
    }
    for seed in 0..20 {
        let first = explored_values(arbitrary_with_seed(seed), program);
        assert_eq!(first.len(), 2 * 5 * 2, "seed {}", seed);
        assert_eq!(
            explored_values(arbitrary_with_seed(seed), program),
            first,
            "seed {}",
            seed
        );
    }
}
