//! A retained sort: the reader's input rows sorted in `plan_build_bytes`.
//!
//! At the first row, the sort reads its whole input (one table, generator
//! calls, a literal list or a retained join), filters it, and saves each
//! passing row's sort keys and output values in projected encoding. An
//! output item that calls a volatile function is not saved: as PostgreSQL's
//! planner postpones volatile output past the sort, it runs when its row is
//! returned, over the row's saved input columns, so `nextval` numbers rows in
//! sorted order. A storage wait during the fill keeps the rows saved so far
//! and the input position.
//!
//! With object storage attached, rows that outgrow `work_mem` or the leases
//! are written as sorted external runs on the block grid
//! (`crate::sql::external`), as the general executor's sorts are; writing
//! reads no block. Once the input ends, the sort merges its runs eight at a
//! time until eight remain, then returns the merge of those one row per
//! call. Every merge keeps its position in the sort's leases: each input's
//! cursor, decoded data block and current row, and the segments of output
//! it wrote. A cold block pauses the reader; the merge then ends the
//! output segment it was writing and the next call continues from the same
//! rows with a new segment, so no run is written twice and no read starts
//! over. The runs' files belong to the statement, result stream or cursor
//! that owns the reader and are released with it; the sort's leases are
//! released when it drops, on success, error or cancellation alike.

use super::super::bounded_sort::HeapRows;
use super::super::postgres_memory::{SizeSource, TuplesortModel};
use super::super::{ResolvedSortKey, SortKeySource, SortProjection, sort_projection};
use super::*;
use crate::mem::lease_pool::{LeaseError, MutableSlice};
use crate::sql::ast::Collation;
use crate::sql::external::{ExternalRun, ORDINAL_BYTES};
use crate::sql::pg_qsort::{
    self, HeapOffer, MIN_INCREMENTAL_SORT_BATCH, pg_incremental_sort, pg_tuplesort,
};
use crate::store::{MAX_PAYLOAD, SstCursor};

#[derive(Clone, Copy)]
pub(super) struct SortKey<'a> {
    expression: &'a Expr<'a>,
    source: SortKeySource,
    descending: bool,
    nulls_first: bool,
    collation: Collation,
}

/// Where one output item's values are, or that it runs after the sort.
#[derive(Clone, Copy)]
enum ItemPlace {
    Saved { start: usize, width: usize },
    Key { start: usize, key: usize },
    Postponed,
}

pub(super) struct SortState<'a> {
    keys: &'a [SortKey<'a>],
    /// `DISTINCT ON`: the last `unique` keys are its expressions, and only
    /// the first sorted row of each run of equal values is returned.
    unique: usize,
    /// The reader's bound output items, and where each one's values are.
    outputs: &'a [SelectItem<'a>],
    items: &'a [ItemPlace],
    /// Saved values before the input columns: keys, then saved items.
    saved_values: usize,
    /// Postponed items need each row's input columns.
    keeps_inputs: bool,
    entries: MutableSlice<(u32, u32)>,
    bytes: MutableSlice<u8>,
    order: MutableSlice<u32>,
    tuples: Option<&'a super::instrument::SortTuples>,
    presorted: &'a [u8],
    bound: Option<usize>,
    bounded: MutableSlice<TuplesortModel>,
    heap: Option<BoundedRows>,
    batches: Option<Batches>,
    /// The external runs, once rows outgrew the leases with object storage
    /// attached.
    spill: Option<Spill>,
    filled: bool,
    next: usize,
    current: Option<usize>,
}

/// The retained rows of a formed heap. The sort no longer needs its
/// original row buffer once the heap owns these rows.
struct BoundedRows {
    rows: HeapRows,
    charges: MutableSlice<usize>,
    charge: usize,
}

impl BoundedRows {
    fn push(
        &mut self,
        source: SizeSource<'_>,
        tuples: &instrument::SortTuples,
        keys: &[SortKey<'_>],
        entries: &mut [(u32, u32)],
        order: &mut [u32],
        row: &[u8],
    ) -> Result<(), SqlError> {
        let incoming = u32::MAX;
        let compare = |left: &[u8], right: &[u8]| {
            compare_rows(source.storage, source.txid, keys, left, right)
        };
        let offer =
            pg_qsort::bounded_heap_offer(order, order.len(), incoming, &mut |left, right| {
                let row_at = |id| {
                    if id == incoming {
                        row
                    } else {
                        self.rows.row(entries, id)
                    }
                };
                compare(row_at(left), row_at(right))
            })?;
        if let HeapOffer::ReplaceTop(top) = offer {
            self.rows.store(entries, top, row)?;
            let charge = tuples.chunk(source, row, row);
            self.charge = self.charge - self.charges[top as usize] + charge;
            self.charges[top as usize] = charge;
            pg_qsort::bounded_heap_replace_top(order, top, &mut |left, right| {
                compare(self.rows.row(entries, left), self.rows.row(entries, right))
            })?;
        }
        Ok(())
    }
}

fn buffered_row(bytes: &[u8], (start, length): (u32, u32)) -> &[u8] {
    &bytes[start as usize..(start + length) as usize]
}

/// One batch over presorted input, with at most one row read ahead.
struct Batches {
    rows: usize,
    lookahead: MutableSlice<u8>,
}

/// How many sorted sequences one merge reads.
const MERGE_FAN_IN: usize = 8;

/// A spilled sort's external runs and the merge that reads them.
struct Spill {
    /// The ordinal of the next row written, so equal keys keep input order.
    ordinal: u64,
    /// Encoded input bytes written to the runs.
    bytes_written: usize,
    /// Sorted sequences in the order written, each one or more segments
    /// read in turn: a run of saved rows, or a merge's output that pauses
    /// split.
    segments: MutableSlice<Segment>,
    sequences: usize,
    /// The id the next sequence's segments carry.
    next_sequence: u32,
    /// One active merge. Lease its cursors after releasing the input row
    /// buffers so they take no space in plans that never spill a sort.
    merge: Option<MutableSlice<Merge>>,
}

#[derive(Clone, Copy)]
struct Segment {
    run: ExternalRun,
    sequence: u32,
}

/// A merge of the first `count` sequences, its position kept across calls.
/// A merge of the last sequences returns its rows; an earlier one writes
/// them as a new sequence at the end.
struct Merge {
    returns: bool,
    count: usize,
    inputs: [MergeInput; MERGE_FAN_IN],
    /// Per input, its decoded data block, then its current row.
    buffers: [Option<MutableSlice<u8>>; MERGE_FAN_IN],
    /// The id of the sequence an earlier merge writes.
    output: u32,
    /// The input whose row the reader returned last, to be read past next.
    returned: Option<usize>,
    /// The length of the row returned last, at the start of the sort's
    /// `bytes`; `None` before the first.
    row: Option<usize>,
}

#[derive(Clone, Copy)]
struct MergeInput {
    /// The sequence's segments not yet opened, by index.
    next: usize,
    end: usize,
    /// The segment being read.
    cursor: Option<SstCursor>,
    state: InputState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputState {
    /// Its next row is to be read.
    Needs,
    /// Its current row has this length, ordinal included.
    Row(usize),
    Done,
}

const NO_INPUT: MergeInput = MergeInput {
    next: 0,
    end: 0,
    cursor: None,
    state: InputState::Done,
};

fn sort_full(error: LeaseError) -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "retained sort exceeds plan_build_bytes: {}",
        error
    )
    .plan_build_exhausted()
}

fn detached() -> SqlError {
    sql_err!(
        sqlstate::INTERNAL_ERROR,
        "a spilled retained sort has no object storage"
    )
}

/// Orders two encoded rows by key `column`.
fn compare_column(
    storage: &Storage,
    txid: u32,
    key: SortKey<'_>,
    column: usize,
    left: &[u8],
    right: &[u8],
) -> Result<core::cmp::Ordering, SqlError> {
    let left_value = crate::sql::exec::ProjectedValue::column(left, column);
    let right_value = crate::sql::exec::ProjectedValue::column(right, column);
    Ok(match (left_value.is_null(), right_value.is_null()) {
        (true, true) => core::cmp::Ordering::Equal,
        (true, false) if key.nulls_first => core::cmp::Ordering::Less,
        (true, false) => core::cmp::Ordering::Greater,
        (false, true) if key.nulls_first => core::cmp::Ordering::Greater,
        (false, true) => core::cmp::Ordering::Less,
        (false, false) => {
            let compared = super::materialize::compare_materialized_key(
                storage,
                txid,
                key.collation,
                left_value,
                right_value,
            )?;
            if key.descending {
                compared.reverse()
            } else {
                compared
            }
        }
    })
}

/// Orders two encoded rows by every key, as the in-memory sort does.
fn compare_rows(
    storage: &Storage,
    txid: u32,
    keys: &[SortKey<'_>],
    left: &[u8],
    right: &[u8],
) -> Result<core::cmp::Ordering, SqlError> {
    for (column, key) in keys.iter().enumerate() {
        let ordering = compare_column(storage, txid, *key, column, left, right)?;
        if !ordering.is_eq() {
            return Ok(ordering);
        }
    }
    Ok(core::cmp::Ordering::Equal)
}

/// Points `inputs` at the first sequences of `segments`, one each, before
/// their first rows.
fn start_inputs(segments: &[Segment], inputs: &mut [MergeInput]) {
    let mut at = 0;
    for input in inputs {
        let sequence = segments[at].sequence;
        let end = segments[at..]
            .iter()
            .position(|segment| segment.sequence != sequence)
            .map_or(segments.len(), |length| at + length);
        *input = MergeInput {
            next: at,
            end,
            cursor: None,
            state: InputState::Needs,
        };
        at = end;
    }
}

/// Reads a row for each input that needs one and chooses the input whose
/// row comes first, equal keys by input order; `None` once every input
/// ended. A wait leaves the inputs read so far with their rows, and the
/// waiting one where its next call resumes.
fn next_input(
    storage: &Storage,
    txid: u32,
    keys: &[SortKey<'_>],
    segments: &[Segment],
    merge: &mut Merge,
    reader: &mut crate::sql::external::ExternalRunReader,
    store: &mut dyn crate::store::BlockStore,
) -> Result<Option<usize>, SqlError> {
    for (input, buffer) in merge.inputs[..merge.count]
        .iter_mut()
        .zip(&mut merge.buffers)
    {
        let buffer = buffer.as_mut().expect("input buffer").as_mut_slice();
        let (data, row) = buffer.split_at_mut(MAX_PAYLOAD);
        while input.state == InputState::Needs {
            let cursor = match &mut input.cursor {
                Some(cursor) => cursor,
                None if input.next == input.end => {
                    input.state = InputState::Done;
                    break;
                }
                None => {
                    let segment = segments[input.next];
                    input.next += 1;
                    input.cursor.insert(segment.run.cursor())
                }
            };
            match reader.next_prefixed(store, cursor, data)? {
                Some(read) => {
                    row[..read.len()].copy_from_slice(read);
                    input.state = InputState::Row(read.len());
                }
                None => input.cursor = None,
            }
        }
    }
    let mut best: Option<(usize, &[u8])> = None;
    for (index, input) in merge.inputs[..merge.count].iter().enumerate() {
        let InputState::Row(length) = input.state else {
            continue;
        };
        let row = &merge.buffers[index]
            .as_ref()
            .expect("input buffer")
            .as_slice()[MAX_PAYLOAD..MAX_PAYLOAD + length];
        best = match best {
            None => Some((index, row)),
            Some((current, current_row)) => {
                let ordinal = |row: &[u8]| {
                    u64::from_le_bytes(row[..ORDINAL_BYTES].try_into().expect("ordinal"))
                };
                let order = compare_rows(
                    storage,
                    txid,
                    keys,
                    &row[ORDINAL_BYTES..],
                    &current_row[ORDINAL_BYTES..],
                )?
                .then_with(|| ordinal(row).cmp(&ordinal(current_row)));
                Some(if order.is_lt() {
                    (index, row)
                } else {
                    (current, current_row)
                })
            }
        };
    }
    Ok(best.map(|(index, _)| index))
}

fn item_width(item: &SelectItem<'_>, scope: &QueryScope<'_>) -> Result<usize, SqlError> {
    Ok(match item {
        SelectItem::Wildcard(_) => scope.star_columns(),
        SelectItem::TableWildcard(table) => return scope.qualified_star_columns(table),
        _ => 1,
    })
}

/// Whether the statement's output is sorted: by its `ORDER BY`, or by its
/// `DISTINCT ON` expressions to keep each first row.
pub(super) fn sorts(statement: &Select<'_>) -> bool {
    !statement.order_by.is_empty() || !statement.distinct_on.is_empty()
}

/// Whether `expression` can run before a sort, once per input row, the same
/// way it would run after it: needing no routine hand-off, and non-volatile
/// unless it is a sort key, which PostgreSQL's sort evaluates once per input
/// row as it reads them (`ORDER BY random()`). A cast that cannot run here
/// clears `safe_casts`.
fn runs_before_sort(
    expression: &Expr<'_>,
    key: bool,
    columns: &CatalogScopeCols<'_, '_, '_, '_>,
    catalog: &dyn crate::sql::eval::CatalogAccess,
    safe_casts: &mut bool,
    sequences: bool,
) -> Result<bool, SqlError> {
    let storage = columns.storage;
    validate_statement_casts(expression, columns, safe_casts)?;
    Ok(
        retained_expression(expression, catalog, Some((storage, columns.txid)))
            && retained_scalar_calls(expression, columns)?
            && !crate::sql::eval::sort_input_handoff(expression, catalog, sequences)
            && (key
                || !super::predicate_safety::expression_properties(
                    expression,
                    columns,
                    storage,
                    columns.txid,
                    super::predicate_safety::AnalysisStage::RuntimeProjection,
                    columns.arena,
                )?
                .volatile),
    )
}

/// Whether a declared cursor's ORDER BY expression can be evaluated as the
/// cursor saves each input row, before it sorts them.
pub(super) fn key_admitted(
    expression: &Expr<'_>,
    columns: &CatalogScopeCols<'_, '_, '_, '_>,
    catalog: &dyn crate::sql::eval::CatalogAccess,
) -> Result<bool, SqlError> {
    let mut safe_casts = true;
    Ok(runs_before_sort(expression, true, columns, catalog, &mut safe_casts, false)? && safe_casts)
}

/// Whether output item `expression`, which is no sort key, runs after the
/// sort, as `make_sort_input_target` places it: volatile output, and under
/// a `LIMIT` costly output too.
fn postponed_item(
    statement: &Select<'_>,
    expression: &Expr<'_>,
    columns: &CatalogScopeCols<'_, '_, '_, '_>,
) -> Result<bool, SqlError> {
    let volatile = super::predicate_safety::expression_properties(
        expression,
        columns,
        columns.storage,
        columns.txid,
        super::predicate_safety::AnalysisStage::RuntimeProjection,
        columns.arena,
    )?
    .volatile;
    Ok(crate::sql::query::plan::volatile_output(
        expression,
        volatile,
        columns.storage,
        columns.txid,
    ) || crate::sql::query::plan::sorted_expensive(
        statement,
        expression,
        columns.scope,
        columns.storage,
        columns.txid,
        columns.arena,
    ))
}

/// Decides whether a retained reader can sort this statement itself, before
/// it runs: keys and filter that are non-volatile and need no routine
/// hand-off, and output items that either run before the sort the same way
/// or run after it (see [`postponed_item`]). Object storage does not matter:
/// rows that outgrow the leases there move to external runs.
pub(super) fn sort_admitted(
    statement: &Select<'_>,
    columns: &CatalogScopeCols<'_, '_, '_, '_>,
    catalog: &dyn crate::sql::eval::CatalogAccess,
    sequences: bool,
) -> Result<bool, SqlError> {
    if !sorts(statement) || statement.with_ties || !statement.locking.is_empty() {
        return Ok(false);
    }
    let mut safe_casts = true;
    let mut before_sort = |expression: &Expr<'_>, key: bool| -> Result<bool, SqlError> {
        runs_before_sort(
            expression,
            key,
            columns,
            catalog,
            &mut safe_casts,
            sequences,
        )
    };
    let keys = statement
        .order_by
        .iter()
        .map(|order| order.expression)
        .chain(statement.distinct_on.iter().copied());
    let mut key_targets = [&Expr::Null; MAX_PROJ];
    let mut n_keys = 0;
    for key in keys {
        let expression = crate::sql::exec::resolve_order_expr_pub(key, statement.items)?;
        let expression = if let Expr::Int(position) = expression {
            if statement
                .items
                .iter()
                .any(|item| !matches!(item, SelectItem::Expr { .. }))
            {
                return Ok(false);
            }
            match usize::try_from(*position)
                .ok()
                .and_then(|position| position.checked_sub(1))
                .and_then(|index| statement.items.get(index))
            {
                Some(SelectItem::Expr { expression, .. }) => expression,
                _ => return Ok(false),
            }
        } else {
            expression
        };
        if !before_sort(expression, true)? {
            return Ok(false);
        }
        if n_keys == MAX_PROJ {
            return Ok(false);
        }
        key_targets[n_keys] = expression;
        n_keys += 1;
    }
    if let Some(predicate) = statement.where_clause
        && !before_sort(predicate, false)?
    {
        return Ok(false);
    }
    for item in statement.items {
        let expression = match item {
            SelectItem::Expr { expression, .. } => expression,
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => continue,
            SelectItem::RecordStar(_) => return Ok(false),
        };
        // Postponed output runs after the sort and `DISTINCT ON`, for the
        // rows returned.
        let keyed = key_targets[..n_keys]
            .iter()
            .any(|key| **key == **expression);
        if !keyed && postponed_item(statement, expression, columns)? {
            continue;
        }
        if !before_sort(expression, keyed)? {
            return Ok(false);
        }
    }
    Ok(safe_casts)
}

impl<'a> SortState<'a> {
    /// Plans the keys and item places of an admitted sort; `items` are the
    /// reader's bound output items.
    pub(super) fn new(
        storage: &Storage,
        txid: u32,
        statement: &'a Select<'a>,
        items: &'a [SelectItem<'a>],
        scope: &QueryScope<'a>,
        columns: &CatalogScopeCols<'_, 'a, '_, '_>,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let n_order = statement.order_by.len();
        let keys = arena
            .alloc_slice_with(n_order + statement.distinct_on.len(), |_| SortKey {
                expression: &Expr::Null,
                source: SortKeySource::Expression,
                descending: false,
                nulls_first: false,
                collation: Collation::None,
            })
            .map_err(|_| arena_full())?;
        // DISTINCT ON expressions follow ORDER BY ascending, as the general
        // executor sorts them.
        let orders = statement
            .order_by
            .iter()
            .map(|order| {
                (
                    order.expression,
                    order.descending,
                    order.nulls_first,
                    "ORDER BY",
                )
            })
            .chain(
                statement
                    .distinct_on
                    .iter()
                    .map(|expression| (*expression, false, false, "DISTINCT ON")),
            );
        let mut targets = [&Expr::Null; MAX_PROJ];
        let mut resolved = [None; MAX_PROJ];
        if keys.len() > targets.len() {
            return Err(sql_err!(sqlstate::TOO_MANY_COLUMNS, "too many columns"));
        }
        for (index, (key, (original, descending, nulls_first, clause))) in
            keys.iter_mut().zip(orders).enumerate()
        {
            let target = crate::sql::query::resolve_clause_key(
                original,
                statement.items,
                scope,
                arena,
                storage,
                txid,
                &resolved[..index],
                clause,
                None,
            )?;
            let expression = target.expression;
            resolved[index] = Some(target);
            targets[index] = expression;
            *key = SortKey {
                expression: bind_expression(expression, arena, Some(columns), None)?,
                source: target.source,
                descending,
                nulls_first,
                collation: scope.expression_collation(storage, arena, expression)?,
            };
        }
        super::materialize::check_distinct_on_order(
            &targets[..n_order],
            &targets[n_order..keys.len()],
            statement.distinct_on,
        )?;
        let places = arena
            .alloc_slice_with(items.len(), |_| ItemPlace::Postponed)
            .map_err(|_| arena_full())?;
        let mut saved_values = keys.len();
        let mut output_positions = [usize::MAX; MAX_PROJ];
        let mut output_width = 0;
        let mut keeps_inputs = false;
        for ((place, item), original) in places.iter_mut().zip(items).zip(statement.items) {
            let width = item_width(item, scope)?;
            let end = output_width + width;
            if end > MAX_PROJ {
                return Err(sql_err!(sqlstate::TOO_MANY_COLUMNS, "too many columns"));
            }
            if let SelectItem::Expr { expression, .. } = original {
                match sort_projection(expression, output_width, &resolved[..keys.len()]) {
                    SortProjection::Reuse(key) => {
                        *place = ItemPlace::Key {
                            start: saved_values,
                            key,
                        };
                        saved_values += width;
                        output_width = end;
                        continue;
                    }
                    SortProjection::Other if postponed_item(statement, expression, columns)? => {
                        keeps_inputs = true;
                        output_width = end;
                        continue;
                    }
                    SortProjection::Key | SortProjection::Other => {}
                }
            }
            *place = ItemPlace::Saved {
                start: saved_values,
                width,
            };
            for (index, position) in output_positions[output_width..end].iter_mut().enumerate() {
                *position = saved_values - keys.len() + index;
            }
            saved_values += width;
            output_width = end;
        }
        for key in keys.iter_mut() {
            if let SortKeySource::Projection(column) = &mut key.source {
                *column = output_positions[*column];
            }
        }
        let tuples = if keeps_inputs {
            // Output computed after sorting keeps a different tuple layout.
            None
        } else {
            let width = saved_values - keys.len();
            let mut positions = [0; MAX_PROJ];
            let count = super::postgres_sort_columns(
                width,
                statement.items,
                &resolved[..keys.len()],
                &mut positions,
            );
            // Retained rows put the sort keys before the output columns.
            for position in &mut positions[..count] {
                *position = if *position < width {
                    *position + keys.len()
                } else {
                    *position - width
                };
            }
            let tuples = super::instrument::SortTuples::new(Some(&positions[..count]), 0, false)?
                .computed(super::sole_item_computed(statement.items));
            Some(&*arena.alloc(tuples).map_err(|_| arena_full())?)
        };
        let pool = storage.plan_build();
        Ok(Self {
            keys,
            unique: statement.distinct_on.len(),
            outputs: items,
            items: places,
            saved_values,
            keeps_inputs,
            entries: pool.lease(0).map_err(sort_full)?,
            bytes: pool.lease(0).map_err(sort_full)?,
            order: pool.lease(0).map_err(sort_full)?,
            tuples,
            presorted: &[],
            bound: None,
            bounded: pool.lease(0).map_err(sort_full)?,
            heap: None,
            batches: None,
            spill: None,
            filled: false,
            next: 0,
            current: None,
        })
    }

    pub(super) fn filled(&self) -> bool {
        self.filled
    }

    pub(super) fn with_presorted(mut self, keys: &'a [u8]) -> Result<Self, SqlError> {
        self.presorted = keys;
        if !keys.is_empty() && self.unique == 0 && !instrument::active() {
            self.batches = Some(Batches {
                rows: 0,
                lookahead: self.bytes.pool().lease(0).map_err(sort_full)?,
            });
        }
        Ok(self)
    }

    /// Quantified comparisons can rewind the sorted output after reading
    /// part of it. Retain the output from all batches for that reader.
    pub(super) fn keep_batches(&mut self) {
        debug_assert!(self.batches.as_ref().is_none_or(|batch| batch.rows == 0));
        self.batches = None;
    }

    pub(super) fn batch_ended(&self) -> bool {
        self.batches
            .as_ref()
            .is_some_and(|batch| !batch.lookahead.is_empty())
    }

    /// Frees a finished batch before taking its first lookahead row.
    pub(super) fn next_batch(&mut self) -> Result<bool, SqlError> {
        let Some(batch) = &mut self.batches else {
            return Ok(false);
        };
        self.entries.clear();
        self.bytes.clear();
        self.order.clear();
        self.spill = None;
        if batch.lookahead.is_empty() || self.bound.is_some_and(|bound| bound <= batch.rows) {
            batch.lookahead.clear();
            return Ok(false);
        }
        Self::buffer(
            &mut self.entries,
            &mut self.bytes,
            batch.lookahead.as_slice(),
        )?;
        self.bound = self.bound.map(|bound| bound - batch.rows);
        batch.rows = 1;
        batch.lookahead.clear();
        self.filled = false;
        self.next = 0;
        Ok(true)
    }

    pub(super) fn set_bound(&mut self, skip: u64, remaining: u64) {
        let rank = skip.saturating_add(remaining);
        // tuplesort_set_bound declines a bound above INT_MAX / 2.
        self.bound = (self.unique == 0 && rank > 0 && rank <= (i32::MAX as u64) / 2)
            .then_some(rank as usize);
    }

    /// Whether item `index` runs after the sort.
    pub(super) fn postponed(&self, index: usize) -> bool {
        matches!(self.items[index], ItemPlace::Postponed)
    }

    fn entry(&self, index: usize) -> &[u8] {
        let id = self.order[index];
        if let Some(heap) = &self.heap {
            return heap.rows.row(self.entries.as_slice(), id);
        }
        buffered_row(self.bytes.as_slice(), self.entries.as_slice()[id as usize])
    }

    fn current(&self) -> Result<&[u8], SqlError> {
        let missing = || sql_err!(sqlstate::INTERNAL_ERROR, "retained sort has no current row");
        let index = self.current.ok_or_else(missing)?;
        if let Some(merge) = self.spill.as_ref().and_then(|spill| spill.merge.as_ref()) {
            let merge = &merge[0];
            let length = merge.row.ok_or_else(missing)?;
            return Ok(&self.bytes.as_slice()[..length]);
        }
        Ok(self.entry(index))
    }

    /// Appends one input row, encoded as its keys, saved item values and,
    /// when items run after the sort, its input columns. With object storage
    /// attached, the rows saved before are first written as a run when
    /// keeping this one too would pass `work_mem`, as PostgreSQL's sort
    /// starts writing tapes there, or the leases cannot hold it.
    pub(super) fn push_encoded(
        &mut self,
        storage: &Storage,
        txid: u32,
        row: &[u8],
    ) -> Result<(), SqlError> {
        let spills = storage.spill_attached();
        if let Some(heap) = &mut self.heap {
            let tuples = self
                .tuples
                .expect("bounded heap has a tuple layout")
                .bounded(true);
            let offered = heap.push(
                SizeSource { storage, txid },
                &tuples,
                self.keys,
                self.entries.as_mut_slice(),
                self.order.as_mut_slice(),
                row,
            );
            match offered {
                Err(error) if spills && error.is_plan_build_exhausted() => {
                    // The heap's winners still contain every row that can
                    // reach the bound. Merge them with the remaining input.
                    self.bytes = self.heap.take().expect("bounded heap").rows.into_buffer();
                    self.order.clear();
                    self.spill_rows(storage, txid)?;
                    self.entries.clear();
                    self.bytes.clear();
                }
                result => return result,
            }
        }
        if let Some(batch) = &mut self.batches {
            let minimum = self.bound.map_or(MIN_INCREMENTAL_SORT_BATCH, |bound| {
                bound.min(MIN_INCREMENTAL_SORT_BATCH)
            });
            if batch.rows >= minimum
                && let Some(&entry) = self.entries.as_slice().last()
            {
                let previous = buffered_row(self.bytes.as_slice(), entry);
                for &column in self.presorted {
                    let column = usize::from(column);
                    if !compare_column(storage, txid, self.keys[column], column, previous, row)?
                        .is_eq()
                    {
                        batch.lookahead.extend_from_slice(row).map_err(sort_full)?;
                        return Ok(());
                    }
                }
            }
        }
        if spills && !self.entries.is_empty() {
            let held = self.bytes.len()
                + row.len()
                + (self.entries.len() + 1) * core::mem::size_of::<(u32, u32)>();
            let allowed = usize::try_from(crate::sql::guc::work_mem_kilobytes())
                .unwrap_or(0)
                .saturating_mul(1024);
            if held > allowed {
                self.spill_rows(storage, txid)?;
            }
        }
        match Self::buffer(&mut self.entries, &mut self.bytes, row) {
            Err(full) if spills && !self.entries.is_empty() && full.is_plan_build_exhausted() => {
                self.spill_rows(storage, txid)?;
                Self::buffer(&mut self.entries, &mut self.bytes, row)?;
            }
            buffered => buffered?,
        }
        if let Some(batch) = &mut self.batches {
            batch.rows += 1;
        }
        if self.spill.is_none()
            && self.presorted.is_empty()
            && let (Some(tuples), Some(bound)) = (self.tuples, self.bound)
        {
            match self.account_bounded_row(SizeSource { storage, txid }, tuples, bound, row) {
                Err(error) if spills && error.is_plan_build_exhausted() => {
                    self.order.clear();
                    self.spill_rows(storage, txid)?;
                }
                accounted => accounted?,
            }
        }
        Ok(())
    }

    fn account_bounded_row(
        &mut self,
        source: SizeSource<'_>,
        tuples: &instrument::SortTuples,
        bound: usize,
        row: &[u8],
    ) -> Result<(), SqlError> {
        let tuples = tuples.bounded(true);
        // Retained tuple layouts specify their columns at planning, so
        // sizing does not need the first row once the heap discards it.
        if self.bounded.is_empty() {
            self.bounded
                .push(tuples.model(None, Some(bound)))
                .map_err(sort_full)?;
        }
        let model = &mut self.bounded.as_mut_slice()[0];
        tuples.push(source, model, None, row)?;
        if model.bounded() {
            self.form_heap(source, &tuples, bound)?;
        }
        Ok(())
    }

    fn form_heap(
        &mut self,
        source: SizeSource<'_>,
        tuples: &instrument::SortTuples,
        bound: usize,
    ) -> Result<(), SqlError> {
        self.number_entries()?;
        let pool = source.storage.plan_build();
        let mut charges = pool.lease(bound).map_err(sort_full)?;
        let empty = pool.lease(0).map_err(sort_full)?;
        let row =
            |id: u32| buffered_row(self.bytes.as_slice(), self.entries.as_slice()[id as usize]);
        let count =
            pg_qsort::form_bounded_heap(self.order.as_mut_slice(), bound, &mut |left, right| {
                compare_rows(
                    source.storage,
                    source.txid,
                    self.keys,
                    row(left),
                    row(right),
                )
            })?;
        self.order.truncate(count);
        // Once the heap selects its entries, the original offsets can hold
        // their heap positions. The lengths still locate every input row.
        let entries = self.entries.as_mut_slice();
        for entry in entries.iter_mut() {
            entry.0 = u32::MAX;
        }
        for (position, &id) in self.order.as_slice().iter().enumerate() {
            entries[id as usize].0 = position as u32;
        }
        let (mut original, mut saved, mut kept, mut charge) = (0, 0, 0, 0);
        let bytes = self.bytes.as_mut_slice();
        for input in 0..entries.len() {
            let (position, length) = entries[input];
            let end = original + length as usize;
            if position != u32::MAX {
                let row = &bytes[original..end];
                let chunk = tuples.chunk(source, row, row);
                charges.push_reserved(chunk).map_err(sort_full)?;
                charge += chunk;
                bytes.copy_within(original..end, saved);
                entries[kept] = (saved as u32, length);
                self.order[position as usize] = kept as u32;
                saved += length as usize;
                kept += 1;
            }
            original = end;
        }
        self.bytes.truncate(saved);
        self.bytes.shrink_to_fit();
        self.entries.truncate(kept);
        self.entries.shrink_to_fit();
        self.order.shrink_to_fit();
        self.heap = Some(BoundedRows {
            rows: HeapRows::from_buffer(core::mem::replace(&mut self.bytes, empty))?,
            charges,
            charge,
        });
        Ok(())
    }

    /// Saves `row` in the leases; when they cannot hold it, nothing is
    /// appended and the error names `plan_build_bytes`.
    fn buffer(
        entries: &mut MutableSlice<(u32, u32)>,
        bytes: &mut MutableSlice<u8>,
        row: &[u8],
    ) -> Result<(), SqlError> {
        let start = bytes.len();
        let end = start + row.len();
        let (Ok(start32), Ok(length32), Ok(_)) = (
            u32::try_from(start),
            u32::try_from(row.len()),
            u32::try_from(end),
        ) else {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "retained sort exceeds 4 GiB of rows"
            )
            .plan_build_exhausted());
        };
        if end > bytes.capacity_entries() {
            // Grow geometrically: each move copies the rows saved so far.
            let grown = bytes
                .capacity_entries()
                .saturating_mul(2)
                .min(bytes.max_entries())
                .max(end);
            bytes.reserve_exact(grown).map_err(sort_full)?;
        }
        // Reserve the record before copying bytes. A failed reservation leaves
        // the current input row intact and nothing half appended to the sort.
        entries.push((start32, length32)).map_err(sort_full)?;
        if let Err(error) = bytes.extend_from_slice(row) {
            entries.pop();
            return Err(sort_full(error));
        }
        Ok(())
    }

    /// Writes the saved rows as sorted runs after the runs written before and
    /// empties the leases. Writing reads no block, so it never pauses.
    fn spill_rows(&mut self, storage: &Storage, txid: u32) -> Result<(), SqlError> {
        self.bounded.clear();
        if self.spill.is_none() {
            self.spill = Some(Spill {
                ordinal: 0,
                bytes_written: 0,
                segments: storage.plan_build().lease(16).map_err(sort_full)?,
                sequences: 0,
                next_sequence: 0,
                merge: None,
            });
        }
        let Self {
            keys,
            entries,
            bytes,
            spill,
            ..
        } = self;
        let spill = spill.as_mut().expect("spill state");
        let keys = *keys;
        let mut compare =
            |left: &[u8], right: &[u8]| compare_rows(storage, txid, keys, left, right);
        let saved = bytes.as_slice();
        let rows = entries
            .as_slice()
            .iter()
            .map(|&(start, length)| &saved[start as usize..(start + length) as usize]);
        let mut sorter = storage.external_sorter()?;
        sorter.reset();
        let Spill {
            ordinal,
            segments,
            sequences,
            next_sequence,
            ..
        } = spill;
        *ordinal = storage
            .with_block_store(|store| {
                sorter.write_unmerged_runs(store, &mut compare, *ordinal, rows, &mut |run| {
                    segments
                        .push(Segment {
                            run,
                            sequence: *next_sequence,
                        })
                        .map_err(sort_full)?;
                    *next_sequence += 1;
                    *sequences += 1;
                    Ok(())
                })
            })
            .ok_or_else(detached)??;
        drop(sorter);
        spill.bytes_written = spill
            .bytes_written
            .saturating_add(bytes.len())
            .saturating_add(entries.len().saturating_mul(ORDINAL_BYTES));
        entries.truncate(0);
        bytes.truncate(0);
        Ok(())
    }

    /// Merges the runs until at most [`MERGE_FAN_IN`] sequences remain, then
    /// starts the merge that returns their rows. A wait keeps every merge's
    /// position; the next call continues it.
    fn merge_spilled(&mut self, storage: &Storage, txid: u32) -> Result<(), SqlError> {
        loop {
            let spill = self.spill.as_mut().expect("spill state");
            if spill.merge.is_none() {
                let returns = spill.sequences <= MERGE_FAN_IN;
                let count = spill.sequences.min(MERGE_FAN_IN);
                let mut state = storage.plan_build().lease(1).map_err(sort_full)?;
                let mut merge = Merge {
                    returns,
                    count,
                    inputs: [NO_INPUT; MERGE_FAN_IN],
                    buffers: Default::default(),
                    output: spill.next_sequence,
                    returned: None,
                    row: None,
                };
                start_inputs(spill.segments.as_slice(), &mut merge.inputs[..count]);
                for buffer in &mut merge.buffers[..count] {
                    let mut leased = storage
                        .plan_build()
                        .lease::<u8>(2 * MAX_PAYLOAD)
                        .map_err(sort_full)?;
                    while leased.len() < 2 * MAX_PAYLOAD {
                        leased.push_reserved(0).map_err(sort_full)?;
                    }
                    *buffer = Some(leased);
                }
                state.push_reserved(merge).map_err(sort_full)?;
                spill.next_sequence += u32::from(!returns);
                spill.merge = Some(state);
            }
            if spill.merge.as_ref().is_some_and(|merge| merge[0].returns) {
                return Ok(());
            }
            self.write_merge(storage, txid)?;
        }
    }

    /// Writes an earlier merge's rows as a new sequence, one segment per
    /// call, then drops the sequences it read.
    fn write_merge(&mut self, storage: &Storage, txid: u32) -> Result<(), SqlError> {
        let keys = self.keys;
        let spill = self.spill.as_mut().expect("spill state");
        let merge = &mut spill.merge.as_mut().expect("merge state")[0];
        let mut sorter = storage.external_sorter()?;
        let mut reader = storage.external_run_reader()?;
        let written = storage
            .with_block_store(|store| {
                sorter.begin_segment();
                let mut merged = || -> Result<(), SqlError> {
                    while let Some(best) = next_input(
                        storage,
                        txid,
                        keys,
                        spill.segments.as_slice(),
                        merge,
                        &mut reader,
                        store,
                    )? {
                        let InputState::Row(length) = merge.inputs[best].state else {
                            unreachable!("the chosen input has a row");
                        };
                        let buffer = merge.buffers[best].as_ref().expect("input buffer");
                        sorter.append_segment(
                            store,
                            &buffer.as_slice()[MAX_PAYLOAD..MAX_PAYLOAD + length],
                        )?;
                        merge.inputs[best].state = InputState::Needs;
                    }
                    Ok(())
                };
                // A wait ends the segment where the rows written so far stop.
                let merged = merged();
                let segment = sorter.finish_segment(store)?;
                Ok::<_, SqlError>((merged, segment))
            })
            .ok_or_else(detached)??;
        drop((sorter, reader));
        let (merged, segment) = written;
        if let Some(run) = segment {
            spill
                .segments
                .push(Segment {
                    run,
                    sequence: merge.output,
                })
                .map_err(sort_full)?;
        }
        merged?;
        // The merge read its inputs' segments, which come first.
        let read = merge.inputs[merge.count - 1].end;
        let segments = spill.segments.as_mut_slice();
        let kept = segments.len() - read;
        segments.copy_within(read.., 0);
        spill.segments.truncate(kept);
        spill.sequences = spill.sequences + 1 - merge.count;
        spill.merge = None;
        Ok(())
    }

    /// Orders the rows once the input ended: in the leases, or, once rows
    /// were spilled or with object storage attached when the leases cannot
    /// hold the order, by merging external runs.
    pub(super) fn finish_fill(&mut self, storage: &Storage, txid: u32) -> Result<(), SqlError> {
        if self.spill.is_none() {
            match self.finish_in_memory(storage, txid) {
                Err(error) if error.is_plan_build_exhausted() && storage.spill_attached() => {
                    self.order.clear();
                }
                finished => return finished,
            }
        }
        if !self.entries.is_empty() {
            self.spill_rows(storage, txid)?;
            self.entries.clear();
            self.bytes.clear();
            self.order.clear();
        }
        self.merge_spilled(storage, txid)?;
        super::instrument::node(super::instrument::Role::Sort).sorted(
            super::instrument::SortSpace {
                method: super::instrument::SortMethod::ExternalMerge,
                bytes: self.spill.as_ref().expect("filled spill").bytes_written,
            },
        );
        self.filled = true;
        self.next = 0;
        Ok(())
    }

    /// Orders the rows and merges any runs in leases separate from the input.
    fn number_entries(&mut self) -> Result<(), SqlError> {
        if self.entries.len() > u32::MAX as usize {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "retained sort exceeds 4294967295 rows"
            )
            .plan_build_exhausted());
        }
        self.order.truncate(0);
        self.order
            .reserve_exact(self.entries.len())
            .map_err(sort_full)?;
        for row in 0..self.entries.len() {
            self.order.push_reserved(row as u32).map_err(sort_full)?;
        }
        Ok(())
    }

    fn finish_in_memory(&mut self, storage: &Storage, txid: u32) -> Result<(), SqlError> {
        if let Some(heap) = &self.heap {
            let keys = self.keys;
            let entries = self.entries.as_slice();
            pg_qsort::sort_bounded_heap(self.order.as_mut_slice(), &mut |left, right| {
                compare_rows(
                    storage,
                    txid,
                    keys,
                    heap.rows.row(entries, left),
                    heap.rows.row(entries, right),
                )
            })?;
            let model = self.bounded[0];
            instrument::node(instrument::Role::Sort).sorted(instrument::SortSpace::from_postgres(
                model.space(Some(heap.charge)),
                true,
            ));
            self.filled = true;
            return Ok(());
        }
        self.number_entries()?;
        let keys = self.keys;
        let bytes = self.bytes.as_slice();
        let entries = self.entries.as_slice();
        let row = |(start, length): (u32, u32)| &bytes[start as usize..(start + length) as usize];
        let compare_key = |left: u32, right: u32, column: usize| {
            compare_column(
                storage,
                txid,
                keys[column],
                column,
                row(entries[left as usize]),
                row(entries[right as usize]),
            )
        };
        let mut compare = |left, right| {
            for column in 0..keys.len() {
                let ordering = compare_key(left, right, column)?;
                if !ordering.is_eq() {
                    return Ok(ordering);
                }
            }
            Ok(core::cmp::Ordering::Equal)
        };
        let pool = storage.plan_build();
        let sort = super::instrument::node(super::instrument::Role::Sort);
        if !self.presorted.is_empty() {
            let count = entries.len();
            let mut scratch = pool.lease::<u32>(3 * count).map_err(sort_full)?;
            for _ in 0..3 * count {
                scratch.push_reserved(0).map_err(sort_full)?;
            }
            let (workspace, output) = scratch.as_mut_slice().split_at_mut(2 * count);
            let (kept, _) = pg_incremental_sort(
                self.order.as_slice(),
                workspace,
                output,
                self.bound,
                &mut |left, right| {
                    for &key in self.presorted {
                        if !compare_key(left, right, usize::from(key))?.is_eq() {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                },
                &mut compare,
                &mut |_, _, _| Ok(()),
            )?;
            self.order.as_mut_slice()[..kept].copy_from_slice(&output[..kept]);
            self.order.truncate(kept);
            sort.sorted(super::instrument::SortSpace {
                method: super::instrument::SortMethod::Quicksort,
                bytes: bytes.len() + core::mem::size_of_val(entries),
            });
            self.filled = true;
            self.next = 0;
            return Ok(());
        }
        if sort.measured() {
            if let Some(tuples) = self.tuples {
                let model = if let Some(&bounded) = self.bounded.first() {
                    bounded
                } else {
                    let first = entries.first().copied().map(row);
                    let source = SizeSource { storage, txid };
                    let mut model = tuples.model(first, self.bound);
                    for &entry in entries {
                        tuples.push(source, &mut model, first, row(entry))?;
                    }
                    model
                };
                let bounded = model.bounded();
                sort.sorted(super::instrument::SortSpace::from_postgres(
                    model.space(None),
                    bounded,
                ));
            } else {
                sort.sorted(super::instrument::SortSpace {
                    method: super::instrument::SortMethod::Quicksort,
                    bytes: bytes.len()
                        + core::mem::size_of_val(entries)
                        + core::mem::size_of_val(self.order.as_slice()),
                });
            }
        }
        let kept = pg_tuplesort(self.order.as_mut_slice(), None, &mut compare)?;
        self.order.truncate(kept);
        self.filled = true;
        self.next = 0;
        Ok(())
    }

    /// Makes the next sorted row current; `false` at the end. Under
    /// `DISTINCT ON`, a row whose expressions equal its predecessor's is
    /// skipped.
    pub(super) fn advance(
        &mut self,
        storage: &Storage,
        txid: u32,
        sort: super::instrument::Node,
    ) -> Result<bool, SqlError> {
        if self.spill.is_some() {
            return self.advance_spilled(storage, txid, sort);
        }
        while self.next < self.order.len() {
            let index = self.next;
            let duplicate =
                index > 0 && self.unique > 0 && self.same_distinct(storage, txid, index)?;
            self.next += 1;
            sort.row();
            if duplicate {
                continue;
            }
            self.current = Some(index);
            return Ok(true);
        }
        self.current = None;
        Ok(false)
    }

    /// Reads the last merge's next row to the start of `bytes`, past rows
    /// that repeat the last one's `DISTINCT ON` values. A wait keeps every
    /// input's position and the last row, so the same call resumes.
    fn advance_spilled(
        &mut self,
        storage: &Storage,
        txid: u32,
        sort: super::instrument::Node,
    ) -> Result<bool, SqlError> {
        loop {
            let keys = self.keys;
            let spill = self.spill.as_mut().expect("spill state");
            let merge = &mut spill.merge.as_mut().expect("merge state")[0];
            if let Some(returned) = merge.returned.take() {
                merge.inputs[returned].state = InputState::Needs;
            }
            let mut reader = storage.external_run_reader()?;
            let best = storage
                .with_block_store(|store| {
                    next_input(
                        storage,
                        txid,
                        keys,
                        spill.segments.as_slice(),
                        merge,
                        &mut reader,
                        store,
                    )
                })
                .ok_or_else(detached)??;
            drop(reader);
            let Some(best) = best else {
                self.current = None;
                return Ok(false);
            };
            let InputState::Row(length) = merge.inputs[best].state else {
                unreachable!("the chosen input has a row");
            };
            let row = &merge.buffers[best]
                .as_ref()
                .expect("input buffer")
                .as_slice()[MAX_PAYLOAD + ORDINAL_BYTES..MAX_PAYLOAD + length];
            let kept = merge.row.unwrap_or(0);
            let first = merge.row.is_none();
            // The new row follows the last one until they are compared.
            self.bytes.truncate(kept);
            self.bytes
                .reserve_exact(kept + row.len())
                .map_err(sort_full)?;
            self.bytes.extend_from_slice(row).map_err(sort_full)?;
            let bytes = self.bytes.as_slice();
            let duplicate = self.unique > 0
                && !first
                && self.equal_distinct(storage, txid, &bytes[..kept], &bytes[kept..])?;
            sort.row();
            if duplicate {
                self.bytes.truncate(kept);
                let merge = self.merge_mut();
                merge.inputs[best].state = InputState::Needs;
                continue;
            }
            let length = self.bytes.len() - kept;
            self.bytes.as_mut_slice().copy_within(kept.., 0);
            self.bytes.truncate(length);
            let merge = self.merge_mut();
            merge.row = Some(length);
            merge.returned = Some(best);
            self.current = Some(0);
            return Ok(true);
        }
    }

    fn merge_mut(&mut self) -> &mut Merge {
        &mut self
            .spill
            .as_mut()
            .and_then(|spill| spill.merge.as_mut())
            .expect("merge state")[0]
    }

    /// Whether sorted row `index` repeats its predecessor's `DISTINCT ON`
    /// values; NULLs are not distinct from each other.
    fn same_distinct(&self, storage: &Storage, txid: u32, index: usize) -> Result<bool, SqlError> {
        self.equal_distinct(storage, txid, self.entry(index - 1), self.entry(index))
    }

    /// Whether `row` repeats `previous`'s `DISTINCT ON` values.
    fn equal_distinct(
        &self,
        storage: &Storage,
        txid: u32,
        previous: &[u8],
        row: &[u8],
    ) -> Result<bool, SqlError> {
        let first = self.keys.len() - self.unique;
        for (column, key) in self.keys.iter().enumerate().skip(first) {
            let left = crate::sql::exec::ProjectedValue::column(previous, column);
            let right = crate::sql::exec::ProjectedValue::column(row, column);
            let equal = match (left.is_null(), right.is_null()) {
                (true, true) => true,
                (false, false) => super::materialize::compare_materialized_key(
                    storage,
                    txid,
                    key.collation,
                    left,
                    right,
                )?
                .is_eq(),
                _ => false,
            };
            if !equal {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Encodes one filtered input row: its sort keys, saved output values
    /// and, for postponed items, its input columns.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn encode_input<'work>(
        &self,
        scope: &QueryScope<'_>,
        storage: &Storage,
        txid: u32,
        row: &scan::JoinRow<'_, 'work, '_>,
        work: &'work Arena,
        params: &[Datum<'_>],
        subqueries: Option<&crate::sql::eval::SubqueryValues<'_, '_>>,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<&'work [u8], SqlError> {
        let catalog = StorageCatalog {
            storage,
            routine_workspace: work,
            txid,
            invocations: None,
            statement_arena: None,
        };
        let hooks = EvalHooks {
            catalog: Some(&catalog),
            subs: subqueries,
            sequences,
            ..crate::sql::eval::NO_HOOKS
        };
        let mut output = [Datum::Null; MAX_PROJ];
        let output_width = self.saved_values - self.keys.len();
        for (item, &place) in self.outputs.iter().zip(self.items) {
            let ItemPlace::Saved { start, width } = place else {
                continue;
            };
            let mut projected = [Datum::Null; MAX_PROJ];
            let actual = project_row(
                core::slice::from_ref(item),
                scope,
                row,
                work,
                params,
                &hooks,
                &mut projected,
                None,
            )?;
            if width != actual {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "retained sort item width changed"
                ));
            }
            let start = start - self.keys.len();
            output[start..start + width].copy_from_slice(&projected[..width]);
        }
        let mut keys = [Datum::Null; MAX_PROJ];
        let mut values = crate::mem::arena::ArenaList::new(work);
        for (index, key) in self.keys.iter().enumerate() {
            let target = ResolvedSortKey {
                expression: key.expression,
                source: key.source,
            };
            let value = target.value(&output[..output_width], &keys[..index], |expression| {
                eval_full(expression, work, params, row, &hooks)
            })?;
            storage.validate_text_collation(key.collation, &value)?;
            keys[index] = value;
            values.push(value).map_err(|_| arena_full())?;
        }
        for &place in self.items {
            if let ItemPlace::Key { start, key } = place {
                output[start - self.keys.len()] = keys[key];
            }
        }
        for &value in &output[..output_width] {
            values.push(value).map_err(|_| arena_full())?;
        }
        if self.keeps_inputs {
            for table in 0..scope.n {
                let width = scope.defs.get(table).expect("resolved").n_columns;
                match row
                    .table_values(table)
                    .filter(|_| row.table_present(table) == Some(true))
                {
                    Some(columns) if !columns.is_empty() || width == 0 => {
                        values.push(Datum::Bool(true)).map_err(|_| arena_full())?;
                        for column in 0..width {
                            values
                                .push(columns.get(column).copied().unwrap_or(Datum::Null))
                                .map_err(|_| arena_full())?;
                        }
                    }
                    _ => {
                        values.push(Datum::Bool(false)).map_err(|_| arena_full())?;
                        for _ in 0..width {
                            values.push(Datum::Null).map_err(|_| arena_full())?;
                        }
                    }
                }
            }
        }
        let values = values.as_slice();
        let length = crate::sql::exec::projected_row_len(values)?;
        let bytes = work
            .alloc_slice_with(length, |_| 0u8)
            .map_err(|_| arena_full())?;
        crate::sql::exec::encode_projected_into(values, bytes)?;
        Ok(&*bytes)
    }

    pub(super) fn finish_row(&mut self) {
        self.current = None;
    }

    pub(super) fn has_current(&self) -> bool {
        self.current.is_some()
    }

    /// Returns to the first sorted row; the saved rows stay.
    pub(super) fn rewind(&mut self) {
        self.next = 0;
        self.current = None;
        if let Some(spill) = &mut self.spill
            && let Some(merge) = &mut spill.merge
        {
            let merge = &mut merge[0];
            start_inputs(spill.segments.as_slice(), &mut merge.inputs[..merge.count]);
            merge.returned = None;
            merge.row = None;
        }
    }

    /// The current row's saved values of item `index`, detached into
    /// `frame`.
    pub(super) fn saved_item<'frame>(
        &self,
        index: usize,
        frame: &'frame Arena,
    ) -> Result<&'frame [Datum<'frame>], SqlError> {
        let (start, width) = match self.items[index] {
            ItemPlace::Saved { start, width } => (start, width),
            ItemPlace::Key { start, .. } => (start, 1),
            ItemPlace::Postponed => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "retained sort item is not saved"
                ));
            }
        };
        let row = self.current()?;
        let values = frame
            .alloc_slice_with(width, |_| Datum::Null)
            .map_err(|_| arena_full())?;
        for (offset, value) in values.iter_mut().enumerate() {
            *value = crate::sql::exec::detach_routine_datum(
                crate::sql::exec::decode_projected_col_record(row, start + offset, frame)?,
                frame,
            )?;
        }
        Ok(values)
    }

    /// The current row's input columns as a joined row, for postponed items.
    pub(super) fn with_input_row<'work, R>(
        &'work self,
        scope: &'work QueryScope<'a>,
        work: &'work Arena,
        each: impl FnOnce(&scan::JoinRow<'_, 'work, '_>) -> Result<R, SqlError>,
    ) -> Result<R, SqlError> {
        let row = self.current()?;
        let bound = work
            .alloc_slice_with(scope.n, |_| None::<scan::BoundRow<'work>>)
            .map_err(|_| arena_full())?;
        let order = work
            .alloc_slice_with(scope.n, |index| index)
            .map_err(|_| arena_full())?;
        let rowids = work
            .alloc_slice_with(scope.n, |_| None::<u64>)
            .map_err(|_| arena_full())?;
        let mut column = self.saved_values;
        for (table, target) in bound.iter_mut().enumerate() {
            let width = scope.defs.get(table).expect("resolved").n_columns;
            let present = matches!(
                crate::sql::exec::decode_projected_pub(row, column),
                Datum::Bool(true)
            );
            column += 1;
            if present {
                let values = work
                    .alloc_slice_with(scope.row_width(table), |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                for (offset, value) in values[..width].iter_mut().enumerate() {
                    *value =
                        crate::sql::exec::decode_projected_col_record(row, column + offset, work)?;
                }
                *target = Some(scan::BoundRow::Values { values });
            }
            column += width;
        }
        each(&scan::JoinRow {
            scope,
            values: scan::JoinRowValues::Bound {
                bound,
                order,
                count: scope.n,
                buffers: &[],
                buffer_offsets: &[],
            },
            rowids,
            visible: scope.n,
            arena: work,
        })
    }
}
