use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use crate::event_label::LabelEnum;
use crate::exec_graph::ExecutionGraph;
use crate::must::Must;
use crate::revisit::RevisitEnum;
use crate::runtime::execution::Execution;
use crate::runtime::thread::continuation::{ContinuationPool, CONTINUATION_POOL};
use crate::{Config, Stats};

/// Frozen thread index mapping passed from parent to child workers.
/// Ensures that `named_nondet` computes the same thread indices as in
/// sequential exploration, so `predetermined_choices` are looked up correctly.
/// Uses `Vec<u32>` (origination_vec / spawn lineage paths) as the thread key,
/// which is stable across executions unlike ThreadId.
type FrozenMap = Option<HashMap<String, HashMap<Vec<u32>, usize>>>;

/// A work item for the RevisitQueueRayon strategy.
/// Contains an execution graph snapshot and its pending revisit queue.
/// These are produced by `drain_saved_states()` and distributed to rayon tasks.
type QueueWorkItem = (ExecutionGraph, BTreeMap<usize, Vec<RevisitEnum>>);

type PanicPayload = Box<dyn Any + Send>;

// =============================================================================
// Failures shared by all workers
// =============================================================================

/// What the workers of one parallel exploration share about failures.
///
/// The first worker to find a failure claims it with [`ParallelFailure::claim`],
/// which `Must::store_replay_information` calls on the failing thread before the
/// panic unwinds. Only that worker writes the error trace, and its panic is the one
/// `verify_partitioned_rayon` re-raises, so the reported failure is the one whose
/// trace is in the file.
///
/// Every panic that reaches a worker's catch site sets the stop flag, and then all
/// workers stop within one execution. A claim alone does not, because it is not
/// always followed by a panic: `traceforge::assert` with `keep_going_after_error`
/// records the failure and continues, as sequential exploration does.
///
/// Nothing is written to this struct until a failure is found, so the check after
/// each execution stays a cache hit (see [`StopFlag`]).
pub(crate) struct ParallelFailure {
    stop: StopFlag,
    claimed: AtomicBool,
    /// The panic of the worker that claimed the failure.
    winner_panic: Mutex<Option<PanicPayload>>,
    /// The first other panic: one from a worker that claimed nothing (for example an
    /// internal error outside an execution), or from a worker that lost the claim.
    /// Re-raised only if the winner's panic never arrives.
    other_panic: Mutex<Option<PanicPayload>>,
}

/// The stop flag, alone in a 128-byte block (two cache lines, for CPUs that
/// prefetch lines in pairs). Otherwise writes next to it, such as the reference
/// counts of the `Arc<ParallelFailure>`, which change whenever a task is spawned,
/// would make the next per-execution check in every worker a cache miss.
#[repr(align(128))]
struct StopFlag(AtomicBool);

const _: () = assert!(
    std::mem::align_of::<StopFlag>() == 128 && std::mem::size_of::<StopFlag>() == 128
);

impl ParallelFailure {
    fn new() -> Self {
        Self {
            stop: StopFlag(AtomicBool::new(false)),
            claimed: AtomicBool::new(false),
            winner_panic: Mutex::new(None),
            other_panic: Mutex::new(None),
        }
    }

    /// Claims the failure. Returns true for the first caller only.
    pub(crate) fn claim(&self) -> bool {
        self.claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// True once a worker has panicked. Called after every execution, so a single
    /// relaxed load: seeing the flag one execution late is harmless.
    #[inline]
    pub(crate) fn is_stopped(&self) -> bool {
        self.stop.0.load(Ordering::Relaxed)
    }

    /// Keeps a worker's panic for re-raising, and stops all workers.
    fn record_panic(&self, payload: PanicPayload, won_claim: bool) {
        let slot = if won_claim {
            &self.winner_panic
        } else {
            &self.other_panic
        };
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(payload);
        }
        drop(slot);
        // Relaxed is enough: the payload is read after pool.scope returns, and
        // rayon's join orders that read after this write.
        self.stop.0.store(true, Ordering::Relaxed);
    }

    fn take_winner_panic(&self) -> Option<PanicPayload> {
        self.winner_panic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    fn take_other_panic(&self) -> Option<PanicPayload> {
        self.other_panic
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }
}

fn panic_message(payload: &PanicPayload) -> String {
    if let Some(&s) = payload.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        format!("{:?}", payload)
    }
}

/// Handles a panic caught around a worker's exploration loop: prints it, keeps its
/// payload for re-raising, and stops all workers.
fn handle_worker_panic(
    failure: &ParallelFailure,
    must: &Rc<RefCell<Must>>,
    worker: &str,
    payload: PanicPayload,
) {
    let claim = must.try_borrow().ok().and_then(|m| m.failure_claim());
    eprintln!("\n!!! PANIC in rayon worker {} !!!", worker);
    eprintln!("Panic message: {}", panic_message(&payload));
    match claim {
        Some(true) => {
            eprintln!("This worker found the first failure. All workers will stop.\n")
        }
        Some(false) => eprintln!(
            "Another worker found a failure first, so this failure is not re-raised \
             and its trace is not written. All workers will stop.\n"
        ),
        None => eprintln!(
            "This panic was not recorded as a failure, so no trace was written for it. \
             All workers will stop.\n"
        ),
    }
    failure.record_panic(payload, claim == Some(true));
}

// =============================================================================
// Public entry point
// =============================================================================

/// Rayon-based parallel verification using the RevisitQueueRayon strategy.
///
/// # Architecture
///
/// 1. A rayon thread pool is created with `num_threads` workers.
/// 2. The root worker (worker 0) runs on the calling thread and performs an
///    initial exploration of `iterations_until_split` executions.
/// 3. After the initial exploration, backward revisits produce saved states
///    (graph snapshots + revisit queues). These are drained and distributed
///    as rayon tasks — each task gets a batch of work items. With
///    `split_revisits_across_workers`, the untried values of a nondet choice
///    in the current state are also split into work items (see
///    `split_current_choice_values`).
/// 4. Each rayon task loads its batch, explores for `interval` executions,
///    then drains its own saved states (and, with
///    `split_revisits_across_workers`, splits a choice of its current state)
///    and spawns new rayon tasks for them.
///    This creates a recursive work-stealing pattern where rayon handles
///    load balancing automatically.
/// 5. The root worker also continues exploring its own local state in a loop,
///    spawning new tasks for any saved states it produces.
/// 6. When all tasks exhaust their revisit queues, the scope exits and
///    statistics are aggregated.
///
/// # Failures
///
/// Exploration stops at the first failure, as sequential exploration does. Only
/// the first worker to find a failure writes the error trace, and its panic is
/// re-raised after the summary. The other workers stop within one execution, so
/// the execution counts in the summary are partial.
///
/// # Memory management
///
/// Each `explore()` call creates a fresh `ContinuationPool` that allocates
/// mmap'd generator stacks for green threads. These stacks are explicitly
/// freed via `drain_and_free()` after each explore call. Without this,
/// `ManuallyDrop<Generator>` would prevent the stacks from being munmap'd,
/// leaking mmap regions until the kernel's `vm.max_map_count` limit is hit.
/// See `ContinuationPool::drain_and_free()` for details.
pub fn verify_partitioned_rayon<F>(conf: Config, f: F) -> Stats
where
    F: Fn() + Send + Sync + 'static,
{
    let f = Arc::new(f);
    let start_time = Instant::now();

    let actual_pool_size = conf.partitioned_num_threads.unwrap_or_else(num_cpus::get);
    println!(
        "\n=== RAYON PARALLEL EXPLORATION ===\n\
         Pool size: {}, Branching: {:?}, \
         Warmup: {}, IterationsUntilSplit: {}, BatchSize: {}\n\
         SplitRevisits: {}",
        actual_pool_size,
        conf.partitioned_branching,
        conf.warmup,
        conf.iterations_until_split,
        conf.state_batch_size,
        conf.split_revisits_across_workers,
    );

    let results = Arc::new(Mutex::new(Vec::new()));
    let failure = Arc::new(ParallelFailure::new());

    // Temporary Must for running end-of-exploration callbacks (not used for exploration itself)
    let must = Rc::new(RefCell::new(Must::new(conf.clone(), false)));

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(actual_pool_size)
        .build()
        .expect("Failed to build Rayon thread pool");

    // All exploration happens inside this scope. Rayon guarantees that all
    // spawned tasks complete before the scope exits.
    // The root worker and every task catch their own panics. This catch_unwind
    // is a fallback for a panic outside their exploration loops, so that it does
    // not prevent the final summary from being printed.
    let scope_result = catch_unwind(AssertUnwindSafe(|| {
        pool.scope(|s| {
            explore_workers_revisit_queue_rayon(
                s,
                conf.clone(),
                f.clone(),
                actual_pool_size,
                results.clone(),
                failure.clone(),
            );
        });
    }));

    if let Err(ref e) = scope_result {
        eprintln!("\n!!! PANIC in rayon scope !!!");
        eprintln!("Panic message: {}", panic_message(e));
        eprintln!("Final results will still be printed below.\n");
    }

    // --- Post-exploration: aggregate results ---

    let worker_results = results.lock().unwrap().clone();

    let mut total_stats = Stats::default();
    for (_, stats) in &worker_results {
        total_stats.add(stats);
    }

    must.borrow_mut().run_metrics_at_end();

    let elapsed = start_time.elapsed();
    let total_execs = total_stats.execs + total_stats.block;

    println!("\n=== Rayon Exploration Results ===");
    println!("Total time: {:?}", elapsed);
    println!("Number of workers: {}", worker_results.len());
    println!(
        "Total executions: {} ({} complete, {} blocked)",
        total_execs, total_stats.execs, total_stats.block
    );
    println!("Max graph events: {}", total_stats.max_graph_events);
    let winner_panic = failure.take_winner_panic();
    if failure.is_stopped() {
        println!(
            "Exploration stopped early because of a failure: these counts cover only \
             the executions run before the workers stopped."
        );
        if let (Some(_), Some(path)) = (&winner_panic, &conf.error_trace_file) {
            println!("The trace of the reported failure was written to {}", path);
        }
    }
    println!("=============================================\n");

    // Re-raise a panic after cleanup so CI sees a non-zero exit code. Prefer the
    // panic of the worker that claimed the failure, whose trace is in the error
    // trace file. Otherwise re-raise the first other panic.
    if let Some(payload) = winner_panic
        .or_else(|| failure.take_other_panic())
        .or(scope_result.err())
    {
        std::panic::resume_unwind(payload);
    }

    total_stats
}

// =============================================================================
// RevisitQueueRayon internals
// =============================================================================

/// Shared state across all rayon tasks (thread-safe).
struct RayonQueueMetrics {
    /// Monotonic counter for assigning unique task IDs (for logging).
    total_spawned: AtomicUsize,
    /// Frozen thread index mapping computed by the root worker during its
    /// first exploration. Cloned into each rayon task so that `named_nondet`
    /// produces consistent thread indices across all workers.
    frozen_map: Mutex<FrozenMap>,
    /// Size of the rayon pool.
    num_workers: usize,
    /// Number of spawned tasks that have not started running yet. Only
    /// maintained with `split_revisits_across_workers`, where it decides how
    /// many shares a choice is split into. Accessed with relaxed ordering: it
    /// is a heuristic, and stale reads only make a split a bit early or late.
    pending_tasks: AtomicUsize,
}

/// Orchestrates the root worker and initial task spawning.
///
/// Runs on the calling thread inside `pool.scope()`. The root worker:
/// 1. Performs the first `interval` executions to seed saved states.
/// 2. Freezes the thread index mapping for all future tasks.
/// 3. Distributes saved states as rayon tasks.
/// 4. Continues exploring its own local state, spawning new tasks each interval.
fn explore_workers_revisit_queue_rayon<'scope, F>(
    scope: &rayon::Scope<'scope>,
    conf: Config,
    f: Arc<F>,
    num_workers: usize,
    results: Arc<Mutex<Vec<(String, Stats)>>>,
    failure: Arc<ParallelFailure>,
) where
    F: Fn() + Send + Sync + 'static,
{
    let warmup = conf.warmup;
    let interval = conf.iterations_until_split;
    let batch_size = conf.state_batch_size;
    let conf = Arc::new(conf);
    let metrics = Arc::new(RayonQueueMetrics {
        total_spawned: AtomicUsize::new(0),
        frozen_map: Mutex::new(None),
        num_workers,
        pending_tasks: AtomicUsize::new(0),
    });

    let must = Rc::new(RefCell::new(Must::new((*conf).clone(), false)));
    must.borrow_mut().join_parallel_exploration(failure.clone());
    Must::set_current(Some(must.clone()));
    let root_pool = ContinuationPool::new();
    let root_start = Cell::new(Instant::now());

    // Catch the root's panics as rayon_queue_task does, so that a root failure
    // stops the other workers at once (uncaught, the panic would reach the scope
    // only after every spawned task finished) and the root's stats are recorded.
    let explore_result = catch_unwind(AssertUnwindSafe(|| {
        // --- Phase 1: Root exploration to seed work items ---

        // Run the warmup executions. This populates the execution graph
        // and generates backward revisits (saved states) that become work items.
        must.borrow_mut().config.max_iterations = Some(warmup as u64);
        explore_with_pool(&must, &f, &root_pool);

        // Freeze the thread index mapping so all tasks use consistent indices.
        // This must happen after the first exploration which builds the mapping.
        *metrics.frozen_map.lock().unwrap() = must.borrow().frozen_thread_index_map.clone();

        // Warn if predetermined choices have entries that were not assigned to any thread
        // during warmup. This means the warmup didn't discover all expected threads.
        {
            let must_ref = must.borrow();
            let frozen = must_ref.frozen_thread_index_map.as_ref();
            for (name, thread_choices) in &must_ref.config.predetermined_choices {
                let assigned_count = frozen
                    .and_then(|fm| fm.get(name))
                    .map(|m| m.len())
                    .unwrap_or(0);
                if thread_choices.len() > assigned_count {
                    println!(
                        "WARNING: Choice '{}' has {} predetermined thread entries \
                         but only {} threads were assigned during warmup. \
                         {} entries will have no effect.",
                        name,
                        thread_choices.len(),
                        assigned_count,
                        thread_choices.len() - assigned_count,
                    );
                }
            }
        }

        // --- Phase 2: Distribute initial work items ---

        // Saved states (from backward revisits) and, with
        // split_revisits_across_workers, shares of a choice's untried values.
        // These are the branching points that need to be explored in parallel.
        let items = take_surplus_work(&must, &conf, &metrics);
        let total_revisits: usize = items
            .iter()
            .map(|(_, rq)| rq.values().map(|v| v.len()).sum::<usize>())
            .sum();
        println!(
            "\nRevisitQueueRayon: root seeded {} items ({} revisits), batch_size={}, {} workers",
            items.len(),
            total_revisits,
            batch_size,
            num_workers,
        );
        println!("RevisitQueueRayon per-worker stats:");

        spawn_batched_tasks(
            scope, items, &conf, &f, &metrics, &results, &failure, interval, batch_size,
        );

        // --- Phase 3: Root continues exploring locally ---
        // The root keeps its current state (not drained) and loops: revisit →
        // explore → drain → spawn tasks, until its revisit queue is exhausted
        // or a worker panics.

        root_start.set(Instant::now());
        loop {
            if failure.is_stopped() {
                break;
            }
            if must.borrow().current_rqueue_empty() {
                break;
            }
            if !must.borrow_mut().try_revisit() {
                break;
            }

            let execs_so_far = {
                let s = must.borrow().stats();
                (s.execs + s.block) as u64
            };
            must.borrow_mut().config.max_iterations = Some(execs_so_far + interval as u64);

            explore_with_pool(&must, &f, &root_pool);

            if failure.is_stopped() {
                break;
            }

            // After each interval, distribute surplus work as new tasks
            let surplus = take_surplus_work(&must, &conf, &metrics);
            spawn_batched_tasks(
                scope, surplus, &conf, &f, &metrics, &results, &failure, interval, batch_size,
            );
        }
    }));

    if let Err(e) = explore_result {
        handle_worker_panic(&failure, &must, "root", e);
    }

    // Free root pool stacks now that root is done exploring
    root_pool.drain_and_free();

    // Record root worker stats
    let root_stats = must.borrow().stats();
    let root_execs = root_stats.execs + root_stats.block;
    if root_execs > 0 {
        println!(
            "  root: {} execs, {:.1}s, max_graph_events={}",
            root_execs,
            root_start.get().elapsed().as_secs_f64(),
            root_stats.max_graph_events,
        );
    }
    results
        .lock()
        .unwrap()
        .push(("rayon-root".to_string(), root_stats));
}

// Thread-local cached Must instance for rayon tasks.
// Each rayon pool thread creates at most one Must (expensive: includes
// Telemetry, ReplayInformation, etc.) and reuses it across tasks via
// reset_for_reuse(). The Must is taken out at the start of a task and
// returned at the end, so it's never shared across concurrent tasks.
thread_local! {
    static RAYON_CACHED_MUST: RefCell<Option<Rc<RefCell<Must>>>> = const { RefCell::new(None) };
}

// Thread-local cached ContinuationPool for rayon tasks.
// Reusing the pool across explore() calls within a task (and across tasks
// on the same thread) avoids repeated mmap/munmap syscalls for generator
// stacks. On multi-core systems munmap triggers TLB shootdowns (IPIs to
// all cores), which is especially expensive with many rayon workers.
// The pool is only drain_and_free()'d when the rayon task finishes and
// no subsequent task reuses it (i.e., at thread exit).
thread_local! {
    static RAYON_CACHED_POOL: RefCell<Option<ContinuationPool>> = const { RefCell::new(None) };
}

/// A single rayon task: the recursive building block of parallel exploration.
///
/// Each task:
/// 1. Returns at once if a worker has already panicked.
/// 2. Acquires a Must instance (from thread-local cache or freshly allocated).
/// 3. Restores the frozen thread index mapping for consistent named_nondet.
/// 4. Loads its batch of (graph, rqueue) pairs as a state stack.
/// 5. Loops: pick a revisit → explore for `interval` executions → drain
///    saved states → spawn new rayon tasks for them.
/// 6. When the revisit queue is exhausted or a worker panics, records stats
///    and returns the Must instance to the thread-local cache.
///
/// This creates a recursive work-stealing tree: each task can spawn children,
/// and rayon handles scheduling and load balancing across pool threads.
fn rayon_queue_task<'scope, F>(
    scope: &rayon::Scope<'scope>,
    batch: Vec<QueueWorkItem>,
    conf: &Arc<Config>,
    f: &Arc<F>,
    metrics: &Arc<RayonQueueMetrics>,
    results: &Arc<Mutex<Vec<(String, Stats)>>>,
    failure: &Arc<ParallelFailure>,
    interval: usize,
    batch_size: usize,
    task_id: usize,
) where
    F: Fn() + Send + Sync + 'static,
{
    if conf.split_revisits_across_workers {
        metrics.pending_tasks.fetch_sub(1, Ordering::Relaxed);
    }

    // A worker has panicked: drop this batch unexplored.
    if failure.is_stopped() {
        return;
    }

    // --- Setup: acquire and configure Must + ContinuationPool ---

    let must = RAYON_CACHED_MUST.with(|cached| {
        cached.borrow_mut().take().unwrap_or_else(|| {
            Rc::new(RefCell::new(Must::new((**conf).clone(), false)))
        })
    });
    // Clear accumulated state from previous task on this thread
    must.borrow_mut().reset_for_reuse();
    must.borrow_mut().join_parallel_exploration(failure.clone());
    Must::set_current(Some(must.clone()));

    // Reuse cached pool to avoid mmap/munmap overhead between explore() calls.
    let cont_pool = RAYON_CACHED_POOL.with(|cached| {
        cached.borrow_mut().take().unwrap_or_else(ContinuationPool::new)
    });

    // Restore frozen thread index mapping so begin_execution uses
    // consistent indices for named_nondet across all workers.
    if let Some(ref map) = *metrics.frozen_map.lock().unwrap() {
        must.borrow_mut().frozen_thread_index_map = Some(map.clone());
    }

    // Load the batch: last item becomes current state, rest become saved states.
    must.borrow_mut().load_state_stack(batch);
    Must::set_current(Some(must.clone()));

    // --- Explore loop ---
    // Wrap with catch_unwind so that a panic in one task does not propagate
    // to the rayon scope (which would cause pool.scope() to re-panic and
    // prevent the final summary from being printed). The panic is kept in
    // `failure` and re-raised after the summary.
    let explore_result = catch_unwind(AssertUnwindSafe(|| {
        loop {
            if failure.is_stopped() {
                break;
            }

            // try_revisit() picks the next revisit from the current state's queue.
            // If the current queue is empty, it pops from the saved state stack.
            // Returns false when all revisits are exhausted.
            if !must.borrow_mut().try_revisit() {
                break;
            }

            // Explore for `interval` more executions from this revisit point.
            let execs_so_far = {
                let s = must.borrow().stats();
                (s.execs + s.block) as u64
            };
            must.borrow_mut().config.max_iterations = Some(execs_so_far + interval as u64);

            explore_with_pool(&must, f, &cont_pool);

            if failure.is_stopped() {
                break;
            }

            // Take saved states produced by backward revisits during this
            // interval (and, with split_revisits_across_workers, shares of a
            // choice's untried values). These are new branching points to
            // explore. Distribute them as child rayon tasks.
            let surplus_items = take_surplus_work(&must, conf, metrics);

            if !surplus_items.is_empty() {
                let total_revisits: usize = surplus_items
                    .iter()
                    .map(|(_, rq)| rq.values().map(|v| v.len()).sum::<usize>())
                    .sum();
                println!(
                    "  rt{}: split {} items ({} revisits), batch_size={}",
                    task_id, surplus_items.len(), total_revisits, batch_size,
                );
            }

            spawn_batched_tasks(
                scope, surplus_items, conf, f, metrics, results, failure, interval, batch_size,
            );

            // If current state has no more revisits, the next try_revisit()
            // will pop from saved states (if any) or return false.
            if must.borrow().current_rqueue_empty() {
                break;
            }
        }
    }));

    if let Err(e) = explore_result {
        handle_worker_panic(failure, &must, &format!("rt{}", task_id), e);
    }

    // --- Teardown: record stats and return Must + pool to caches ---

    let worker_stats = must.borrow().stats();
    let total_execs = worker_stats.execs + worker_stats.block;
    if total_execs > 0 {
        let label = format!("rt{}", task_id);
        println!(
            "  {}: {} execs, max_graph_events={}",
            label, total_execs, worker_stats.max_graph_events,
        );
        results.lock().unwrap().push((label, worker_stats));
    }
    RAYON_CACHED_MUST.with(|cached| {
        *cached.borrow_mut() = Some(must);
    });
    RAYON_CACHED_POOL.with(|cached| {
        *cached.borrow_mut() = Some(cont_pool);
    });
}

/// Split work items into batches and spawn a rayon task per batch.
///
/// If split_revisits_across_workers is enabled, first splits work items
/// with many revisits so they can be distributed across multiple workers.
/// Spawns nothing once a worker has panicked.
fn spawn_batched_tasks<'scope, F>(
    scope: &rayon::Scope<'scope>,
    items: Vec<QueueWorkItem>,
    conf: &Arc<Config>,
    f: &Arc<F>,
    metrics: &Arc<RayonQueueMetrics>,
    results: &Arc<Mutex<Vec<(String, Stats)>>>,
    failure: &Arc<ParallelFailure>,
    interval: usize,
    batch_size: usize,
) where
    F: Fn() + Send + Sync + 'static,
{
    if items.is_empty() || failure.is_stopped() {
        return;
    }

    // Optionally split work items by revisits for better load balancing
    let items = if conf.split_revisits_across_workers {
        let num_workers = conf.partitioned_num_threads.unwrap_or_else(num_cpus::get);
        let before_count = items.len();
        let before_revisits: usize = items
            .iter()
            .map(|(_, rq)| rq.values().map(|v| v.len()).sum::<usize>())
            .sum();

        let split_items = split_work_items_by_revisits(items, num_workers);

        let after_count = split_items.len();

        if after_count > before_count {
            let target = (before_revisits / num_workers).max(3);
            println!(
                "  Split {} items ({} revisits) -> {} items (target ~{} revisits/item for {} workers)",
                before_count, before_revisits, after_count, target, num_workers
            );
        }

        split_items
    } else {
        items
    };

    // Batch and spawn tasks
    let mut iter = items.into_iter().peekable();
    while iter.peek().is_some() {
        let batch: Vec<QueueWorkItem> = iter.by_ref().take(batch_size).collect();
        let conf = conf.clone();
        let f = f.clone();
        let results = results.clone();
        let metrics = metrics.clone();
        let failure = failure.clone();
        let child_id = metrics.total_spawned.fetch_add(1, Ordering::Relaxed);
        if conf.split_revisits_across_workers {
            metrics.pending_tasks.fetch_add(1, Ordering::Relaxed);
        }

        scope.spawn(move |s| {
            rayon_queue_task(
                s, batch, &conf, &f, &metrics, &results, &failure, interval, batch_size,
                child_id,
            );
        });
    }
}

/// Filter work items to only those with non-empty revisit queues.
/// Items with empty queues have no branching points left to explore.
fn filter_nonempty_work_items(
    state_stack: Vec<(ExecutionGraph, BTreeMap<usize, Vec<RevisitEnum>>)>,
) -> Vec<QueueWorkItem> {
    state_stack
        .into_iter()
        .filter(|(_, rq)| !rq.is_empty())
        .collect()
}

/// Collects the work to hand off to new tasks after an interval: the saved
/// states and, with `split_revisits_across_workers`, shares of the untried
/// values of one choice in the current state, as many as needed for the
/// workers that the queued tasks will not keep busy.
fn take_surplus_work(
    must: &Rc<RefCell<Must>>,
    conf: &Config,
    metrics: &RayonQueueMetrics,
) -> Vec<QueueWorkItem> {
    let mut must = must.borrow_mut();
    let mut items = filter_nonempty_work_items(must.drain_saved_states());
    if conf.split_revisits_across_workers {
        let wanted = metrics
            .num_workers
            .saturating_sub(metrics.pending_tasks.load(Ordering::Relaxed))
            .saturating_sub(items.len());
        if wanted > 0 {
            items.extend(split_current_choice_values(&mut must, wanted));
        }
    }
    items
}

/// Splits the untried values of one nondet choice of the current state into
/// up to `parts` new work items. Needed because saved states, the other source
/// of work items, are only created by backward revisits, so the forward
/// revisits of choices would otherwise stay with the current worker.
///
/// Picks the lowest-stamp forward revisit of a `Choice` with at least two
/// untried values: it is closest to the root, so it has the largest subtree.
/// Its untried values are dealt round-robin into at most `parts + 1` shares,
/// so that each share spreads over the whole range. The current state keeps
/// the first share. Each other share becomes a work item: a copy of the
/// current graph in which the choice has only that share left, with a queue
/// holding only that choice's revisit. Every untried value is in exactly one
/// share, so none is explored twice or lost, and the forward revisit itself
/// is processed unchanged.
///
/// Must be called between executions (after `explore()` stopped at
/// `max_iterations`), while the current queue belongs to the current graph.
fn split_current_choice_values(must: &mut Must, parts: usize) -> Vec<QueueWorkItem> {
    let (graph, rqueue) = must.current_graph_and_rqueue_mut();

    let found = rqueue.iter().find_map(|(stamp, revs)| {
        revs.iter().find_map(|rev| match (rev, graph.label(rev.pos())) {
            (RevisitEnum::ForwardRevisit(_), LabelEnum::Choice(ch))
                if ch.available().len() >= 2 =>
            {
                // Sorted so that dealing round-robin spreads each share over
                // the whole range.
                let mut values = ch.available().to_vec();
                values.sort_unstable();
                Some((*stamp, rev.clone(), values))
            }
            _ => None,
        })
    });
    let Some((stamp, rev, values)) = found else {
        return Vec::new();
    };

    let num_shares = (parts + 1).min(values.len());
    let mut shares = vec![Vec::new(); num_shares];
    for (i, value) in values.into_iter().enumerate() {
        shares[i % num_shares].push(value);
    }

    let pos = rev.pos();
    let set_share = |g: &mut ExecutionGraph, share: Vec<usize>| match g.label_mut(pos) {
        LabelEnum::Choice(ch) => ch.set_available(share),
        _ => unreachable!("the revisited event is a choice"),
    };

    let mut shares = shares.into_iter();
    let kept = shares.next().expect("at least two shares");
    let items: Vec<QueueWorkItem> = shares
        .map(|share| {
            let mut g = graph.clone();
            set_share(&mut g, share);
            (g, BTreeMap::from([(stamp, vec![rev.clone()])]))
        })
        .collect();
    set_share(graph, kept);
    items
}

/// Split work items with many revisits into smaller chunks for better load balancing.
/// Clones graphs so that revisits for the same graph can be distributed to different workers.
///
/// Target revisits per item is calculated based on total work and available workers:
/// aim for roughly equal distribution across all workers.
fn split_work_items_by_revisits(
    items: Vec<QueueWorkItem>,
    num_workers: usize,
) -> Vec<QueueWorkItem> {
    if items.is_empty() || num_workers == 0 {
        return items;
    }

    // Calculate total revisits and target per work item
    let total_revisits: usize = items
        .iter()
        .map(|(_, rq)| rq.values().map(|v| v.len()).sum::<usize>())
        .sum();

    // Target: distribute work evenly across workers, but don't split too finely
    let target_revisits_per_item = (total_revisits / num_workers).max(10);

    let mut result = Vec::new();

    for (graph, rqueue) in items {
        // Count total revisits in this work item
        let total_revisits_in_item: usize = rqueue.values().map(|v| v.len()).sum();

        if total_revisits_in_item <= target_revisits_per_item {
            // Small enough, keep as-is
            result.push((graph, rqueue));
            continue;
        }

        // Split revisits into chunks
        let num_chunks =
            (total_revisits_in_item + target_revisits_per_item - 1) / target_revisits_per_item;

        // Flatten all revisits into a single vector
        let mut all_revisits: Vec<(usize, RevisitEnum)> = Vec::new();
        for (stamp, revisits) in rqueue {
            for revisit in revisits {
                all_revisits.push((stamp, revisit));
            }
        }

        // Split into chunks and create new work items (with cloned graphs)
        let chunk_size = (all_revisits.len() + num_chunks - 1) / num_chunks;
        for chunk in all_revisits.chunks(chunk_size) {
            let mut new_rqueue = BTreeMap::new();
            for (stamp, revisit) in chunk {
                new_rqueue
                    .entry(*stamp)
                    .or_insert_with(Vec::new)
                    .push(revisit.clone());
            }
            result.push((graph.clone(), new_rqueue));
        }
    }

    result
}

/// Run executions using a caller-provided `ContinuationPool`.
///
/// The pool is reused across calls to avoid mmap/munmap overhead for
/// generator stacks. The caller is responsible for calling
/// `pool.drain_and_free()` when the pool is no longer needed.
fn explore_with_pool<F>(must: &Rc<RefCell<Must>>, f: &Arc<F>, pool: &ContinuationPool)
where
    F: Fn() + Send + Sync + 'static,
{
    must.borrow_mut().started_at = Instant::now();
    Must::set_current(Some(must.clone()));
    CONTINUATION_POOL.set(pool, || loop {
        let f = Arc::clone(f);
        let execution = Execution::new(Rc::clone(must));
        Must::begin_execution(must);
        execution.run(move || f());
        if Must::complete_execution(must) {
            break;
        }
    });
}

