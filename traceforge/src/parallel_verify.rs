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

/// The work items of one rayon task.
type Batch = Vec<QueueWorkItem>;

/// The number of work items in `batches`, and of revisits in their queues.
fn count_work(batches: &[Batch]) -> (usize, usize) {
    let items = batches.iter().map(Vec::len).sum();
    let revisits = batches
        .iter()
        .flatten()
        .map(|(_, rq)| rq.values().map(Vec::len).sum::<usize>())
        .sum();
    (items, revisits)
}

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
/// 2. The root worker runs inside the pool, on one of its threads, and
///    performs an initial exploration of `warmup` executions.
/// 3. Then, at each split point, a worker hands out work as new rayon tasks
///    (see `take_surplus_work`): all its saved states (graph snapshots +
///    revisit queues, produced by backward revisits), in batches of
///    `state_batch_size`, and, with `split_revisits_across_workers`,
///    revisits of its current state, one per task, while fewer tasks are
///    outstanding than there are threads.
/// 4. Each rayon task loads its batch and explores it, with a split point
///    every `iterations_until_split` executions. This creates a recursive
///    work-stealing pattern where rayon handles load balancing.
/// 5. The root worker also continues exploring its own state in the same way.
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
    let metrics = Arc::new(RayonQueueMetrics::new(actual_pool_size));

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
                metrics.clone(),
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
    debug_assert!(
        scope_result.is_err() || metrics.outstanding_tasks.load(Ordering::Relaxed) == 0,
        "a task or the root is still counted as outstanding"
    );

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
    /// Number of tasks spawned and not finished, waiting or running, plus the
    /// root while it explores. The root runs on a pool thread, so
    /// `num_workers - outstanding_tasks` threads have no task. With
    /// `split_revisits_across_workers`, decides how many work items a worker
    /// takes from its current state (`take_surplus_work`).
    ///
    /// Rayon balances the tasks that exist, but each work item taken from a
    /// current state costs a copy of the graph, and rayon cannot tell whether
    /// a thread needs one. This count limits those copies to the threads that
    /// have no task. Accessed with relaxed ordering: it is a heuristic, and
    /// stale reads only make a split a bit early or late.
    outstanding_tasks: AtomicUsize,
}

impl RayonQueueMetrics {
    fn new(num_workers: usize) -> Self {
        Self {
            total_spawned: AtomicUsize::new(0),
            frozen_map: Mutex::new(None),
            num_workers,
            // The root.
            outstanding_tasks: AtomicUsize::new(1),
        }
    }
}

/// Stops counting a task, or the root, as outstanding when dropped, so that
/// every way of returning counts.
struct OutstandingTask<'a>(&'a RayonQueueMetrics);

impl Drop for OutstandingTask<'_> {
    fn drop(&mut self) {
        self.0.outstanding_tasks.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Orchestrates the root worker and initial task spawning.
///
/// Runs inside `pool.scope()`, on a pool thread. The root worker:
/// 1. Performs the first `warmup` executions.
/// 2. Freezes the thread index mapping for all future tasks.
/// 3. Hands out its first work items as rayon tasks.
/// 4. Continues exploring its own local state, handing out work each interval.
fn explore_workers_revisit_queue_rayon<'scope, F>(
    scope: &rayon::Scope<'scope>,
    conf: Config,
    f: Arc<F>,
    metrics: Arc<RayonQueueMetrics>,
    results: Arc<Mutex<Vec<(String, Stats)>>>,
    failure: Arc<ParallelFailure>,
) where
    F: Fn() + Send + Sync + 'static,
{
    let warmup = conf.warmup;
    let interval = conf.iterations_until_split;
    let conf = Arc::new(conf);
    // Counted as outstanding from the start (`RayonQueueMetrics::new`).
    let _root_task = OutstandingTask(&metrics);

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
        // split_revisits_across_workers, revisits of the current state.
        // These are the branching points that need to be explored in parallel.
        let batches = take_surplus_work(&must, &conf, &metrics, &failure);
        let (items, revisits) = count_work(&batches);
        println!(
            "\nRevisitQueueRayon: root seeded {} items ({} revisits), batch_size={}, {} workers",
            items, revisits, conf.state_batch_size, metrics.num_workers,
        );
        println!("RevisitQueueRayon per-worker stats:");

        spawn_tasks(scope, batches, &conf, &f, &metrics, &results, &failure, interval);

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
            let surplus = take_surplus_work(&must, &conf, &metrics, &failure);
            spawn_tasks(scope, surplus, &conf, &f, &metrics, &results, &failure, interval);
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
/// 5. Loops: pick a revisit → explore for `interval` executions → hand out
///    work as new rayon tasks (`take_surplus_work`).
/// 6. When the revisit queue is exhausted or a worker panics, records stats
///    and returns the Must instance to the thread-local cache.
///
/// This creates a recursive work-stealing tree: each task can spawn children,
/// and rayon handles scheduling and load balancing across pool threads.
fn rayon_queue_task<'scope, F>(
    scope: &rayon::Scope<'scope>,
    batch: Batch,
    conf: &Arc<Config>,
    f: &Arc<F>,
    metrics: &Arc<RayonQueueMetrics>,
    results: &Arc<Mutex<Vec<(String, Stats)>>>,
    failure: &Arc<ParallelFailure>,
    interval: usize,
    task_id: usize,
) where
    F: Fn() + Send + Sync + 'static,
{
    // Counted as outstanding since it was spawned (`spawn_tasks`).
    let _task = OutstandingTask(metrics);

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
            // interval (and, with split_revisits_across_workers, revisits of
            // the current state). These are new branching points to explore.
            // Distribute them as child rayon tasks.
            let surplus = take_surplus_work(&must, conf, metrics, failure);
            if !surplus.is_empty() {
                let (items, revisits) = count_work(&surplus);
                println!(
                    "  rt{}: split {} items ({} revisits), batch_size={}",
                    task_id, items, revisits, conf.state_batch_size,
                );
            }
            spawn_tasks(scope, surplus, conf, f, metrics, results, failure, interval);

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

/// Spawns a rayon task for each batch, and counts it as outstanding. Spawns
/// nothing once a worker has panicked.
fn spawn_tasks<'scope, F>(
    scope: &rayon::Scope<'scope>,
    batches: Vec<Batch>,
    conf: &Arc<Config>,
    f: &Arc<F>,
    metrics: &Arc<RayonQueueMetrics>,
    results: &Arc<Mutex<Vec<(String, Stats)>>>,
    failure: &Arc<ParallelFailure>,
    interval: usize,
) where
    F: Fn() + Send + Sync + 'static,
{
    if failure.is_stopped() {
        return;
    }
    for batch in batches {
        let conf = conf.clone();
        let f = f.clone();
        let results = results.clone();
        let metrics = metrics.clone();
        let failure = failure.clone();
        let child_id = metrics.total_spawned.fetch_add(1, Ordering::Relaxed);
        metrics.outstanding_tasks.fetch_add(1, Ordering::Relaxed);

        scope.spawn(move |s| {
            rayon_queue_task(
                s, batch, &conf, &f, &metrics, &results, &failure, interval, child_id,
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

/// Collects the work to hand off at a split point, as batches, one per new
/// task: all the saved states, moved whole in batches of `state_batch_size`,
/// and, with `split_revisits_across_workers`, revisits of the current state,
/// one per task, for the threads that neither the outstanding tasks nor the
/// saved states will occupy (see `split_current_state_revisits`). Moving a
/// saved state copies nothing, while each revisit of the current state costs
/// a copy of the graph, so only the latter depends on demand.
fn take_surplus_work(
    must: &Rc<RefCell<Must>>,
    conf: &Config,
    metrics: &RayonQueueMetrics,
    failure: &ParallelFailure,
) -> Vec<Batch> {
    let mut must = must.borrow_mut();
    let mut saved = filter_nonempty_work_items(must.drain_saved_states()).into_iter();
    let mut batches: Vec<Batch> = Vec::new();
    loop {
        let batch: Batch = saved.by_ref().take(conf.state_batch_size.max(1)).collect();
        if batch.is_empty() {
            break;
        }
        batches.push(batch);
    }
    // Once a worker has panicked, nothing more is spawned, so copying graphs
    // would be wasted.
    if conf.split_revisits_across_workers && !failure.is_stopped() {
        let wanted = metrics
            .num_workers
            .saturating_sub(metrics.outstanding_tasks.load(Ordering::Relaxed))
            .saturating_sub(batches.len());
        if wanted > 0 {
            let items = split_current_state_revisits(&mut must, wanted);
            batches.extend(items.into_iter().map(|item| vec![item]));
        }
    }
    batches
}

/// Moves revisits of the current state into up to `parts` new work items.
/// Saved states, the other source of work items, are created only when a
/// worker processes a backward revisit. Without this, a program that
/// branches only through forward revisits (Boolean choices, receives of
/// messages already sent, ...) would run on a single worker, and a revisit at
/// a low stamp would wait until the worker has explored everything above it.
///
/// Takes the entries of the current queue lowest stamp first, since they have
/// the largest subtrees:
/// - a forward revisit of a `Choice` with at least two untried values stays,
///   and its values are split (`split_choice_values`);
/// - any other entry, forward or backward revisit, is moved as a whole into a
///   work item: a copy of the current graph, with a queue holding only that
///   entry.
///
/// The current queue keeps at least one entry. Each work item costs a copy of
/// the graph.
///
/// This is safe because processing an entry reads only the graph up to the
/// entry's stamp, and that part does not change until the entry is processed:
/// entries are popped highest stamp first, a forward revisit changes only its
/// own label and then cuts the graph to its stamp, and a backward revisit
/// moves the current state, with its queue, to the saved states. A backward
/// revisit is queued at the stamp of its send, after its checks, and keeps
/// only events at or below that stamp: those up to its receive, and the
/// porf-prefix of the send. Entries at the same stamp are independent
/// alternatives.
///
/// Must be called between executions (after `explore()` stopped at
/// `max_iterations`), while the current queue belongs to the current graph.
fn split_current_state_revisits(must: &mut Must, parts: usize) -> Vec<QueueWorkItem> {
    enum Take {
        Keep,
        SplitValues,
        Move,
    }

    let (graph, rqueue) = must.current_graph_and_rqueue_mut();
    let mut entries_left: usize = rqueue.values().map(Vec::len).sum();
    let mut items = Vec::new();
    let stamps: Vec<usize> = rqueue.keys().copied().collect();
    for stamp in stamps {
        if items.len() >= parts {
            break;
        }
        let revs = rqueue.get_mut(&stamp).expect("the stamp is in the queue");
        let mut i = 0;
        while i < revs.len() && items.len() < parts {
            let take = match &revs[i] {
                RevisitEnum::ForwardRevisit(rev)
                    if matches!(
                        graph.label(rev.pos),
                        LabelEnum::Choice(ch) if ch.available().len() >= 2
                    ) =>
                {
                    Take::SplitValues
                }
                _ if entries_left > 1 => Take::Move,
                _ => Take::Keep,
            };
            match take {
                Take::Keep => i += 1,
                Take::SplitValues => {
                    let rev = revs[i].clone();
                    items.extend(split_choice_values(graph, stamp, rev, parts - items.len()));
                    i += 1;
                }
                Take::Move => {
                    // `remove` keeps the order of the other entries.
                    let rev = revs.remove(i);
                    entries_left -= 1;
                    items.push((graph.clone(), BTreeMap::from([(stamp, vec![rev])])));
                }
            }
        }
        if revs.is_empty() {
            rqueue.remove(&stamp);
        }
    }
    items
}

/// Splits the untried values of the choice revisited by `rev`, a forward
/// revisit at `stamp` in the current queue, into up to `parts` new work items.
/// The values are sorted and dealt round-robin into at most `parts + 1`
/// shares, so that each share spreads over the whole range. The current graph
/// keeps the first share, and `rev` stays in its queue; each other share goes
/// to a copy of the graph whose queue holds only `rev`. Every value is in
/// exactly one share, so none is explored twice or lost. `set_available`
/// keeps each share sorted, so under LTR it is explored in ascending order.
fn split_choice_values(
    graph: &mut ExecutionGraph,
    stamp: usize,
    rev: RevisitEnum,
    parts: usize,
) -> Vec<QueueWorkItem> {
    let pos = rev.pos();
    let mut values = match graph.label(pos) {
        LabelEnum::Choice(ch) => ch.available().to_vec(),
        _ => unreachable!("the revisited event is a choice"),
    };
    values.sort_unstable();

    let num_shares = (parts + 1).min(values.len());
    let mut shares = vec![Vec::new(); num_shares];
    for (i, value) in values.into_iter().enumerate() {
        shares[i % num_shares].push(value);
    }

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


#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Nondet, SchedulePolicy, TypeNondet};

    /// Explores `program` under `policy` until its first execution ends,
    /// splits the current state with `split_current_state_revisits` into up to
    /// `parts` work items, then explores the current state and each work item
    /// to the end, each with its own `Must`, as the workers of a parallel
    /// exploration would. Returns what `program` returned in each execution,
    /// per worker and in order, the current state's first.
    fn explore_after_split<T: Send + 'static>(
        policy: SchedulePolicy,
        parts: usize,
        program: fn() -> T,
    ) -> Vec<Vec<T>> {
        let values = Arc::new(Mutex::new(Vec::new()));
        let sink = values.clone();
        let f = Arc::new(move || {
            let value = program();
            sink.lock().unwrap().push(value);
        });
        let take = || std::mem::take(&mut *values.lock().unwrap());
        let conf = Config::builder().with_policy(policy).build();
        let pool = ContinuationPool::new();
        let explore_to_the_end = |must: &Rc<RefCell<Must>>| {
            must.borrow_mut().config.max_iterations = None;
            if must.borrow_mut().try_revisit() {
                explore_with_pool(must, &f, &pool);
            }
            take()
        };

        let must = Rc::new(RefCell::new(Must::new(conf.clone(), false)));
        must.borrow_mut().config.max_iterations = Some(1);
        explore_with_pool(&must, &f, &pool);
        let items = split_current_state_revisits(&mut must.borrow_mut(), parts);
        let mut current = take();
        current.extend(explore_to_the_end(&must));
        let mut explored = vec![current];
        for item in items {
            let must = Rc::new(RefCell::new(Must::new(conf.clone(), false)));
            must.borrow_mut().load_state_stack(vec![item]);
            explored.push(explore_to_the_end(&must));
        }
        Must::set_current(None);
        pool.drain_and_free();
        explored
    }

    #[test]
    fn ltr_explores_each_share_in_ascending_order() {
        // The untried values 1..=9 are dealt round-robin into 3 shares; the
        // current state keeps the first one, after the value 0 it explored.
        assert_eq!(
            explore_after_split(SchedulePolicy::LTR, 2, || (0..10usize).nondet()),
            vec![vec![0, 1, 4, 7], vec![2, 5, 8], vec![3, 6, 9]]
        );
    }

    #[test]
    fn arbitrary_explores_each_value_of_a_split_choice_once() {
        for _ in 0..10 {
            let explored =
                explore_after_split(SchedulePolicy::Arbitrary, 2, || (0..10usize).nondet());
            assert_eq!(explored.len(), 3);
            let mut all: Vec<usize> = explored.concat();
            all.sort_unstable();
            assert_eq!(all, (0..10).collect::<Vec<_>>());
        }
    }

    #[test]
    fn moves_forward_revisits_lowest_stamp_first_and_keeps_one() {
        // The first execution is (false, false, false), with one forward
        // revisit (the flip) per Boolean, at increasing stamps. Asked for 5
        // work items, the split moves the flips of a and b, and keeps the flip
        // of c, the last entry of the current queue.
        let program = || (<bool>::nondet(), <bool>::nondet(), <bool>::nondet());
        let (f, t) = (false, true);
        assert_eq!(
            explore_after_split(SchedulePolicy::LTR, 5, program),
            vec![
                vec![(f, f, f), (f, f, t)],
                vec![(t, f, f), (t, f, t), (t, t, f), (t, t, t)],
                vec![(f, t, f), (f, t, t)],
            ]
        );
    }

    #[test]
    fn moves_a_backward_revisit_at_the_lowest_stamp_first() {
        // a's receive reads nothing, then b's send revisits it: a backward
        // revisit, queued at the send's stamp. Then main makes two Boolean
        // choices, at higher stamps. Asked for 1 work item, the split moves
        // the backward revisit.
        let program = || {
            let a = crate::thread::spawn(crate::recv_msg::<u32>);
            let a_id = a.thread().id();
            let b = crate::thread::spawn(move || crate::send_msg(a_id, 1u32));
            b.join().unwrap();
            let flips = (<bool>::nondet(), <bool>::nondet());
            (a.join().unwrap(), flips)
        };
        let (f, t) = (false, true);
        assert_eq!(
            explore_after_split(SchedulePolicy::LTR, 1, program),
            vec![
                vec![(None, (f, f)), (None, (f, t)), (None, (t, f)), (None, (t, t))],
                vec![
                    (Some(1), (f, f)),
                    (Some(1), (f, t)),
                    (Some(1), (t, f)),
                    (Some(1), (t, t)),
                ],
            ]
        );
    }

    #[test]
    fn makes_at_most_the_work_items_asked_for() {
        let program = || (<bool>::nondet(), <bool>::nondet(), <bool>::nondet());
        let explored = explore_after_split(SchedulePolicy::LTR, 1, program);
        assert_eq!(explored.iter().map(Vec::len).collect::<Vec<_>>(), vec![4, 4]);
        for policy in [SchedulePolicy::LTR, SchedulePolicy::Arbitrary] {
            for parts in 1..=4 {
                let explored = explore_after_split(policy, parts, program);
                assert_eq!(explored.len(), 1 + parts.min(2), "{:?}, {} parts", policy, parts);
                let mut all = explored.concat();
                all.sort_unstable();
                all.dedup();
                assert_eq!(all.len(), 8, "{:?}, {} parts", policy, parts);
            }
        }
    }
}
