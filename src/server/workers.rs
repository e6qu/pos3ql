//! Startup-bounded SQL dispatch and completion queues.

use core::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::os::fd::RawFd;
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::mem::budget::{Budget, BudgetError};
use crate::mem::fixed_vec::FixedVec;
use crate::mem::mutex::Mutex;

pub(super) trait Task: Send + 'static {
    type Context: Send + 'static;
    type Completion: Send + 'static;

    fn exclusive(&self) -> bool;
    fn run(self, context: &mut Self::Context) -> Self::Completion;
}

const PARKED: u8 = 0;
const SEEKING: u8 = 1;
const RUNNING: u8 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WorkerSample {
    pub(super) busy_nanoseconds: u64,
    pub(super) steps: u64,
    pub(super) shared_steps: u64,
    pub(super) parked: bool,
}

struct Worker {
    state: AtomicU8,
    busy_nanoseconds: AtomicU64,
    steps: AtomicU64,
    shared_steps: AtomicU64,
}

struct Queue<T> {
    slots: FixedVec<Option<T>>,
    head: usize,
    len: usize,
}

impl<T> Queue<T> {
    fn new(budget: &mut Budget, what: &'static str, capacity: usize) -> Result<Self, BudgetError> {
        let mut slots = FixedVec::new(budget, what, capacity)?;
        for _ in 0..capacity {
            slots.push(None).expect("sized to the workspace count");
        }
        Ok(Self {
            slots,
            head: 0,
            len: 0,
        })
    }

    fn push(&mut self, value: T) {
        assert!(
            self.len < self.slots.len(),
            "one dispatch per leased workspace"
        );
        let tail = (self.head + self.len) % self.slots.len();
        self.slots[tail] = Some(value);
        self.len += 1;
    }

    fn pop(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        let value = self.slots[self.head].take().expect("occupied queue slot");
        self.head = (self.head + 1) % self.slots.len();
        self.len -= 1;
        Some(value)
    }
}

struct Queues<J: Task> {
    ready: Queue<J>,
    completed: Queue<J::Completion>,
    active: usize,
    reactor_waiting: bool,
    shutdown: bool,
}

struct Shared<J: Task> {
    workers: FixedVec<Worker>,
    queues: Mutex<Queues<J>>,
    gate: Arc<RwLock<()>>,
    wake_fd: Option<RawFd>,
    started: AtomicUsize,
}

pub(super) struct SqlWorkers<J: Task> {
    shared: Arc<Shared<J>>,
    threads: FixedVec<JoinHandle<()>>,
}

impl<J: Task> SqlWorkers<J> {
    pub(super) const fn queue_bytes(capacity: usize) -> usize {
        capacity.saturating_mul(
            size_of::<Option<J>>().saturating_add(size_of::<Option<J::Completion>>()),
        )
    }

    pub(super) const fn budget_bytes(max: usize, capacity: usize) -> usize {
        max.saturating_mul(size_of::<Worker>() + size_of::<JoinHandle<()>>())
            .saturating_add(Self::queue_bytes(capacity))
    }

    pub(super) fn start(
        budget: &mut Budget,
        max: usize,
        active: usize,
        capacity: usize,
        stack_bytes: usize,
        wake_fd: Option<RawFd>,
        mut context: impl FnMut(usize) -> J::Context,
    ) -> Result<Self, super::ServerSetupError> {
        assert!((1..=max).contains(&active));
        let install = crate::sql::thread_carry::ThreadInstall::capture();
        let mut workers = FixedVec::new(budget, "sql_workers", max)?;
        let threads = FixedVec::new(budget, "sql_worker_threads", max)?;
        for _ in 0..max {
            workers
                .push(Worker {
                    state: AtomicU8::new(SEEKING),
                    busy_nanoseconds: AtomicU64::new(0),
                    steps: AtomicU64::new(0),
                    shared_steps: AtomicU64::new(0),
                })
                .expect("sized to max_sql_workers");
        }
        let shared = Arc::new(Shared {
            workers,
            queues: Mutex::new(Queues {
                ready: Queue::new(budget, "sql_dispatches", capacity)?,
                completed: Queue::new(budget, "sql_completions", capacity)?,
                active,
                reactor_waiting: false,
                shutdown: false,
            }),
            gate: Arc::new(RwLock::new(())),
            wake_fd,
            started: AtomicUsize::new(0),
        });
        let mut pool = Self { shared, threads };
        for index in 0..max {
            let shared = Arc::clone(&pool.shared);
            let install = install.clone();
            let context = context(index);
            let starter = std::thread::current();
            let handle = std::thread::Builder::new()
                .name(format!("pos3ql-sql-{index}"))
                .stack_size(stack_bytes)
                .spawn(move || {
                    install.install();
                    work(shared, index, context, starter);
                })
                .map_err(|error| super::ServerSetupError::Io("start SQL worker", error))?;
            pool.threads.push(handle).expect("sized to max_sql_workers");
        }
        while pool.shared.started.load(Ordering::Acquire) != max {
            std::thread::park();
        }
        Ok(pool)
    }

    pub(super) fn max(&self) -> usize {
        self.shared.workers.len()
    }

    pub(super) fn active(&self) -> usize {
        self.shared
            .queues
            .lock()
            .expect("worker queues poisoned")
            .active
    }

    /// Retiring workers finish their current dispatch and take no new work.
    pub(super) fn set_active(&self, active: usize) {
        assert!((1..=self.max()).contains(&active));
        self.shared
            .queues
            .lock()
            .expect("worker queues poisoned")
            .active = active;
        self.wake(active);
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

    pub(super) fn gate(&self) -> Arc<RwLock<()>> {
        Arc::clone(&self.shared.gate)
    }

    pub(super) fn dispatch(&self, task: J) {
        let active = {
            let mut queues = self.shared.queues.lock().expect("worker queues poisoned");
            queues.ready.push(task);
            queues.active
        };
        self.wake(active);
    }

    pub(super) fn completed(&self) -> Option<J::Completion> {
        self.shared
            .queues
            .lock()
            .expect("worker queues poisoned")
            .completed
            .pop()
    }

    /// Once the reactor has exclusive work ready, keep workers from claiming
    /// another step until the reactor takes its turn. Claimed work still runs.
    pub(super) fn yield_to_reactor(&self) {
        self.shared
            .queues
            .lock()
            .expect("worker queues poisoned")
            .reactor_waiting = true;
    }

    pub(super) fn resume_dispatches(&self) {
        let active = {
            let mut queues = self.shared.queues.lock().expect("worker queues poisoned");
            if !core::mem::take(&mut queues.reactor_waiting) {
                return;
            }
            queues.active
        };
        self.wake(active);
    }

    fn wake(&self, active: usize) {
        for handle in &self.threads[..active] {
            handle.thread().unpark();
        }
    }
}

impl<J: Task> Drop for SqlWorkers<J> {
    fn drop(&mut self) {
        self.shared
            .queues
            .lock()
            .expect("worker queues poisoned")
            .shutdown = true;
        self.wake(self.threads.len());
        while let Some(handle) = self.threads.pop() {
            let _ = handle.join();
        }
    }
}

/// Aborts the process when a step panics: the reactor waiting for the completion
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

fn work<J: Task>(
    shared: Arc<Shared<J>>,
    index: usize,
    mut context: J::Context,
    starter: std::thread::Thread,
) {
    // The reactor and embedded execution use scratch index zero.
    crate::mem::per_worker::enter_worker(index + 1);
    shared.started.fetch_add(1, Ordering::AcqRel);
    starter.unpark();
    drop(starter);
    let worker = &shared.workers[index];
    loop {
        let claimed = {
            let mut queues = shared.queues.lock().expect("worker queues poisoned");
            if queues.shutdown {
                return;
            }
            if index < queues.active && !queues.reactor_waiting {
                let single = queues.active == 1;
                queues.ready.pop().map(|task| (task, single))
            } else {
                None
            }
        };
        let Some((task, single)) = claimed else {
            worker.state.store(PARKED, Ordering::Release);
            std::thread::park();
            worker.state.store(SEEKING, Ordering::Release);
            continue;
        };
        worker.state.store(RUNNING, Ordering::Release);
        let started = Instant::now();
        let outcome = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
            let exclusive = single || task.exclusive();
            let run = || crate::sql::step_gate::run_step(!exclusive, || task.run(&mut context));
            if exclusive {
                let _gate = shared.gate.write().expect("execution gate poisoned");
                run()
            } else {
                let _gate = shared.gate.read().expect("execution gate poisoned");
                let completion = run();
                worker.shared_steps.fetch_add(1, Ordering::Relaxed);
                completion
            }
        }));
        let completion = outcome.unwrap_or_else(|payload| abort_after_step_panic(&*payload));
        let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        worker
            .busy_nanoseconds
            .fetch_add(elapsed, Ordering::Relaxed);
        worker.steps.fetch_add(1, Ordering::Relaxed);
        worker.state.store(SEEKING, Ordering::Release);
        shared
            .queues
            .lock()
            .expect("worker queues poisoned")
            .completed
            .push(completion);
        if let Some(fd) = shared.wake_fd {
            super::wake_reactor(fd);
        }
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use super::{Queue, SqlWorkers, Task};
    use crate::mem::budget::Budget;
    use std::sync::Arc;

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

    struct CountTask(Arc<Counting>, usize);

    impl Task for CountTask {
        type Context = ();
        type Completion = usize;

        fn exclusive(&self) -> bool {
            self.1 >= self.0.shared
        }

        fn run(self, _: &mut ()) -> usize {
            let Self(step, index) = self;
            let exclusive = index >= step.shared;
            if exclusive == crate::sql::step_gate::in_shared_step() {
                step.shared_flag_wrong.fetch_add(1, Ordering::Relaxed);
            }
            if step.inside.fetch_add(1, Ordering::AcqRel) != 0 {
                step.overlapped.fetch_add(1, Ordering::Relaxed);
            }
            step.runs[index].fetch_add(1, Ordering::Relaxed);
            step.threads[index].store(thread_mark(), Ordering::Relaxed);
            for _ in 0..50 {
                std::thread::yield_now();
            }
            if exclusive && step.inside.load(Ordering::Acquire) != 1 {
                step.exclusive_overlapped.fetch_add(1, Ordering::Relaxed);
            }
            step.inside.fetch_sub(1, Ordering::AcqRel);
            index
        }
    }

    fn start(max: usize, active: usize) -> (SqlWorkers<CountTask>, Budget) {
        let mut budget = Budget::new(SqlWorkers::<CountTask>::budget_bytes(max, 64));
        let workers =
            SqlWorkers::start(&mut budget, max, active, 64, 1 << 20, None, |_| ()).unwrap();
        assert_eq!(budget.remaining(), 0, "worker memory is charged exactly");
        (workers, budget)
    }

    fn run_steps(workers: &SqlWorkers<CountTask>, step: &Arc<Counting>, count: usize) {
        for index in 0..count {
            workers.dispatch(CountTask(Arc::clone(step), index));
        }
        let mut seen = [false; 64];
        for _ in 0..count {
            let completed = loop {
                if let Some(index) = workers.completed() {
                    break index;
                }
                std::thread::yield_now();
            };
            assert!(!core::mem::replace(&mut seen[completed], true));
        }
        assert!(seen[..count].iter().all(|seen| *seen));
    }

    #[test]
    fn bounded_queues_reuse_slots_in_fifo_order() {
        let mut budget = Budget::new(3 * size_of::<Option<u32>>());
        let mut queue = Queue::new(&mut budget, "test queue", 3).unwrap();
        assert_eq!(budget.remaining(), 0);
        crate::mem::guard::forbid_alloc(|| {
            for value in 1..=3 {
                queue.push(value);
            }
            assert_eq!(queue.pop(), Some(1));
            queue.push(4);
            for value in 2..=4 {
                assert_eq!(queue.pop(), Some(value));
            }
            assert_eq!(queue.pop(), None);
        });
    }

    #[test]
    fn dispatches_run_once_one_at_a_time_without_allocating() {
        let (workers, _budget) = start(4, 4);
        let step = Arc::new(Counting::new());
        for _ in 0..50 {
            crate::mem::guard::forbid_alloc(|| run_steps(&workers, &step, 64));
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
        let step = Arc::new(Counting::new());
        let before: [u64; 3] = core::array::from_fn(|index| workers.sample(index).steps);
        for _ in 0..20 {
            run_steps(&workers, &step, 8);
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
            run_steps(&workers, &step, 8);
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
        let step = Arc::new(Counting::with_shared(48));
        for _ in 0..40 {
            crate::mem::guard::forbid_alloc(|| run_steps(&workers, &step, 64));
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
        let step = Arc::new(Counting::with_shared(8));
        run_steps(&workers, &step, 8);
        assert_eq!(workers.sample(0).shared_steps, 0);
        assert_eq!(step.overlapped.load(Ordering::Relaxed), 0);
        // Every item ran exclusively, though it asked to share.
        assert_eq!(step.shared_flag_wrong.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn dropping_the_pool_stops_and_joins_every_worker() {
        let (workers, _budget) = start(2, 1);
        let step = Arc::new(Counting::new());
        run_steps(&workers, &step, 3);
        drop(workers);
        let runs: u32 = step.runs[..3]
            .iter()
            .map(|runs| runs.load(Ordering::Relaxed))
            .sum();
        assert_eq!(runs, 3);
    }
}
