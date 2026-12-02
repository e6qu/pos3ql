//! Scratch kept once per SQL worker.
//!
//! A worker runs one statement step at a time, so scratch sized for one
//! step's nesting is enough per worker, and concurrent steps never contend
//! for it. Each worker thread names its index once at startup. Every other
//! thread (the reactor, startup, tests) uses index 0: the reactor runs
//! engine code only while no batch runs, so it never overlaps worker 0.

use core::cell::Cell;

use crate::mem::budget::{Budget, BudgetError};
use crate::mem::fixed_vec::FixedVec;

thread_local! {
    static WORKER: Cell<usize> = const { Cell::new(0) };
}

/// Names the calling thread as SQL worker `index`. Called once, by the
/// worker thread itself, before it runs any step.
pub(crate) fn enter_worker(index: usize) {
    WORKER.with(|worker| worker.set(index));
}

/// The SQL worker the calling thread is, or 0 outside a worker.
pub(crate) fn current_worker() -> usize {
    WORKER.with(Cell::get)
}

/// One `T` per SQL worker, chosen by the calling thread.
pub(crate) struct PerWorker<T>(FixedVec<T>);

impl<T> PerWorker<T> {
    /// Builds `workers` values. `make` draws each value's own memory.
    pub(crate) fn new<E: From<BudgetError>>(
        budget: &mut Budget,
        what: &'static str,
        workers: usize,
        mut make: impl FnMut(&mut Budget) -> Result<T, E>,
    ) -> Result<Self, E> {
        assert!(workers > 0, "{what} needs at least one worker");
        let mut values = FixedVec::new(budget, what, workers)?;
        for _ in 0..workers {
            let value = make(budget)?;
            if values.push(value).is_err() {
                unreachable!("sized to the worker count");
            }
        }
        Ok(Self(values))
    }

    /// The calling worker's value.
    pub(crate) fn local(&self) -> &T {
        &self.0[current_worker()]
    }
}
