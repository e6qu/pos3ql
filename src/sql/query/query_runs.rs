//! The runs of the subqueries the executor is inside.
//!
//! PostgreSQL runs a `WITH` query it does not inline into a tuplestore that
//! every reader in one run of the query level holding the `WITH` clause
//! shares; rescanning that level for its next run resets it. A correlated
//! query's readers name that level by its identity
//! ([`Select::instrument_identity`]) and read its current run here, so they
//! share one run of the query, which a new run of the holding level starts
//! over.

use core::cell::Cell;

use crate::sql::ast::Select;
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql_err;

/// The deepest nesting of subquery runs this tracks; deeper runs make a
/// correlated `WITH` query's reader inside them fail rather than share a
/// wrong run.
const CAPACITY: usize = 256;

#[derive(Clone, Copy)]
struct Entry {
    query: u64,
    run: u64,
}

thread_local! {
    static ENTRIES: [Cell<Entry>; CAPACITY] =
        const { [const { Cell::new(Entry { query: 0, run: 0 }) }; CAPACITY] };
    /// The runs entered, innermost last; past `CAPACITY` they are counted
    /// but not kept.
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Run numbers are unique across threads: a statement attempt run again on
/// another worker must not meet an earlier attempt's run.
static RUNS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// A run of a query level, until dropped.
pub(crate) struct QueryRun {
    entered: bool,
}

impl Drop for QueryRun {
    fn drop(&mut self) {
        if self.entered {
            DEPTH.with(|depth| depth.set(depth.get() - 1));
        }
    }
}

/// Starts a run of `query`. A runner nested in a run of the same query
/// level (one executor path handing it to another) continues that run.
pub(crate) fn enter(query: &Select<'_>) -> QueryRun {
    let query = query.instrument_identity();
    let depth = DEPTH.with(Cell::get);
    if depth > 0
        && depth <= CAPACITY
        && ENTRIES.with(|entries| entries[depth - 1].get().query) == query
    {
        return QueryRun { entered: false };
    }
    let run = RUNS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    if depth < CAPACITY {
        ENTRIES.with(|entries| entries[depth].set(Entry { query, run }));
    }
    DEPTH.with(|current| current.set(depth + 1));
    QueryRun { entered: true }
}

/// The current run of the query level `query`, the innermost when it runs
/// inside itself.
pub(crate) fn current(query: u64, name: &str) -> Result<u64, SqlError> {
    let depth = DEPTH.with(Cell::get);
    let kept = depth.min(CAPACITY);
    let found = ENTRIES.with(|entries| {
        entries[..kept]
            .iter()
            .rev()
            .map(Cell::get)
            .find(|entry| entry.query == query)
    });
    match found {
        // Runs past the kept ones could hold a later run of the query.
        _ if depth > CAPACITY => Err(sql_err!(
            sqlstate::STATEMENT_TOO_COMPLEX,
            "WITH query \"{}\" is read below too many nested subqueries",
            name
        )),
        Some(entry) => Ok(entry.run),
        None => Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "WITH query \"{}\" was read outside a run of the query holding it",
            name
        )),
    }
}
