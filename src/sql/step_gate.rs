//! Whether the running statement step shares the engine with other steps.
//!
//! The SQL workers admit steps through one gate. A shared step runs beside
//! other shared steps and may only read: before its first effect, and
//! before any output leaves for its client, it stops with an internal wait
//! and the reactor reruns it as an exclusive step, which runs alone. Code outside a worker step (the reactor, startup, tests)
//! runs alone too, so it counts as exclusive.
//!
//! The rerun is the ordinary retry of a statement that waits before its
//! effects, so a shared step must stop at the first point that would make
//! that retry unsound. [`require_exclusive`] is that stop. Effects and
//! atomic read scopes also assert [`in_shared_step`] is false, so a missed
//! stop fails loudly instead of racing.
//!
//! Commits are the exception: a transaction whose every step was shared
//! changed nothing, so it commits or rolls back in a shared step under the
//! engine's commit lock ([`CommitLock`]), which serializes commits and
//! rollbacks with each other but not with reads. Journal records and
//! commits assert they run exclusively or under that lock.

use core::cell::Cell;

use crate::sql::eval::SqlError;

thread_local! {
    static SHARED: Cell<bool> = const { Cell::new(false) };
    /// How many [`CommitLock`] guards the calling thread holds.
    static COMMIT_DEPTH: Cell<usize> = const { Cell::new(0) };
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

/// Holds the engine's commit lock on the calling thread until dropped.
/// Nested guards on one thread share the outermost acquisition, since a
/// commit's error path rolls back under the same lock.
pub(crate) struct CommitLock<'lock> {
    _guard: Option<crate::mem::mutex::MutexGuard<'lock, ()>>,
}

impl<'lock> CommitLock<'lock> {
    pub(crate) fn enter(lock: &'lock crate::mem::mutex::Mutex<()>) -> Self {
        let depth = COMMIT_DEPTH.with(Cell::get);
        let guard = (depth == 0).then(|| lock.lock().expect("commit lock poisoned"));
        COMMIT_DEPTH.with(|held| held.set(depth + 1));
        Self { _guard: guard }
    }
}

impl Drop for CommitLock<'_> {
    fn drop(&mut self) {
        COMMIT_DEPTH.with(|held| held.set(held.get() - 1));
    }
}

/// Whether the calling thread holds the commit lock.
pub(crate) fn holds_commit_lock() -> bool {
    COMMIT_DEPTH.with(Cell::get) > 0
}

/// Asserts the calling thread may write the journal or publish a commit:
/// it runs exclusively, or holds the commit lock.
#[track_caller]
pub(crate) fn assert_commit_owner(what: &str) {
    assert!(
        !in_shared_step() || holds_commit_lock(),
        "{what} reached a shared step outside the commit lock"
    );
}
