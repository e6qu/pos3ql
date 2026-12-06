//! Index keys make no routine-engine calls.
//!
//! pos3ql computes an index's keys from its rows outside statements too (in
//! checkpoints, reads of spilled rows and recovery), where the routine engine
//! does not run. `CREATE INDEX` therefore refuses a key or predicate that
//! reaches a PL/pgSQL or data-modifying SQL function, and so does a routine
//! change that would make an index reach one. A key evaluated in a statement
//! is marked, and a call there that would still need the engine is refused
//! instead of run, so no statement stores a key the server could not compute
//! again.

use super::*;

std::thread_local! {
    static EVALUATING_KEY: Cell<bool> = const { Cell::new(false) };
}

/// Runs `evaluate`, the evaluation of an index key or predicate.
pub(crate) fn evaluating_key<R>(evaluate: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            EVALUATING_KEY.with(|evaluating| evaluating.set(self.0));
        }
    }
    let _restore = Restore(EVALUATING_KEY.with(|evaluating| evaluating.replace(true)));
    evaluate()
}

/// Whether an index key or predicate is being evaluated.
pub(crate) fn evaluating_key_now() -> bool {
    EVALUATING_KEY.with(Cell::get)
}

/// Refuses a call of `routine`, which needs the routine engine, made while
/// an index key is evaluated.
pub(crate) fn refuse_key_call(routine: &crate::storage::RoutineDef) -> Result<(), SqlError> {
    if !evaluating_key_now() {
        return Ok(());
    }
    Err(crate::sql::eval::with_detail(
        sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "index keys cannot call function {}",
            routine.name.as_str()
        ),
        format_args!(
            "pos3ql computes index keys outside statements, where PL/pgSQL and data-modifying SQL functions cannot run."
        ),
    ))
}
