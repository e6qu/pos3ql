//! Whether the running statement step shares the engine with other steps.
//!
//! The SQL workers admit steps through one gate. A shared step runs beside
//! other shared steps; an exclusive step runs alone. Code outside a worker
//! step (the reactor, startup, tests) runs alone too, so it counts as
//! exclusive.
//!
//! A shared read may only read: before its first effect, and before any
//! output leaves for its client, it stops with an internal wait and reruns
//! as an exclusive step. A writing statement ([`WriterStatement`]) may
//! write rows, take row locks and key claims and reserve sequence values,
//! all owned by its own transaction; at what only an exclusive step may do
//! it parks as after a lock wait and resumes there exclusively.
//! [`require_exclusive`] is that stop, and effects assert their owner
//! ([`assert_effect_owner`]), so a missed stop fails loudly instead of
//! racing.
//!
//! A transaction whose every step was shared changed at most rows it owns.
//! It commits or rolls back in a shared step under the engine's commit lock
//! ([`CommitLock`]), which serializes commits and rollbacks with each other
//! but not with other steps: its rows are locked against other writers, and
//! each is published under its table's key claim. Journal commits assert
//! they run exclusively or under that lock.

use core::cell::Cell;

use crate::sql::eval::SqlError;

thread_local! {
    static SHARED: Cell<bool> = const { Cell::new(false) };
    /// How many [`CommitLock`] guards the calling thread holds.
    static COMMIT_DEPTH: Cell<usize> = const { Cell::new(0) };
    /// The calling thread runs a [`WriterStatement`].
    static WRITER: Cell<SharedEffects> = const { Cell::new(SharedEffects::None) };
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SharedEffects {
    None,
    Rows,
    BackendRequest,
}

/// Marks the calling thread's step shared until the guard drops; only
/// [`run_step`] enters one.
struct SharedStep(());

impl SharedStep {
    fn enter() -> Self {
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

/// Runs one step in the gate mode its worker admitted it in: a shared step
/// marks the thread until it ends, and none of its key claims outlives it.
pub(crate) fn run_step<R>(shared: bool, step: impl FnOnce() -> R) -> R {
    if !shared {
        return step();
    }
    let _shared = SharedStep::enter();
    let result = step();
    crate::storage::key_claims::release_all();
    result
}

/// Whether the calling thread runs a shared step.
pub(crate) fn in_shared_step() -> bool {
    SHARED.with(Cell::get)
}

/// Stops a shared step that is about to do what only an exclusive step may.
/// A read reruns exclusively (an internal I/O wait); a writing statement,
/// whose row changes and sequence values belong to its own transaction,
/// parks there and resumes exclusively (an internal lock wait), as it
/// would after waiting for a row lock.
pub(crate) fn require_exclusive() -> Result<(), SqlError> {
    if !in_shared_step() {
        Ok(())
    } else if in_writer_statement() {
        Err(SqlError::exclusive_step_lock_wait())
    } else {
        Err(SqlError::exclusive_step_wait())
    }
}

/// Stops a shared read before what only a writing statement or an
/// exclusive step may do: take row locks or write rows.
pub(crate) fn require_writer() -> Result<(), SqlError> {
    if in_shared_step() && !in_writer_statement() {
        Err(SqlError::exclusive_step_wait())
    } else {
        Ok(())
    }
}

/// Checks that admission reserved the right to record a statement effect.
#[track_caller]
pub(crate) fn assert_effect_owner(what: &str) {
    assert!(
        !in_shared_step() || WRITER.with(Cell::get) != SharedEffects::None,
        "{what} reached a shared read; it must stop for an exclusive step first"
    );
}

/// Marks a shared statement permitted to write its rows or issue a single
/// backend request. Nested statements restore the enclosing permission.
pub(crate) struct WriterStatement {
    outer: SharedEffects,
}

impl WriterStatement {
    pub(crate) fn enter() -> Self {
        Self::with_effects(SharedEffects::Rows)
    }

    pub(crate) fn enter_backend_request() -> Self {
        Self::with_effects(SharedEffects::BackendRequest)
    }

    fn with_effects(effects: SharedEffects) -> Self {
        let outer = WRITER.with(|writer| writer.replace(effects));
        Self { outer }
    }
}

impl Drop for WriterStatement {
    fn drop(&mut self) {
        WRITER.with(|writer| writer.set(self.outer));
        if self.outer == SharedEffects::None {
            crate::storage::key_claims::release_all();
        }
    }
}

/// Whether the calling thread runs a writing statement in a shared step.
pub(crate) fn in_writer_statement() -> bool {
    WRITER.with(Cell::get) == SharedEffects::Rows
}

pub(crate) fn in_backend_request_statement() -> bool {
    WRITER.with(Cell::get) == SharedEffects::BackendRequest
}

/// Holds the engine's commit lock on the calling thread until dropped.
/// Nested guards on one thread share the outermost acquisition, since a
/// commit's error path rolls back under the same lock.
///
/// A commit takes key claims while it holds this lock, so the thread first
/// gives up its own: a commit or rollback ends the checks they guarded, and
/// no claim holder then waits for this lock.
pub(crate) struct CommitLock<'lock> {
    _guard: Option<crate::mem::mutex::MutexGuard<'lock, ()>>,
}

impl<'lock> CommitLock<'lock> {
    pub(crate) fn enter(lock: &'lock crate::mem::mutex::Mutex<()>) -> Self {
        crate::storage::key_claims::release_all();
        let depth = COMMIT_DEPTH.with(Cell::get);
        let guard = (depth == 0).then(|| lock.lock().expect("commit lock poisoned"));
        COMMIT_DEPTH.with(|held| held.set(depth + 1));
        Self { _guard: guard }
    }

    pub(crate) fn try_enter(lock: &'lock crate::mem::mutex::Mutex<()>) -> Option<Self> {
        crate::storage::key_claims::release_all();
        let depth = COMMIT_DEPTH.with(Cell::get);
        let guard = if depth == 0 {
            match lock.try_lock() {
                Ok(guard) => Some(guard),
                Err(std::sync::TryLockError::WouldBlock) => return None,
                Err(std::sync::TryLockError::Poisoned(_)) => panic!("commit lock poisoned"),
            }
        } else {
            None
        };
        COMMIT_DEPTH.with(|held| held.set(depth + 1));
        Some(Self { _guard: guard })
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

/// Asserts the calling thread may stage journal records or open an atomic
/// read scope: it runs exclusively, holds the commit lock, or runs a
/// writing statement, which stages only its own transaction's records.
#[track_caller]
pub(crate) fn assert_journal_owner(what: &str) {
    assert!(
        !in_shared_step() || holds_commit_lock() || in_writer_statement(),
        "{what} reached a shared read outside the commit lock"
    );
}

/// Asserts the calling thread may commit to the journal: it runs
/// exclusively or holds the commit lock.
#[track_caller]
pub(crate) fn assert_commit_owner(what: &str) {
    assert!(
        !in_shared_step() || holds_commit_lock(),
        "{what} reached a shared step outside the commit lock"
    );
}
