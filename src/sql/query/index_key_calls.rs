//! Index keys make no routine-engine calls, and the keys PostgreSQL does not
//! form have no effects.
//!
//! pos3ql computes an index's keys from its rows outside statements too (in
//! checkpoints, reads of spilled rows and recovery), where the routine engine
//! does not run. `CREATE INDEX` therefore refuses a key or predicate that
//! reaches a PL/pgSQL or data-modifying SQL function, and so does a routine
//! change that would make an index reach one. A key evaluated in a statement
//! is marked, and a call there that would still need the engine is refused
//! instead of run, so no statement stores a key the server could not compute
//! again.
//!
//! PostgreSQL forms each index's key once per row it stores (`FormIndexDatum`),
//! and an SQL function the key calls can show it (a `nextval` it calls). pos3ql
//! computes the same key again: a build's later passes, a binding's upkeep,
//! a commit, recovery. Only the evaluation where PostgreSQL forms the key is
//! [`KeyEvaluation::Formed`]; in every other the key's sequence functions read
//! their sequences and change nothing.

use super::*;

/// Whether PostgreSQL forms the index key, or predicate, an evaluation
/// computes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum KeyEvaluation {
    /// PostgreSQL forms it here: storing the row, or building the index.
    Formed,
    /// pos3ql computes again a key PostgreSQL formed elsewhere, or never.
    Recomputed,
}

std::thread_local! {
    static EVALUATING_KEY: Cell<Option<KeyEvaluation>> = const { Cell::new(None) };
}

/// Runs `evaluate`, the evaluation of an index key or predicate.
pub(crate) fn evaluating_key<R>(evaluation: KeyEvaluation, evaluate: impl FnOnce() -> R) -> R {
    struct Restore(Option<KeyEvaluation>);
    impl Drop for Restore {
        fn drop(&mut self) {
            EVALUATING_KEY.with(|evaluating| evaluating.set(self.0));
        }
    }
    let _restore = Restore(EVALUATING_KEY.with(|evaluating| evaluating.replace(Some(evaluation))));
    evaluate()
}

/// Whether an index key or predicate is being evaluated.
pub(crate) fn evaluating_key_now() -> bool {
    EVALUATING_KEY.with(Cell::get).is_some()
}

/// Whether a key PostgreSQL does not form here is being evaluated: its
/// sequence functions change nothing.
pub(crate) fn recomputing_key_now() -> bool {
    EVALUATING_KEY.with(Cell::get) == Some(KeyEvaluation::Recomputed)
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
            "pos3ql computes index keys outside statements, where PL/pgSQL functions, data-modifying SQL functions and lastval() cannot run."
        ),
    ))
}
