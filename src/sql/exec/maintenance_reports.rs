//! The `INFO` reports of `VACUUM VERBOSE`, `ANALYZE VERBOSE`, `VACUUM FULL
//! VERBOSE` and `CLUSTER VERBOSE`, in PostgreSQL's message layout. The figures
//! are pos3ql's own: pages are those PostgreSQL would pack the rows into, no
//! buffers or WAL records are kept per relation, and a vacuum leaves no dead
//! row versions behind it.

use super::resource_usage::ResourceUsage;
use crate::mem::arena::Arena;
use crate::pg::respond::Responder;
use crate::pg::wire::WireFull;
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql_err;
use crate::storage::Storage;
use crate::util::StackStr;
use core::fmt::Write as _;

/// The longest report: a vacuum's lines and one line per index.
const REPORT_BYTES: usize = 16 * 1024;

/// The lines PostgreSQL ends a vacuum's or analysis's report with.
const IO_LINES: &str = "avg read rate: 0.000 MB/s, avg write rate: 0.000 MB/s\n\
     buffer usage: 0 hits, 0 reads, 0 dirtied\n\
     WAL usage: 0 records, 0 full page images, 0 bytes, 0 buffers full\n";

/// What a vacuum did to one table, for its report.
#[derive(Clone, Copy)]
pub(crate) struct VacuumOutcome {
    /// Dead row versions the vacuum removed.
    pub(crate) removed: u64,
    /// How dead rows' index entries were treated.
    pub(crate) indexes: IndexVacuum,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexVacuum {
    /// No dead row left an index entry to remove.
    NotNeeded,
    /// The table's indexes were vacuumed.
    Vacuumed,
    /// `INDEX_CLEANUP` (or too few dead rows) left the entries in place.
    Bypassed,
}

/// The percentage `part` is of `total`, as PostgreSQL prints it: 100 when
/// the table is empty.
fn percent(part: u64, total: u64) -> f64 {
    if total == 0 {
        100.0
    } else {
        100.0 * part as f64 / total as f64
    }
}

fn report_full(what: &str) -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "{} report exceeds {} bytes",
        what,
        REPORT_BYTES
    )
}

fn qualified(storage: &Storage, slot: usize, txid: u32, database: bool) -> StackStr<256> {
    let definition = storage.table_def(slot, txid);
    if database {
        crate::stack_format!(
            256,
            "{}.{}.{}",
            storage.current_database_name(txid).as_str(),
            definition.schema.as_str(),
            definition.name.as_str()
        )
    } else {
        crate::stack_format!(
            256,
            "{}.{}",
            definition.schema.as_str(),
            definition.name.as_str()
        )
    }
}

fn info(responder: &mut Responder, message: &str) -> Result<(), WireFull> {
    responder.info(sqlstate::SUCCESSFUL_COMPLETION, message)
}

/// `vacuuming "db.s.t"` before a vacuum of the table in `slot`.
pub(crate) fn vacuum_started(
    storage: &Storage,
    responder: &mut Responder,
    slot: usize,
    txid: u32,
    aggressive: bool,
) -> Result<(), WireFull> {
    info(
        responder,
        crate::stack_format!(
            320,
            "{}vacuuming \"{}\"",
            if aggressive { "aggressively " } else { "" },
            qualified(storage, slot, txid, true).as_str()
        )
        .as_str(),
    )
}

/// The `finished vacuuming` report of the table in `slot`.
pub(crate) fn vacuum_finished(
    storage: &Storage,
    responder: &mut Responder,
    slot: usize,
    txid: u32,
    outcome: VacuumOutcome,
    usage: &ResourceUsage,
    arena: &Arena,
) -> Result<Result<(), SqlError>, WireFull> {
    let (rows, pages) = match storage.relation_rows_and_pages(slot, txid, arena) {
        Ok(counts) => counts,
        Err(error) => return Ok(Err(error)),
    };
    let name = qualified(storage, slot, txid, true);
    match vacuum_report(
        name.as_str(),
        rows,
        pages,
        txid,
        outcome,
        Some((storage, slot)),
        usage,
    ) {
        Ok(report) => info(responder, report.as_str())?,
        Err(error) => return Ok(Err(error)),
    }
    Ok(Ok(()))
}

/// The reports of the TOAST table of the table in `slot`, when it has one:
/// pos3ql keeps it empty. `bypassed` when the vacuum left index entries.
pub(crate) fn toast_vacuumed(
    storage: &Storage,
    responder: &mut Responder,
    slot: usize,
    txid: u32,
    bypassed: bool,
    usage: &ResourceUsage,
) -> Result<(), WireFull> {
    if !storage.table_def(slot, txid).has_toast {
        return Ok(());
    }
    let name = crate::stack_format!(
        256,
        "{}.pg_toast.pg_toast_{}",
        storage.current_database_name(txid).as_str(),
        crate::sql::catalog::user_table_oid(storage, slot)
    );
    info(
        responder,
        crate::stack_format!(320, "vacuuming \"{}\"", name.as_str()).as_str(),
    )?;
    let empty = VacuumOutcome {
        removed: 0,
        indexes: if bypassed {
            IndexVacuum::Bypassed
        } else {
            IndexVacuum::NotNeeded
        },
    };
    let report = vacuum_report(name.as_str(), 0, 0, txid, empty, None, usage)
        .expect("an empty TOAST table's report fits");
    info(responder, report.as_str())
}

fn vacuum_report(
    name: &str,
    rows: u64,
    pages: u64,
    txid: u32,
    outcome: VacuumOutcome,
    table: Option<(&Storage, usize)>,
    usage: &ResourceUsage,
) -> Result<StackStr<REPORT_BYTES>, SqlError> {
    let mut report = StackStr::<REPORT_BYTES>::new();
    let dead_pages = if outcome.removed == 0 { 0 } else { pages };
    let _ = write!(
        report,
        "finished vacuuming \"{name}\": index scans: {scans}\n\
         pages: 0 removed, {pages} remain, {pages} scanned ({scanned:.2}% of total), 0 eagerly scanned\n\
         tuples: {removed} removed, {rows} remain, 0 are dead but not yet removable\n\
         removable cutoff: {txid}, which was 0 XIDs old when operation ended\n\
         frozen: 0 pages from table ({frozen:.2}% of total) had 0 tuples frozen\n\
         visibility map: {pages} pages set all-visible, 0 pages set all-frozen (0 were all-visible)\n",
        scans = u8::from(outcome.indexes == IndexVacuum::Vacuumed),
        scanned = percent(pages, pages),
        removed = outcome.removed,
        frozen = percent(0, pages),
    );
    let _ = match outcome.indexes {
        IndexVacuum::NotNeeded | IndexVacuum::Vacuumed => writeln!(
            report,
            "index scan {}needed: {dead_pages} pages from table ({:.2}% of total) had {} dead item identifiers removed",
            if outcome.indexes == IndexVacuum::Vacuumed {
                ""
            } else {
                "not "
            },
            percent(dead_pages, pages),
            outcome.removed,
        ),
        IndexVacuum::Bypassed => writeln!(
            report,
            "index scan bypassed: {dead_pages} pages from table ({:.2}% of total) have {} dead item identifiers",
            percent(dead_pages, pages),
            outcome.removed,
        ),
    };
    // Each vacuumed index's line; pos3ql's indexes keep no pages of their own.
    if let Some((storage, slot)) = table.filter(|_| outcome.indexes == IndexVacuum::Vacuumed) {
        crate::sql::catalog::visit_table_index_names(storage, txid, slot, |index| {
            let _ = writeln!(
                report,
                "index \"{index}\": pages: 0 in total, 0 newly deleted, 0 currently deleted, 0 reusable"
            );
        });
    }
    let _ = write!(report, "{IO_LINES}system usage: {}", usage.show().as_str());
    if report.is_truncated() {
        return Err(report_full("VACUUM VERBOSE"));
    }
    Ok(report)
}

/// The `found ... row versions` report of a table `CLUSTER` or `VACUUM FULL`
/// rewrote, with its resource usage as DETAIL.
pub(crate) fn rewrite_finished(
    storage: &Storage,
    responder: &mut Responder,
    slot: usize,
    txid: u32,
    usage: &ResourceUsage,
    arena: &Arena,
) -> Result<Result<(), SqlError>, WireFull> {
    // pos3ql keeps no dead row versions to remove.
    let (rows, pages) = match storage.relation_rows_and_pages(slot, txid, arena) {
        Ok(counts) => counts,
        Err(error) => return Ok(Err(error)),
    };
    crate::sql::eval::stash_diagnostic(
        Some(crate::sql::eval::DiagnosticText::copy(
            crate::stack_format!(
                192,
                "0 dead row versions cannot be removed yet.\n{}.",
                usage.show().as_str()
            )
            .as_str(),
        )),
        None,
    );
    info(
        responder,
        crate::stack_format!(
            384,
            "\"{}\": found 0 removable, {} nonremovable row versions in {} pages",
            qualified(storage, slot, txid, false).as_str(),
            rows,
            pages
        )
        .as_str(),
    )?;
    Ok(Ok(()))
}

/// `vacuuming "s.t"` before `VACUUM FULL` rewrites the table in `slot`.
pub(crate) fn rewrite_started(
    storage: &Storage,
    responder: &mut Responder,
    slot: usize,
    txid: u32,
) -> Result<(), WireFull> {
    info(
        responder,
        crate::stack_format!(
            320,
            "vacuuming \"{}\"",
            qualified(storage, slot, txid, false).as_str()
        )
        .as_str(),
    )
}

/// One table's part of an analysis.
pub(crate) struct AnalyzedTable {
    pub(crate) slot: usize,
    pub(crate) rows: u64,
    pub(crate) pages: u64,
    pub(crate) dead: u64,
}

impl AnalyzedTable {
    pub(crate) fn measure(
        storage: &Storage,
        slot: usize,
        txid: u32,
        arena: &Arena,
    ) -> Result<Self, SqlError> {
        let (rows, pages) = storage.relation_rows_and_pages(slot, txid, arena)?;
        Ok(Self {
            slot,
            rows,
            pages,
            dead: storage
                .relation_cumulative_statistics(storage.select_relation(slot))
                .n_dead_tup,
        })
    }
}

/// `analyzing "s.t"`, or with `inheritance tree` when the analysis covers
/// the table's descendants.
pub(crate) fn analysis_started(
    storage: &Storage,
    responder: &mut Responder,
    slot: usize,
    txid: u32,
    tree: bool,
) -> Result<(), WireFull> {
    info(
        responder,
        crate::stack_format!(
            320,
            "analyzing \"{}\"{}",
            qualified(storage, slot, txid, false).as_str(),
            if tree { " inheritance tree" } else { "" }
        )
        .as_str(),
    )
}

/// The `scanned ... pages` line of one table an analysis sampled; PostgreSQL
/// samples no member of an inheritance tree that has no pages.
pub(crate) fn analysis_sampled(
    storage: &Storage,
    responder: &mut Responder,
    table: &AnalyzedTable,
    txid: u32,
    statistics_target: usize,
) -> Result<(), WireFull> {
    let sample = table
        .rows
        .min(300u64.saturating_mul(statistics_target as u64));
    info(
        responder,
        crate::stack_format!(
            384,
            "\"{}\": scanned {} of {} pages, containing {} live rows and {} dead rows; {} rows in sample, {} estimated total rows",
            storage.table_def(table.slot, txid).name.as_str(),
            table.pages,
            table.pages,
            table.rows,
            table.dead,
            sample,
            table.rows
        )
        .as_str(),
    )
}

/// `finished analyzing table "db.s.t"` with the analysis's usage.
pub(crate) fn analysis_finished(
    storage: &Storage,
    responder: &mut Responder,
    slot: usize,
    txid: u32,
    usage: &ResourceUsage,
) -> Result<(), WireFull> {
    let mut report = StackStr::<1024>::new();
    let _ = write!(
        report,
        "finished analyzing table \"{}\"\n{IO_LINES}system usage: {}",
        qualified(storage, slot, txid, true).as_str(),
        usage.show().as_str()
    );
    info(responder, report.as_str())
}
