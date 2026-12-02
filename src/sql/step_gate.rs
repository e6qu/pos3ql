//! Whether the running statement step shares the engine with other steps.
//!
//! The SQL workers admit steps through one gate. A shared step runs beside
//! other shared steps and may only read: before its first effect, before
//! any output leaves for its client, and before any commit, it stops with
//! an internal wait and the reactor reruns it as an exclusive step, which
//! runs alone. Code outside a worker step (the reactor, startup, tests)
//! runs alone too, so it counts as exclusive.
//!
//! The rerun is the ordinary retry of a statement that waits before its
//! effects, so a shared step must stop at the first point that would make
//! that retry unsound. [`require_exclusive`] is that stop. Effects, commits
//! and journal writes also assert [`in_shared_step`] is false, so a missed
//! stop fails loudly instead of racing.

use core::cell::Cell;

use crate::sql::eval::SqlError;

thread_local! {
    static SHARED: Cell<bool> = const { Cell::new(false) };
}

/// Marks the calling thread's step shared until the guard drops.
pub(crate) struct SharedStep(());

impl SharedStep {
    pub(crate) fn enter() -> Self {
        SHARED.with(|shared| {
            assert!(!shared.get(), "shared steps do not nest");
            shared.set(true);
        });
        Self(())
    }
}

impl Drop for SharedStep {
    fn drop(&mut self) {
        SHARED.with(|shared| shared.set(false));
    }
}

/// Whether the calling thread runs a shared step.
pub(crate) fn in_shared_step() -> bool {
    SHARED.with(Cell::get)
}

/// Stops a shared step that is about to do what only an exclusive step may.
/// The error is an internal wait; the statement reruns exclusively.
pub(crate) fn require_exclusive() -> Result<(), SqlError> {
    if in_shared_step() {
        Err(SqlError::exclusive_step_wait())
    } else {
        Ok(())
    }
}

/// Asserts the calling thread may change shared engine state.
#[track_caller]
pub(crate) fn assert_exclusive(what: &str) {
    assert!(
        !in_shared_step(),
        "{what} reached a shared step; it must stop for an exclusive step first"
    );
}
