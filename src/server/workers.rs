//! SQL CPU workers: the threads that run statement steps.
//!
//! `max_sql_workers` threads start before the allocator freezes, each with
//! the fixed query stack. The reactor hands them one batch of queued
//! connection steps at a time and waits for the batch to finish, so no step
//! runs while the reactor touches the engine or a connection. Steps pass the
//! execution gate: shared steps run together, an exclusive step runs alone
//! (see `crate::sql::step_gate`). With one active worker every step is
//! exclusive, since nothing could run beside it.
//!
//! `sql_workers` (1 to `max_sql_workers`) says how many workers take steps.
//! The count changes only between batches, so a worker retiring from the
//! active range has already finished its step; it parks until it is active
//! again. Waiting and waking use the threads' own parkers, which the standard
//! library creates when it starts a thread, so neither allocates.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::thread::{JoinHandle, Thread};
use std::time::Instant;

use crate::mem::budget::Budget;
use crate::mem::fixed_vec::FixedVec;
use crate::mem::mutex::Mutex;

/// One step of a batch, run on a worker with the execution gate held.
pub(super) trait BatchStep: Sync {
    /// Whether item `index` must run alone. The worker that claimed the item
    /// asks once, before it passes the gate.
    fn exclusive(&self, index: usize) -> bool;

    /// Runs item `index`. Each index of a batch runs exactly once.
    fn run(&self, worker: usize, index: usize);
}

const PARKED: u8 = 0;
const SEEKING: u8 = 1;
const RUNNING: u8 = 2;

/// What `/metrics` reports for one worker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WorkerSample {
    pub(super) busy_nanoseconds: u64,
    pub(super) steps: u64,
    /// Steps that ran beside other steps.
    pub(super) shared_steps: u64,
    pub(super) parked: bool,
}

struct Worker {
    thread: OnceLock<Thread>,
    state: AtomicU8,
    busy_nanoseconds: AtomicU64,
    steps: AtomicU64,
    shared_steps: AtomicU64,
}

/// A batch's items, published to the workers while the reactor waits.
struct Batch {
    /// Erased borrow of the reactor's step, valid while `remaining` is not
    /// zero: the reactor does not return from [`SqlWorkers::run_batch`]
    /// until every item finished.
    step: Option<*const (dyn BatchStep + 'static)>,
    next: usize,
    len: usize,
    /// The thread waiting for the batch.
    waiter: Option<Thread>,
}

// The pointer is only dereferenced while the reactor waits on the batch.
unsafe impl Send for Batch {}

struct Shared {
    workers: FixedVec<Worker>,
    /// `sql_workers`: workers with a lower index take steps.
    active: AtomicUsize,
    batch: Mutex<Batch>,
    remaining: AtomicUsize,
    /// Admits steps to the engine: shared steps read together, an exclusive
    /// step writes alone. A step takes the gate before it starts and keeps
    /// it to its end, so it never waits for the gate while it holds an
    /// engine lock, and the gate cannot deadlock.
    gate: std::sync::RwLock<()>,
    started: AtomicUsize,
    shutdown: AtomicBool,
}

/// The worker threads and the batches the reactor gives them.
pub(super) struct SqlWorkers {
    shared: &'static Shared,
    threads: FixedVec<Option<JoinHandle<()>>>,
}

impl SqlWorkers {
    pub(super) const fn budget_bytes(max_sql_workers: usize) -> usize {
        max_sql_workers.saturating_mul(
            core::mem::size_of::<Worker>()
                .saturating_add(core::mem::size_of::<Option<JoinHandle<()>>>()),
        )
    }

    /// Starts `max_sql_workers` threads, `active` of them taking steps.
    /// Returns once every thread runs. Call before freezing the allocator:
    /// starting threads allocates their handles. Each worker first installs
    /// `install`, the engine's process resources; the rest of the engine's
    /// thread-local state moves to whichever thread runs a step.
    pub(super) fn start(
        budget: &mut Budget,
        max_sql_workers: usize,
        active: usize,
        stack_bytes: usize,
        install: &crate::sql::thread_carry::ThreadInstall,
    ) -> Result<Self, super::ServerSetupError> {
        assert!((1..=max_sql_workers).contains(&active));
        let mut workers = FixedVec::new(budget, "sql_workers", max_sql_workers)?;
        let threads = FixedVec::new(budget, "sql_worker_threads", max_sql_workers)?;
        for _ in 0..max_sql_workers {
            workers
                .push(Worker {
                    thread: OnceLock::new(),
                    state: AtomicU8::new(SEEKING),
                    busy_nanoseconds: AtomicU64::new(0),
                    steps: AtomicU64::new(0),
                    shared_steps: AtomicU64::new(0),
                })
                .expect("sized to max_sql_workers");
        }
        // Startup memory: the workers share this for the process lifetime.
        let shared: &'static Shared = Box::leak(Box::new(Shared {
            workers,
            active: AtomicUsize::new(active),
            batch: Mutex::new(Batch {
                step: None,
                next: 0,
                len: 0,
                waiter: Some(std::thread::current()),
            }),
            remaining: AtomicUsize::new(0),
            gate: std::sync::RwLock::new(()),
            started: AtomicUsize::new(0),
            shutdown: AtomicBool::new(false),
        }));
        let mut pool = Self { shared, threads };
        for index in 0..max_sql_workers {
            let install = install.clone();
            let handle = std::thread::Builder::new()
                .name(format!("pos3ql-sql-{index}"))
                .stack_size(stack_bytes)
                .spawn(move || {
                    install.install();
                    work(shared, index)
                })
                .map_err(|error| super::ServerSetupError::Io("start SQL worker", error))?;
            let _ = shared.workers[index].thread.set(handle.thread().clone());
            pool.threads
                .push(Some(handle))
                .expect("sized to max_sql_workers");
        }
        while shared.started.load(Ordering::Acquire) != max_sql_workers {
            std::thread::park();
        }
        shared
            .batch
            .lock()
            .expect("worker batch lock poisoned")
            .waiter = None;
        Ok(pool)
    }

    pub(super) fn max(&self) -> usize {
        self.shared.workers.len()
    }

    pub(super) fn active(&self) -> usize {
        self.shared.active.load(Ordering::Acquire)
    }

    /// Changes how many workers take steps. Runs between batches, so every
    /// retiring worker is idle; added workers wake for the next batch.
    pub(super) fn set_active(&self, active: usize) {
        assert!((1..=self.max()).contains(&active));
        assert_eq!(self.shared.remaining.load(Ordering::Acquire), 0);
        let previous = self.shared.active.swap(active, Ordering::AcqRel);
        for index in previous..active {
            self.unpark(index);
        }
    }

    pub(super) fn sample(&self, index: usize) -> WorkerSample {
        let worker = &self.shared.workers[index];
        WorkerSample {
            busy_nanoseconds: worker.busy_nanoseconds.load(Ordering::Relaxed),
            steps: worker.steps.load(Ordering::Relaxed),
            shared_steps: worker.shared_steps.load(Ordering::Relaxed),
            parked: worker.state.load(Ordering::Acquire) == PARKED,
        }
    }

    /// Runs items `0..len` of `step` on the active workers and returns when
    /// all have finished. The reactor thread waits meanwhile.
    pub(super) fn run_batch(&self, step: &(dyn BatchStep + '_), len: usize) {
        if len == 0 {
            return;
        }
        let shared = self.shared;
        assert_eq!(shared.remaining.load(Ordering::Acquire), 0);
        shared.remaining.store(len, Ordering::Release);
        // Lifetime erasure: this call outlives every use of the pointer.
        let erased: *const (dyn BatchStep + '_) = step;
        let erased: *const (dyn BatchStep + 'static) = unsafe { core::mem::transmute(erased) };
        {
            let mut batch = shared.batch.lock().expect("worker batch lock poisoned");
            assert!(batch.step.is_none());
            *batch = Batch {
                step: Some(erased),
                next: 0,
                len,
                waiter: Some(std::thread::current()),
            };
        }
        for index in 0..self.active().min(len) {
            self.unpark(index);
        }
        while shared.remaining.load(Ordering::Acquire) != 0 {
            std::thread::park();
        }
        let mut batch = shared.batch.lock().expect("worker batch lock poisoned");
        assert_eq!(batch.next, batch.len);
        batch.step = None;
        batch.waiter = None;
    }

    fn unpark(&self, index: usize) {
        if let Some(thread) = self.shared.workers[index].thread.get() {
            thread.unpark();
        }
    }
}

impl Drop for SqlWorkers {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::Release);
        for index in 0..self.max() {
            self.unpark(index);
        }
        for handle in self.threads.as_mut_slice() {
            if let Some(handle) = handle.take() {
                let _ = handle.join();
            }
        }
    }
}

/// Aborts the process when a step panics: the reactor waiting for the batch
/// could otherwise never learn that the step ended. Release builds abort on
/// panic already; this gives test builds the same outcome. The message goes
/// straight to standard error, because a test harness captures the panic
/// hook's output and loses it when the process aborts.
fn abort_after_step_panic(payload: &(dyn core::any::Any + Send)) -> ! {
    let message = payload
        .downcast_ref::<&'static str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-text panic payload");
    for part in [
        "pos3ql: SQL worker step panicked: ".as_bytes(),
        message.as_bytes(),
        b"; aborting\n",
    ] {
        // SAFETY: writes initialized bytes to the process's standard error.
        unsafe { libc::write(2, part.as_ptr().cast(), part.len()) };
    }
    std::process::abort();
}

fn work(shared: &'static Shared, index: usize) {
    crate::mem::per_worker::enter_worker(index);
    let starter = shared
        .batch
        .lock()
        .expect("worker batch lock poisoned")
        .waiter
        .clone()
        .expect("the starting thread waits for every worker");
    shared.started.fetch_add(1, Ordering::AcqRel);
    starter.unpark();
    drop(starter);
    let worker = &shared.workers[index];
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }
        let claimed = if index < shared.active.load(Ordering::Acquire) {
            let mut batch = shared.batch.lock().expect("worker batch lock poisoned");
            match (batch.step, batch.waiter.clone()) {
                (Some(step), Some(waiter)) if batch.next < batch.len => {
                    let item = batch.next;
                    batch.next += 1;
                    Some((step, item, waiter))
                }
                _ => None,
            }
        } else {
            None
        };
        let Some((step, item, waiter)) = claimed else {
            worker.state.store(PARKED, Ordering::Release);
            std::thread::park();
            worker.state.store(SEEKING, Ordering::Release);
            continue;
        };
        worker.state.store(RUNNING, Ordering::Release);
        let started = Instant::now();
        let outcome = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            // The reactor waits in `run_batch` until `remaining` reaches zero,
            // so the step outlives every use here.
            let exclusive =
                shared.active.load(Ordering::Acquire) == 1 || unsafe { (*step).exclusive(item) };
            if exclusive {
                let _gate = shared.gate.write().expect("execution gate poisoned");
                unsafe { (*step).run(index, item) };
            } else {
                let _gate = shared.gate.read().expect("execution gate poisoned");
                let _shared = crate::sql::step_gate::SharedStep::enter();
                unsafe { (*step).run(index, item) };
                // No key claim outlives its step.
                crate::storage::key_claims::release_all();
                worker.shared_steps.fetch_add(1, Ordering::Relaxed);
            }
        }));
        if let Err(payload) = outcome {
            abort_after_step_panic(&*payload);
        }

        let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        worker
            .busy_nanoseconds
            .fetch_add(elapsed, Ordering::Relaxed);
        worker.steps.fetch_add(1, Ordering::Relaxed);
        worker.state.store(SEEKING, Ordering::Release);
        if shared.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            waiter.unpark();
        }
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use super::{BatchStep, SqlWorkers};
    use crate::mem::budget::Budget;

    std::thread_local! {
        static MARK: u8 = const { 0 };
    }

    /// A thread-local address names the calling thread without allocating.
    fn thread_mark() -> usize {
        MARK.with(|mark| core::ptr::from_ref(mark).addr())
    }

    /// Counts how often each item ran and on which thread, and checks what
    /// ran beside an exclusive item. Items below `shared` are shared.
    struct Counting {
        shared: usize,
        runs: [AtomicU32; 64],
        threads: [AtomicUsize; 64],
        inside: AtomicUsize,
        overlapped: AtomicUsize,
        exclusive_overlapped: AtomicUsize,
        shared_flag_wrong: AtomicUsize,
    }

    impl Counting {
        fn new() -> Self {
            Self::with_shared(0)
        }

        fn with_shared(shared: usize) -> Self {
            Self {
                shared,
                runs: core::array::from_fn(|_| AtomicU32::new(0)),
                threads: core::array::from_fn(|_| AtomicUsize::new(0)),
                inside: AtomicUsize::new(0),
                overlapped: AtomicUsize::new(0),
                exclusive_overlapped: AtomicUsize::new(0),
                shared_flag_wrong: AtomicUsize::new(0),
            }
        }
    }

    impl BatchStep for Counting {
        fn exclusive(&self, index: usize) -> bool {
            index >= self.shared
        }

        fn run(&self, _worker: usize, index: usize) {
            let exclusive = index >= self.shared;
            if exclusive == crate::sql::step_gate::in_shared_step() {
                self.shared_flag_wrong.fetch_add(1, Ordering::Relaxed);
            }
            if self.inside.fetch_add(1, Ordering::AcqRel) != 0 {
                self.overlapped.fetch_add(1, Ordering::Relaxed);
            }
            self.runs[index].fetch_add(1, Ordering::Relaxed);
            self.threads[index].store(thread_mark(), Ordering::Relaxed);
            // Linger so concurrent items can meet.
            for _ in 0..50 {
                std::thread::yield_now();
            }
            if exclusive && self.inside.load(Ordering::Acquire) != 1 {
                self.exclusive_overlapped.fetch_add(1, Ordering::Relaxed);
            }
            self.inside.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn start(max: usize, active: usize) -> (SqlWorkers, Budget) {
        let mut budget = Budget::new(SqlWorkers::budget_bytes(max));
        let install = crate::sql::thread_carry::ThreadInstall::capture();
        let workers = SqlWorkers::start(&mut budget, max, active, 1 << 20, &install).unwrap();
        assert_eq!(budget.remaining(), 0, "worker memory is charged exactly");
        (workers, budget)
    }

    #[test]
    fn batches_run_every_item_once_one_at_a_time_without_allocating() {
        let (workers, _budget) = start(4, 4);
        let step = Counting::new();
        for _ in 0..50 {
            crate::mem::guard::forbid_alloc(|| workers.run_batch(&step, 64));
        }
        for runs in &step.runs {
            assert_eq!(runs.load(Ordering::Relaxed), 50);
        }
        assert_eq!(step.overlapped.load(Ordering::Relaxed), 0);
        let steps: u64 = (0..workers.max())
            .map(|index| workers.sample(index).steps)
            .sum();
        assert_eq!(steps, 50 * 64);
        let caller = thread_mark();
        assert!(
            step.threads
                .iter()
                .all(|thread| thread.load(Ordering::Relaxed) != caller),
            "the caller only waits; workers run the steps"
        );
    }

    #[test]
    fn retired_workers_take_no_steps_and_added_workers_do() {
        let (workers, _budget) = start(3, 3);
        workers.set_active(1);
        let step = Counting::new();
        let before: [u64; 3] = core::array::from_fn(|index| workers.sample(index).steps);
        for _ in 0..20 {
            workers.run_batch(&step, 8);
        }
        assert_eq!(workers.sample(0).steps - before[0], 160);
        assert_eq!(workers.sample(1).steps, before[1]);
        assert_eq!(workers.sample(2).steps, before[2]);
        while !(workers.sample(1).parked && workers.sample(2).parked) {
            std::thread::yield_now();
        }
        workers.set_active(3);
        assert_eq!(workers.active(), 3);
        for _ in 0..200 {
            workers.run_batch(&step, 8);
        }
        let total: u64 = (0..3).map(|index| workers.sample(index).steps).sum();
        assert_eq!(total, before.iter().sum::<u64>() + 160 + 1600);
        for runs in &step.runs[..8] {
            assert_eq!(runs.load(Ordering::Relaxed), 220);
        }
        assert_eq!(step.overlapped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn shared_steps_run_together_and_exclusive_steps_alone() {
        let (workers, _budget) = start(4, 4);
        let step = Counting::with_shared(48);
        for _ in 0..40 {
            crate::mem::guard::forbid_alloc(|| workers.run_batch(&step, 64));
        }
        for runs in &step.runs {
            assert_eq!(runs.load(Ordering::Relaxed), 40);
        }
        assert_eq!(step.shared_flag_wrong.load(Ordering::Relaxed), 0);
        assert_eq!(step.exclusive_overlapped.load(Ordering::Relaxed), 0);
        assert!(
            step.overlapped.load(Ordering::Relaxed) > 0,
            "shared steps ran beside each other"
        );
        let shared: u64 = (0..4).map(|index| workers.sample(index).shared_steps).sum();
        assert_eq!(shared, 40 * 48);
    }

    #[test]
    fn one_active_worker_runs_every_step_exclusively() {
        let (workers, _budget) = start(2, 1);
        let step = Counting::with_shared(8);
        workers.run_batch(&step, 8);
        assert_eq!(workers.sample(0).shared_steps, 0);
        assert_eq!(step.overlapped.load(Ordering::Relaxed), 0);
        // Every item ran exclusively, though it asked to share.
        assert_eq!(step.shared_flag_wrong.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn dropping_the_pool_stops_and_joins_every_worker() {
        let (workers, _budget) = start(2, 1);
        let step = Counting::new();
        workers.run_batch(&step, 3);
        drop(workers);
        let runs: u32 = step.runs[..3]
            .iter()
            .map(|runs| runs.load(Ordering::Relaxed))
            .sum();
        assert_eq!(runs, 3);
    }
}
