//! Key claims: a writing statement's unique and exclusion checks and the
//! publication of the row they checked, made one atomic step per table.
//!
//! PostgreSQL inserts an index entry and checks for a conflicting entry
//! under the btree page's lock, so of two inserters of one key the second
//! sees the first's entry and waits for its transaction. A writing
//! statement in a shared step does the same with its table's claim: it
//! claims the table before it scans other transactions' pending rows and
//! committed keys, and keeps the claim until its own pending row is
//! published, so the next checker sees that row and waits on its owner.
//!
//! An exclusive step runs alone and claims nothing. A claim never outlives
//! the step that took it: the statement releases it after the row, and the
//! step's end releases any left after an error or a wait. A thread blocks
//! for a claim only while it holds none; a second table it cannot claim at
//! once parks the statement to resume exclusively, so claims cannot
//! deadlock.

use core::cell::RefCell;

use crate::mem::mutex::{Mutex, MutexGuard};
use crate::sql::eval::SqlError;

/// Tables one statement can hold claims on at once.
const MAX_HELD: usize = 4;

type Held = [Option<(usize, MutexGuard<'static, ()>)>; MAX_HELD];

thread_local! {
    static HELD: RefCell<Held> = const { RefCell::new([None, None, None, None]) };
}

/// Claims table `table`'s keys (its [`Mutex`] `claim`) for the calling
/// writer, unless it holds them already.
pub(super) fn claim(claim: &Mutex<()>, table: usize) -> Result<(), SqlError> {
    HELD.with(|held| {
        let mut held = held.borrow_mut();
        if held.iter().flatten().any(|(claimed, _)| *claimed == table) {
            return Ok(());
        }
        let Some(free) = held.iter().position(Option::is_none) else {
            return Err(SqlError::exclusive_step_lock_wait());
        };
        let guard = if held.iter().all(Option::is_none) {
            claim.lock().expect("key claim lock poisoned")
        } else {
            match claim.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err(SqlError::exclusive_step_lock_wait());
                }
                Err(std::sync::TryLockError::Poisoned(_)) => panic!("key claim lock poisoned"),
            }
        };
        // SAFETY: the claim mutex lives in a `Table` of the engine's
        // `Storage`, which outlives every SQL step, and the guard is dropped
        // on this thread before the step ends (`release_all`).
        let guard =
            unsafe { core::mem::transmute::<MutexGuard<'_, ()>, MutexGuard<'static, ()>>(guard) };
        held[free] = Some((table, guard));
        Ok(())
    })
}

/// Releases the calling thread's claim on `table`, if it holds one.
pub(super) fn release(table: usize) {
    HELD.with(|held| {
        for slot in held.borrow_mut().iter_mut() {
            if slot.as_ref().is_some_and(|(claimed, _)| *claimed == table) {
                *slot = None;
            }
        }
    });
}

/// Releases every claim the calling thread holds.
pub(crate) fn release_all() {
    HELD.with(|held| *held.borrow_mut() = [None, None, None, None]);
}
