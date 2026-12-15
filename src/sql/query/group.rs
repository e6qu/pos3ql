//! Grouped and aggregate execution: `GROUP BY`, grouping sets, and `HAVING`.
//!
//! One scan collects the distinct group keys, a second folds each group's
//! aggregates, and `HAVING` filters the result — sort-based throughout, so no
//! hash table is needed and no key encoding has to survive between phases.
//! The passes read the same input rows in the same order; a `WHERE` condition
//! a pass cannot repeat (a volatile or routine call, a correlated subquery)
//! runs once per input row, and later passes reuse its verdict.
//! `GROUPING SETS` (and the `ROLLUP` / `CUBE` spellings) run this per set, with
//! the columns a set collapses reading NULL.

use super::index_paths::join_query::PlannedJoin;
use crate::mem::arena::{Arena, ArenaList};
use crate::pg::respond::Responder;
use crate::sql::ast::{Collation, Expr, FromClause, GroupingSet, Select, SelectItem};
use crate::sql::eval::{ColumnLookup, EvalHooks, SqlError, eval_full, sqlstate};
use crate::sql::types::{ColType, Datum};
use crate::sql_err;
use crate::stack_format;

use crate::sql::exec::MAX_PROJ;

use super::aggregate::AggState;
use super::subquery::{correlated_in_expression, correlated_scan_conjuncts};
use super::{
    JoinRow, Outcome, QueryScope, ScopeSchema, arena_full, expr_contains_node, instrument,
    pax_column_demand, resolve_order_target, sql_fail, sql_ok,
};
use crate::storage::Storage;

pub(super) fn compare_group_rows(
    storage: &Storage,
    txid: u32,
    collations: &[Collation],
    left: &[u8],
    right: &[u8],
) -> Result<core::cmp::Ordering, SqlError> {
    for (index, &collation) in collations.iter().enumerate() {
        let left = crate::sql::exec::ProjectedValue::column(left, index);
        let right = crate::sql::exec::ProjectedValue::column(right, index);
        let ordering =
            super::materialize::compare_materialized_key(storage, txid, collation, left, right)?;
        if !ordering.is_eq() {
            return Ok(ordering);
        }
    }
    Ok(core::cmp::Ordering::Equal)
}

/// The `WHERE` conditions a grouping evaluates per input row outside its
/// scans: those reading a correlated subquery, and those calling a volatile
/// function or a user routine. Every pass reads the same rows in the same
/// order, so the first pass to reach a row keeps its verdict and the later
/// passes reuse it: each call runs once per input row, as in PostgreSQL's
/// single read of the aggregate's input. The verdicts take a bit per row of
/// the persistent tail; exhausting it is the arena's named error.
pub(crate) struct InputFilter<'a> {
    /// The correlated subqueries the `WHERE` reads.
    correlated: &'a [&'a Expr<'a>],
    /// The conditions with calls, which the scans do not apply.
    calls: Option<&'a Expr<'a>>,
    /// What runs per row: the whole `WHERE` when it reads a correlated
    /// subquery, otherwise the conditions with calls.
    condition: Option<&'a Expr<'a>>,
    verdicts: core::cell::RefCell<ArenaList<'a, u64>>,
    rows: core::cell::Cell<usize>,
    next: core::cell::Cell<usize>,
}

impl<'a> InputFilter<'a> {
    /// The filter for `statement`'s `WHERE`, and the statement whose
    /// `WHERE` keeps only the conditions the scans may repeat.
    pub(crate) fn split(
        statement: &'a Select<'a>,
        storage: &Storage,
        txid: u32,
        correlated: &[&'a Expr<'a>],
        arena: &'a Arena,
    ) -> Result<(&'a Select<'a>, Self), SqlError> {
        let whole = statement.where_clause;
        let correlated = correlated_in_expression(whole, correlated, arena)?;
        let (statement, calls) = split_call_conditions(statement, storage, txid, arena)?;
        let condition = if correlated.is_empty() { calls } else { whole };
        let filter = Self {
            correlated,
            calls,
            condition,
            verdicts: core::cell::RefCell::new(ArenaList::new_persistent(arena)),
            rows: core::cell::Cell::new(0),
            next: core::cell::Cell::new(0),
        };
        Ok((statement, filter))
    }

    /// The correlated subqueries the `WHERE` reads; the scans skip the
    /// conditions that read them.
    pub(super) fn correlated(&self) -> &'a [&'a Expr<'a>] {
        self.correlated
    }

    /// The conditions with calls, which the scans do not apply.
    pub(super) fn calls(&self) -> Option<&'a Expr<'a>> {
        self.calls
    }

    /// A pass starts reading the input from its first row.
    pub(super) fn start_pass(&self) {
        self.next.set(0);
    }

    /// Whether the pass's next input row passes the conditions.
    pub(super) fn passes(
        &self,
        arena: &'a Arena,
        params: &[Datum<'a>],
        hooks: &EvalHooks<'_, 'a>,
        row: &JoinRow<'_, 'a, '_>,
        outer: Option<&dyn ColumnLookup<'a>>,
    ) -> Result<bool, SqlError> {
        let Some(condition) = self.condition else {
            return Ok(true);
        };
        let index = self.next.get();
        self.next.set(index + 1);
        let (word, bit) = (index / 64, 1u64 << (index % 64));
        if index < self.rows.get() {
            let verdicts = self.verdicts.borrow();
            return Ok(verdicts.borrowed_slice()[word] & bit != 0);
        }
        if index != self.rows.get() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a grouping pass skipped input rows"
            ));
        }
        // Only the verdict escapes: the subqueries' values and the
        // condition's scratch are reclaimed even when the scan keeps each
        // row's allocations.
        let mark = arena.mark();
        let verdict = match hooks.subs {
            Some(base) => super::subquery::correlated_where_passes(
                base,
                Some(condition),
                row,
                outer,
                arena,
                params,
                hooks,
            ),
            None => super::plan::where_passes(
                condition,
                arena,
                params,
                &super::scan::Chained { inner: row, outer },
                hooks,
            ),
        };
        // SAFETY: nothing the evaluation allocated escapes its verdict.
        unsafe { arena.rewind_to(mark) };
        let passes = verdict?;
        let mut verdicts = self.verdicts.borrow_mut();
        if bit == 1 {
            verdicts.push(0).map_err(|_| arena_full())?;
        }
        if passes {
            verdicts.as_mut_slice().map_err(|_| arena_full())?[word] |= bit;
        }
        self.rows.set(index + 1);
        Ok(passes)
    }
}

/// Splits the `WHERE` conjuncts that call a volatile function or a user
/// routine out of `statement`: the scans apply the rest, and an
/// [`InputFilter`] runs these once per input row.
fn split_call_conditions<'a>(
    statement: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(&'a Select<'a>, Option<&'a Expr<'a>>), SqlError> {
    let Some(predicate) = statement.where_clause else {
        return Ok((statement, None));
    };
    let calls = |expression: &Expr<'_>| {
        expression
            .find_function(&|name, arity| {
                crate::sql::ast::is_volatile_function(name)
                    || storage.has_non_aggregate_routine_candidate(name, arity, txid)
            })
            .is_some()
    };
    if !calls(predicate) {
        return Ok((statement, None));
    }
    let mut conjuncts = [predicate; super::plan::MAX_CONJUNCTS];
    let mut count = 0;
    if !super::plan::flatten_and(predicate, &mut conjuncts, &mut count) {
        conjuncts[0] = predicate;
        count = 1;
    }
    let and = |left: Option<&'a Expr<'a>>, right: &'a Expr<'a>| -> Result<_, SqlError> {
        Ok(Some(match left {
            None => right,
            Some(left) => &*arena
                .alloc(Expr::Binary {
                    source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                    operator: crate::sql::ast::BinaryOp::And,
                    left,
                    right,
                })
                .map_err(|_| arena_full())?,
        }))
    };
    let (mut kept, mut deferred) = (None, None);
    for conjunct in &conjuncts[..count] {
        if calls(conjunct) {
            deferred = and(deferred, conjunct)?;
        } else {
            kept = and(kept, conjunct)?;
        }
    }
    let statement = arena
        .alloc(Select {
            where_clause: kept,
            ..*statement
        })
        .map_err(|_| arena_full())?;
    Ok((statement, deferred))
}

/// The outer-row lookup for a correlated subquery re-evaluated per GROUP:
/// a reference resolves to a grouping key's value for this group (a key
/// collapsed by the current grouping set reads NULL). Any other column of the
/// grouped query is PostgreSQL's ungrouped-column error (42803); a name the
/// grouped query does not define is left to the enclosing queries.
struct GroupRow<'g, 's, 'd, 'a> {
    scope: &'s QueryScope<'d>,
    group_by: &'a [&'a Expr<'a>],
    keys: &'g [Datum<'a>],
    /// This group's aggregate results, which nested queries read for the
    /// aggregates this query owns.
    aggregates: &'g [*const Expr<'a>],
    values: &'g [Datum<'a>],
}

impl<'a> ColumnLookup<'a> for GroupRow<'_, '_, '_, 'a> {
    fn outer_aggregate(&self, call: *const Expr<'_>) -> Option<Datum<'a>> {
        self.aggregates
            .iter()
            .zip(self.values)
            .find_map(|(node, value)| {
                core::ptr::eq(node.cast::<()>(), call.cast()).then_some(*value)
            })
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        for (g, v) in self.group_by.iter().zip(self.keys) {
            if let Expr::Column {
                qualifier: gq,
                name: gn,
            } = g
                && *gn == name
                && (qualifier.is_none() || gq.is_none() || *gq == qualifier)
            {
                return Ok(*v);
            }
        }
        self.scope.find_column(qualifier, name)?;
        Err(crate::sql::error_position::column_reference(
            sql_err!(
                sqlstate::GROUPING_ERROR,
                "subquery uses ungrouped column \"{}{}{}\" from outer query",
                qualifier.unwrap_or(""),
                if qualifier.is_some() { "." } else { "" },
                name
            ),
            qualifier,
            name,
        ))
    }

    // Static types are the grouped query's own: a key keeps its column's type.
    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<crate::sql::types::ColType, SqlError> {
        ScopeSchema(self.scope).resolve_column_type(qualifier, name)
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<crate::sql::types::ColType> {
        ScopeSchema(self.scope).col_type(qualifier, name)
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        ScopeSchema(self.scope).column_type_mod(qualifier, name)
    }

    fn column_type_oid(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        ScopeSchema(self.scope).column_type_oid(qualifier, name)
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> Collation {
        ScopeSchema(self.scope).collation(qualifier, name)
    }

    fn column_user_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::storage::UserTypeName> {
        ScopeSchema(self.scope).column_user_type(qualifier, name)
    }

    fn whole_row_type(&self, table: &str) -> Option<crate::sql::types::ColType> {
        ScopeSchema(self.scope).whole_row_type(table)
    }
}

/// Aggregates and emits the output rows for one grouping set (`group_by[i]`
/// participates when its bit is set; a cleared bit collapses that column to
/// NULL so every row shares one group and the output column reads NULL). Returns
/// the surviving rows (visible columns followed by hidden ORDER BY key columns),
/// unsorted — the caller concatenates the sets and sorts once.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(super) fn groups_for_mask<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    agg_nodes: &[(*const Expr<'a>, &'a Expr<'a>)],
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    scan_where: Option<&'a Expr<'a>>,
    correlated: &'a [&'a Expr<'a>],
    filter: &InputFilter<'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
    mask: GroupingSet<'a>,
    group_collations: &[Collation],
    row_count: usize,
    agg_ptrs: &'a [*const Expr<'a>],
    order_exprs: &[Option<super::ResolvedSortKey<'a>>],
    width: usize,
    n_order: usize,
    pax_demand: super::PaxReadDemand,
    group_bound: Option<usize>,
    ordered_bound: Option<(usize, bool)>,
    planned: &PlannedJoin<'a>,
) -> Result<(&'a [&'a [u8]], bool), SqlError> {
    let n_keys = statement.group_by.len();
    let aggregate = instrument::node(instrument::Role::Aggregate);
    // A `GroupAggregate` reads its input from a sort by the grouping keys,
    // which this pass's key sort is.
    let input_sort = instrument::node(instrument::Role::GroupSort);
    let input_sort_loop = input_sort.start();
    // A sorted grouping under a limit stops reading its input at the first
    // row of the group after the last one the limit takes, so the plan's
    // scans are counted by a pass reading only those rows; so are a
    // grouping's without aggregates, which need no aggregate pass.
    let sorted_grouping =
        n_keys > 0 && aggregate.measured() && aggregate.hash_agg_sizing().is_none();
    let measure_pass = (sorted_grouping && group_bound.is_some() && !input_sort.measured())
        || (agg_nodes.is_empty() && instrument::active());

    // Pass 2: encode group keys per row (columns outside this set → NULL),
    // sort them, and compute group assignments. When durable object storage
    // is attached, the sort runs through the provider-neutral run stack so
    // the per-row key encodings never touch the work arena.
    let empty: &[u8] = &[];
    let group_of: &mut [u32] = arena
        .alloc_slice_with(row_count, |_| 0u32)
        .map_err(|_| arena_full())?;
    let (n_groups, rep_keys): (usize, &[&[u8]]) = if storage.spill_attached() && n_keys > 0 {
        let mut sorter = storage.external_sorter()?;
        sorter.reset();
        // PostgreSQL sorts the grouping columns and the columns the
        // aggregates read (see the in-memory path); the rows carry them
        // between the keys and the input position.
        let input_columns =
            if input_sort.measured() && !grouping_sort_is_keys(statement, agg_nodes, mask) {
                grouping_input_columns(statement, agg_nodes)?
            } else {
                None
            };
        let sorted_width = n_keys + input_columns.as_ref().map_or(0, |columns| columns.len);
        if input_sort.measured() {
            let columns: [usize; GROUPING_INPUT_WIDTH] = core::array::from_fn(|column| column);
            sorter.size_as_postgres(
                instrument::SortTuples::new(Some(&columns[..sorted_width]), 0, false)?,
                None,
                txid,
            );
        }
        // Equal keys keep input order, so each group reports its first input
        // row's key, as PostgreSQL's hashed grouping does.
        let input_position =
            |row: &[u8]| match crate::sql::exec::decode_projected_pub(row, sorted_width) {
                Datum::Int4(position) => position,
                _ => 0,
            };
        let mut compare = |a: &[u8], b: &[u8]| {
            compare_group_rows(storage, txid, group_collations, a, b)
                .map(|ordering| ordering.then_with(|| input_position(a).cmp(&input_position(b))))
        };
        let mut at = 0u32;
        // Keying the rows is not one of the plan's scans; the update pass is.
        let _keying = instrument::suspend();
        filter.start_pass();
        super::join_exec::scan_statement_source(
            statement,
            true,
            storage,
            scope,
            from,
            txid,
            scan_where,
            arena,
            params,
            hooks,
            outer,
            pax_demand,
            planned,
            &mut |row| {
                if !filter.passes(arena, params, hooks, row, outer)? {
                    return Ok(true);
                }
                let _row_binding = super::subquery::bind_correlated_row(
                    hooks.subs.expect("outer subqueries prepared"),
                    row,
                    outer,
                );
                let row_hooks: &EvalHooks = hooks;
                // Outer references, such as an enclosing query's aggregate,
                // read the caller's row.
                let row = &super::scan::Chained { inner: row, outer };
                let mut key_vals = [Datum::Null; crate::sql::parser::MAX_GROUP_TERMS];
                for (k, g) in statement.group_by.iter().enumerate() {
                    if mask.contains(k) {
                        key_vals[k] = eval_full(g, arena, params, row, row_hooks)?;
                    }
                }
                for v in key_vals[..n_keys].iter_mut() {
                    *v = crate::sql::eval::group_key_view(*v);
                }
                for (value, &collation) in key_vals[..n_keys].iter().zip(group_collations) {
                    storage.validate_text_collation(collation, value)?;
                }
                let mut inputs = [Datum::Null; MAX_INPUT_COLUMNS];
                if let Some(columns) = &input_columns {
                    for (value, column) in inputs.iter_mut().zip(columns.columns()) {
                        *value = eval_full(column, arena, params, row, row_hooks)?;
                    }
                }
                let row_idx = at;
                storage
                    .with_block_store(|blocks| {
                        sorter.push_projected_by(
                            storage,
                            blocks,
                            sorted_width + 1,
                            |i| {
                                let value = if i < n_keys {
                                    key_vals[i]
                                } else if i < sorted_width {
                                    inputs[i - n_keys]
                                } else {
                                    Datum::Int4(row_idx as i32)
                                };
                                Ok(value)
                            },
                            &mut compare,
                        )
                    })
                    .expect("spill-attached block store")?;
                at += 1;
                Ok(true)
            },
        )?;
        let run = storage
            .with_block_store(|blocks| sorter.finish(blocks, &mut compare))
            .expect("spill-attached block store")?;
        if let Some(space) = sorter.space() {
            input_sort.sorted(space);
        }
        drop(sorter);
        let rep_keys_buf = arena
            .alloc_slice_with(row_count, |_| empty)
            .map_err(|_| arena_full())?;
        let mut ng = 0usize;
        if let Some(run) = run {
            let mut reader = storage.external_run_reader()?;
            storage
                .with_block_store(|blocks| reader.start(blocks, run))
                .expect("spill-attached block store")?;
            while let Some(context) = reader.context() {
                let Datum::Int4(row_index) =
                    crate::sql::exec::decode_projected_pub(context.row, sorted_width)
                else {
                    unreachable!("grouping runs end with the input row position")
                };
                let row_index = row_index as u32 as usize;
                let is_new = match context.previous {
                    None => true,
                    Some(prev) => {
                        !compare_group_rows(storage, txid, group_collations, prev, context.row)?
                            .is_eq()
                    }
                };
                if is_new {
                    let key_len = crate::sql::exec::projected_prefix_len(context.row, n_keys);
                    rep_keys_buf[ng] = arena
                        .alloc_slice_copy(&context.row[..2 + key_len])
                        .map_err(|_| arena_full())?;
                    ng += 1;
                }
                group_of[row_index] = (ng - 1) as u32;
                storage
                    .with_block_store(|blocks| reader.advance(blocks))
                    .expect("spill-attached block store")?;
            }
        }
        (ng, &rep_keys_buf[..ng])
    } else {
        let key_rows = if n_keys == 0 { 0 } else { row_count };
        let keys: &mut [(&[u8], u32)] = arena
            .alloc_slice_with(key_rows, |_| (empty, 0u32))
            .map_err(|_| arena_full())?;
        // PostgreSQL's sort below a `GroupAggregate` holds the grouping
        // keys, then each column the aggregates read
        // (`make_group_input_target`); those rows size the sort.
        let input_columns = if n_keys > 0
            && input_sort.measured()
            && !grouping_sort_is_keys(statement, agg_nodes, mask)
        {
            grouping_input_columns(statement, agg_nodes)?
        } else {
            None
        };
        let sort_rows: &mut [&[u8]] = arena
            .alloc_slice_with(if input_columns.is_some() { key_rows } else { 0 }, |_| {
                empty
            })
            .map_err(|_| arena_full())?;
        if n_keys > 0 {
            let mut at = 0usize;
            // Keying the rows is not one of the plan's scans; the update
            // pass is.
            let _keying = instrument::suspend();
            filter.start_pass();
            super::join_exec::scan_statement_source(
                statement,
                false,
                storage,
                scope,
                from,
                txid,
                scan_where,
                arena,
                params,
                hooks,
                outer,
                pax_demand,
                planned,
                &mut |row| {
                    if !filter.passes(arena, params, hooks, row, outer)? {
                        return Ok(true);
                    }
                    let _row_binding = super::subquery::bind_correlated_row(
                        hooks.subs.expect("outer subqueries prepared"),
                        row,
                        outer,
                    );
                    let row_hooks: &EvalHooks = hooks;
                    // Outer references, such as PL/pgSQL variables, read
                    // the caller's row.
                    let row = &super::scan::Chained { inner: row, outer };
                    let mut key_vals = [Datum::Null; crate::sql::parser::MAX_GROUP_TERMS];
                    for (k, g) in statement.group_by.iter().enumerate() {
                        if mask.contains(k) {
                            key_vals[k] = eval_full(g, arena, params, row, row_hooks)?;
                        }
                    }
                    for v in key_vals[..n_keys].iter_mut() {
                        *v = crate::sql::eval::group_key_view(*v);
                    }
                    for (value, &collation) in key_vals[..n_keys].iter().zip(group_collations) {
                        storage.validate_text_collation(collation, value)?;
                    }
                    keys[at].0 =
                        crate::sql::exec::encode_projected_pub(&key_vals[..n_keys], arena)?;
                    keys[at].1 = at as u32;
                    if let Some(columns) = &input_columns {
                        let mut values = [Datum::Null; GROUPING_INPUT_WIDTH];
                        values[..n_keys].copy_from_slice(&key_vals[..n_keys]);
                        for (value, column) in values[n_keys..].iter_mut().zip(columns.columns()) {
                            *value = eval_full(column, arena, params, row, row_hooks)?;
                        }
                        sort_rows[at] = crate::sql::exec::encode_projected_pub(
                            &values[..n_keys + columns.len],
                            arena,
                        )?;
                    }
                    at += 1;
                    Ok(true)
                },
            )?;
        }
        // The input position breaks ties, so each group's representative
        // value is its first input row, as PostgreSQL's hashed grouping keeps.
        crate::util::try_sort_unstable_by(keys, |left, right| {
            Ok(
                compare_group_rows(storage, txid, group_collations, left.0, right.0)?
                    .then(left.1.cmp(&right.1)),
            )
        })?;
        if n_keys > 0 && input_sort.measured() {
            // PostgreSQL sorts the rows its scan returns: the grouping
            // columns, and the aggregates' input columns, which pos3ql's
            // key rows do not hold.
            // The rows in arrival order: the keys alone, or with the
            // aggregates' input columns.
            let rows: &[&[u8]] = if input_columns.is_some() {
                sort_rows
            } else {
                arena
                    .alloc_slice_with(keys.len(), |at| keys[at].0)
                    .map_err(|_| arena_full())?
            };
            input_sort.sorted(instrument::SortSpace::postgres(
                super::postgres_memory::SizeSource { storage, txid },
                rows,
                None,
                false,
                false,
            )?);
        }
        let ng = {
            let mut g = 0usize;
            for i in 0..keys.len() {
                if i == 0
                    || !compare_group_rows(
                        storage,
                        txid,
                        group_collations,
                        keys[i].0,
                        keys[i - 1].0,
                    )?
                    .is_eq()
                {
                    g += 1;
                }
            }
            if keys.is_empty() && mask.is_empty() {
                1
            } else {
                g
            }
        };
        let rep_keys_buf = arena
            .alloc_slice_with(ng, |_| empty)
            .map_err(|_| arena_full())?;
        {
            let mut g = 0usize;
            for i in 0..keys.len() {
                let new_group = i == 0
                    || !compare_group_rows(
                        storage,
                        txid,
                        group_collations,
                        keys[i].0,
                        keys[i - 1].0,
                    )?
                    .is_eq();
                if new_group && i > 0 {
                    g += 1;
                }
                group_of[keys[i].1 as usize] = g as u32;
                if new_group {
                    rep_keys_buf[g] = keys[i].0;
                }
            }
        }
        (ng, &rep_keys_buf[..ng])
    };
    // Correlated subquery nodes appearing in the select list, HAVING, or the
    // ORDER BY keys re-evaluate per group (their outer references resolve to
    // the group's keys); the rest were WHERE-level and already applied.
    // HAVING runs first: a group it rejects never evaluates the subqueries of
    // the output or ORDER BY, as in PostgreSQL.
    let mut having_correlated = ArenaList::new(arena);
    let mut output_correlated = ArenaList::new(arena);
    for &node in correlated {
        let pointer = node as *const Expr;
        // One inside an aggregate's input runs per input row, while folding.
        if agg_nodes
            .iter()
            .any(|(_, aggregate)| expr_contains_node(aggregate, pointer))
        {
            continue;
        }
        if statement
            .having
            .is_some_and(|h| expr_contains_node(h, pointer))
        {
            having_correlated.push(node).map_err(|_| arena_full())?;
        } else if statement.items.iter().any(|item| {
            matches!(item, SelectItem::Expr { expression, .. }
                if expr_contains_node(expression, pointer))
        }) || order_exprs
            .iter()
            .take(n_order)
            .any(|oe| oe.is_some_and(|o| expr_contains_node(o.expression, pointer)))
        {
            output_correlated.push(node).map_err(|_| arena_full())?;
        }
    }
    let having_correlated = having_correlated.as_slice();
    let output_correlated = output_correlated.as_slice();

    let n_aggs = agg_nodes.len();
    // Aggregate arguments type their subqueries through the catalog.
    let scope_columns = super::CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    let outer_columns = super::aggregate_outer_columns(Some(scope), outer, storage, txid, arena);
    let aggregate_columns: &dyn crate::sql::exec::ColTypeResolver = match &outer_columns {
        Some(columns) => columns,
        None => &scope_columns,
    };
    let states: &mut [AggState] = arena
        .alloc_slice_with(n_groups * n_aggs.max(1), |_| AggState::default())
        .map_err(|_| arena_full())?;
    // Each aggregate initializes once; other groups copy the fresh state.
    for g in 0..n_groups {
        for (i, (_, node)) in agg_nodes.iter().enumerate() {
            if g == 0 {
                states[i].init(node, storage, txid, aggregate_columns, arena)?;
            } else {
                states[g * n_aggs.max(1) + i] = states[i].fresh_copy(arena)?;
            }
        }
    }
    // A hash aggregate's memory follows what its transition functions
    // allocate per input row, which the aggregate pass replays.
    let mut transition_model = match modelled_transitions(
        statement,
        agg_nodes,
        storage,
        txid,
        aggregate_columns,
        arena,
    )? {
        Some(modelled) if n_keys > 0 => Some(super::transition_memory::TransitionModel::new(
            arena, modelled, n_groups, row_count,
        )?),
        _ => None,
    };
    let partial_execution = storage.spill_attached()
        && states[..n_groups * n_aggs]
            .iter()
            .any(AggState::supports_partial);
    let partial_states: &mut [AggState] = arena
        .alloc_slice_with(
            if partial_execution {
                n_groups * n_aggs.max(1)
            } else {
                0
            },
            |_| AggState::default(),
        )
        .map_err(|_| arena_full())?;
    if partial_execution {
        for g in 0..n_groups {
            for i in 0..n_aggs {
                partial_states[g * n_aggs.max(1) + i] = states[i].fresh_copy(arena)?;
            }
        }
    }
    if n_aggs > 0 {
        let mut at = 0usize;
        let mut partial_rows = 0usize;
        // Every group's states share the first group's kinds; without a
        // group no row folds.
        let recycling_safe = agg_nodes.iter().enumerate().all(|(i, (_, node))| {
            states
                .get(i)
                .is_none_or(|state| state.recycling_safe_for(node, aggregate_columns))
        });
        // Otherwise, states whose running values `hold` copies out after each
        // row, and whose buffers live in the persistent tail, let the scan
        // reclaim that row's allocations too.
        let hold_values = !recycling_safe
            && !partial_execution
            && agg_nodes.iter().enumerate().all(|(i, (_, node))| {
                states
                    .get(i)
                    .is_none_or(|state| state.holds_values_only(node))
            });
        let held: &mut [super::aggregate::HeldValues] = arena
            .alloc_slice_with(if hold_values { n_groups * n_aggs } else { 0 }, |_| {
                super::aggregate::HeldValues::default()
            })
            .map_err(|_| arena_full())?;
        for (state, held) in states.iter_mut().zip(held.iter_mut()) {
            state.keep_buffers_in(arena);
            state.hold(held, arena, arena)?;
        }
        let mut visit = |row: &JoinRow<'_, 'a, '_>| {
            if !filter.passes(arena, params, hooks, row, outer)? {
                return Ok(true);
            }
            // Correlated subqueries inside aggregate arguments re-evaluate
            // against each input row.
            let _row_binding = super::subquery::bind_correlated_row(
                hooks.subs.expect("outer subqueries prepared"),
                row,
                outer,
            );
            let row_hooks: &EvalHooks = hooks;
            let g = if n_keys == 0 {
                0
            } else {
                *group_of.get(at).ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "group input changed between execution passes"
                    )
                })? as usize
            };
            let row = &super::scan::Chained { inner: row, outer };
            for (i, (_, node)) in agg_nodes.iter().enumerate() {
                let index = g * n_aggs + i;
                if partial_execution && states[index].supports_partial() {
                    partial_states[index].update(node, arena, params, row, row_hooks)?;
                } else if hold_values {
                    states[index].restore_held(&held[index], arena)?;
                    states[index].update(node, arena, params, row, row_hooks)?;
                    states[index].hold(&mut held[index], arena, arena)?;
                } else {
                    states[index].update(node, arena, params, row, row_hooks)?;
                }
            }
            if let Some(model) = transition_model.as_mut() {
                model.row(g, |i| {
                    let index = g * n_aggs + i;
                    Ok(if partial_execution && states[index].supports_partial() {
                        partial_states[index].observed()
                    } else {
                        states[index].observed()
                    })
                })?;
            }
            at += 1;
            partial_rows += 1;
            if partial_execution && partial_rows == 256 {
                for g in 0..n_groups {
                    for (i, (_, node)) in agg_nodes.iter().enumerate() {
                        let index = g * n_aggs + i;
                        if !states[index].supports_partial() {
                            continue;
                        }
                        states[index].combine_partial(
                            &partial_states[index],
                            arena,
                            row_hooks.catalog,
                        )?;
                        partial_states[index] = AggState::default();
                        partial_states[index].init(
                            node,
                            storage,
                            txid,
                            aggregate_columns,
                            arena,
                        )?;
                    }
                }
                partial_rows = 0;
            }
            Ok(true)
        };
        // A plain aggregate's join PostgreSQL's join search plans runs that
        // plan.
        let _measured_later = measure_pass.then(instrument::suspend);
        filter.start_pass();
        super::join_exec::scan_statement_source(
            statement,
            recycling_safe || hold_values,
            storage,
            scope,
            from,
            txid,
            scan_where,
            arena,
            params,
            hooks,
            outer,
            pax_demand,
            planned,
            &mut visit,
        )?;
        if recycling_safe || hold_values {
            for (state, held) in states.iter_mut().zip(held.iter()) {
                state.restore_held(held, arena)?;
            }
        }
        if partial_execution && partial_rows > 0 {
            for g in 0..n_groups {
                for i in 0..n_aggs {
                    let index = g * n_aggs + i;
                    if states[index].supports_partial() {
                        states[index].combine_partial(
                            &partial_states[index],
                            arena,
                            hooks.catalog,
                        )?;
                    }
                }
            }
        }
    }

    drop(input_sort_loop);
    let transitions = transition_model.as_ref().map(|model| model.log());
    if n_keys > 0
        && let Some(sizing) = aggregate.hash_agg_sizing()
    {
        let mut columns = [0usize; crate::sql::parser::MAX_GROUP_TERMS];
        let mut count = 0;
        for key in (0..n_keys).filter(|&key| mask.contains(key)) {
            columns[count] = key;
            count += 1;
        }
        record_hash_agg_memory(
            aggregate,
            sizing,
            &group_of[..row_count],
            rep_keys,
            &columns[..count],
            transitions,
            storage,
            txid,
            arena,
        )?;
    }
    let empty_group: &[&[u8]] = &[];
    let per_group: &mut [&[&[u8]]] = arena
        .alloc_slice_with(n_groups, |_| empty_group)
        .map_err(|_| arena_full())?;
    // The groups in the order the plan returns them; a limit directly
    // above takes the first ones, and PostgreSQL never finishes, filters
    // or projects the others.
    let one_table = one_plain_table(storage, scope, txid);
    let order = match outer {
        None if statement.grouping_sets.is_empty() => {
            match modeled_group_order(
                storage,
                scope,
                txid,
                statement,
                params,
                arena,
                planned,
                group_of,
                rep_keys,
                group_collations,
                transitions,
            )? {
                Some(order) => Some(order),
                None => hashed_table_group_order(
                    storage,
                    scope,
                    from,
                    txid,
                    statement,
                    arena,
                    group_of,
                    rep_keys,
                    transitions,
                )?,
            }
        }
        _ => None,
    };
    let mut output_count = 0usize;
    let mut consumed = 0usize;
    // The groups `HAVING` removed, counted once the groups the plan reads are
    // known.
    let removed = arena
        .alloc_slice_with(n_groups, |_| false)
        .map_err(|_| arena_full())?;
    for at in 0..n_groups {
        if group_bound.is_some_and(|bound| output_count >= bound) {
            break;
        }
        consumed = at + 1;
        let g = order.map_or(at, |order| order[at] as usize);
        let mut key_vals = [Datum::Null; crate::sql::parser::MAX_GROUP_TERMS];
        for (k, slot) in key_vals.iter_mut().enumerate().take(n_keys) {
            *slot = crate::sql::exec::decode_projected_col_record(rep_keys[g], k, arena)?;
        }
        let agg_vals: &mut [Datum] = arena
            .alloc_slice_with(n_aggs, |_| Datum::Null)
            .map_err(|_| arena_full())?;
        let direct_hooks = EvalHooks {
            group: Some((statement.group_by, &key_vals[..n_keys], mask)),
            ..*hooks
        };
        for (i, (_, node)) in agg_nodes.iter().enumerate() {
            let state = &mut states[g * n_aggs.max(1) + i];
            state.initialize_direct_inputs(
                node,
                arena,
                params,
                &super::scan::Chained {
                    inner: &ScopeSchema(scope),
                    outer,
                },
                &direct_hooks,
            )?;
            agg_vals[i] = state.finish(arena, hooks.catalog)?;
        }
        let group_row = GroupRow {
            scope,
            group_by: statement.group_by,
            keys: &key_vals[..n_keys],
            aggregates: agg_ptrs,
            values: &agg_vals[..n_aggs],
        };
        let base_hooks = EvalHooks {
            group: Some((statement.group_by, &key_vals[..n_keys], mask)),
            aggs: Some((agg_ptrs, &agg_vals[..n_aggs])),
            subs: hooks.subs,
            subquery_executor: hooks.subquery_executor,
            // Carry the catalog so a grouped projection resolves catalog-backed
            // output (e.g. `pg_typeof` of an enum group key names the enum type).
            windows: None,
            catalog: hooks.catalog,
            srf_index: None,
            project_sets: None,
            sequences: hooks.sequences,
            merge_action: hooks.merge_action,
        };
        let own = ScopeSchema(scope);
        let schema = super::Chained { inner: &own, outer };
        if let Some(h) = statement.having {
            let _having_subs_binding = super::subquery::bind_correlated_row(
                hooks.subs.expect("outer subqueries prepared"),
                &group_row,
                outer,
            );
            let having_hooks = if having_correlated.is_empty() {
                base_hooks
            } else {
                EvalHooks {
                    subs: hooks.subs,
                    ..base_hooks
                }
            };
            match eval_full(h, arena, params, &schema, &having_hooks)? {
                Datum::Bool(true) => {}
                Datum::Bool(false) | Datum::Null => {
                    removed[g] = true;
                    continue;
                }
                _ => {
                    return Err(sql_err!(
                        sqlstate::DATATYPE_MISMATCH,
                        "argument of HAVING must be type boolean"
                    ));
                }
            }
        }
        let _merged_subs_binding = super::subquery::bind_correlated_row(
            hooks.subs.expect("outer subqueries prepared"),
            &group_row,
            outer,
        );
        let group_hooks = if output_correlated.is_empty() {
            base_hooks
        } else {
            EvalHooks {
                subs: hooks.subs,
                ..base_hooks
            }
        };
        let project_set = super::srf::prepare_project_set(
            statement.items,
            storage,
            txid,
            arena,
            params,
            &schema,
            &group_hooks,
        )?;
        let group_rows = arena
            .alloc_slice_with(project_set.count, |_| empty)
            .map_err(|_| arena_full())?;
        // The last call finds every set done: it evaluates the other outputs
        // and returns no row.
        for call in 1..=project_set.calls() {
            let project_hooks = EvalHooks {
                srf_index: Some(call),
                project_sets: Some(project_set.values),
                ..group_hooks
            };
            let mut full = [Datum::Null; MAX_PROJ];
            for (n, item) in statement.items.iter().enumerate() {
                let SelectItem::Expr { expression, .. } = item else {
                    unreachable!()
                };
                full[n] = eval_full(expression, arena, params, &schema, &project_hooks)?;
            }
            if !project_set.returns_row(call) {
                break;
            }
            for (k, oe) in order_exprs.iter().take(n_order).enumerate() {
                let value = oe.expect("resolved").value(
                    &full[..width],
                    &full[width..width + k],
                    |expression| eval_full(expression, arena, params, &schema, &project_hooks),
                )?;
                full[width + k] = value;
            }
            group_rows[call - 1] =
                crate::sql::exec::encode_projected_pub(&full[..width + n_order], arena)?;
        }
        per_group[g] = group_rows;
        output_count = output_count.checked_add(group_rows.len()).ok_or_else(|| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "grouped set-returning result is too large"
            )
        })?;
    }
    // Once the limit has its rows, a `GroupAggregate` has read its last
    // group's rows and the first row of the next one, a `Group` (no
    // aggregates) only its last group's first row; a hashed grouping read
    // every row.
    // A limit over an `ORDER BY` the sorted grouping's key order already
    // satisfies (`descending` reads the groups from the last) stops it too,
    // at the group of its last row that passes `HAVING`: the plan has no
    // sort above the grouping.
    let mut descending = false;
    let (stopped, counted) = match (group_bound, ordered_bound) {
        (Some(bound), _) => (output_count >= bound, consumed),
        (None, Some((bound, reversed))) if order.is_none() => {
            descending = reversed;
            let mut passed = 0usize;
            let mut counted = n_groups;
            for step in 0..n_groups {
                let group = if reversed { n_groups - 1 - step } else { step };
                if !per_group[group].is_empty() {
                    passed += 1;
                }
                if passed == bound {
                    counted = step + 1;
                    break;
                }
            }
            (counted < n_groups, counted)
        }
        _ => (false, consumed),
    };
    // A plan stopped by its limit filtered only the groups it read.
    let read_groups = |step: usize| {
        if descending {
            n_groups - 1 - step
        } else {
            step
        }
    };
    let filtered = if ordered_bound.is_some() && group_bound.is_none() && order.is_none() {
        (0..counted)
            .filter(|&step| removed[read_groups(step)])
            .count()
    } else {
        removed.iter().filter(|&&removed| removed).count()
    };
    aggregate.add_filtered(filtered as u64);
    let whole_groups = if agg_nodes.is_empty() {
        counted.saturating_sub(1)
    } else {
        counted
    };
    let rows_read = if n_keys == 0 || !sorted_grouping || !stopped || whole_groups == n_groups {
        row_count
    } else {
        let taken = arena
            .alloc_slice_with(n_groups, |_| false)
            .map_err(|_| arena_full())?;
        for at in 0..whole_groups {
            let position = if descending { n_groups - 1 - at } else { at };
            taken[order.map_or(position, |order| order[at] as usize)] = true;
        }
        group_of[..row_count]
            .iter()
            .filter(|&&group| taken[group as usize])
            .count()
            + 1
    };
    if n_keys > 0 {
        input_sort.rows(rows_read as u64);
    }
    if measure_pass {
        // Below a sort the scans return every row.
        let wanted = if input_sort.measured() {
            row_count
        } else {
            rows_read
        };
        let mut read = 0usize;
        if wanted > 0 {
            filter.start_pass();
            super::join_exec::scan_statement_source(
                statement,
                true,
                storage,
                scope,
                from,
                txid,
                scan_where,
                arena,
                params,
                hooks,
                outer,
                pax_demand,
                planned,
                &mut |row| {
                    if !filter.passes(arena, params, hooks, row, outer)? {
                        return Ok(true);
                    }
                    read += 1;
                    Ok(read < wanted)
                },
            )?;
        }
    }
    let out_rows = arena
        .alloc_slice_with(output_count, |_| empty)
        .map_err(|_| arena_full())?;
    let mut output = 0usize;
    for at in 0..consumed {
        let rows = per_group[order.map_or(at, |order| order[at] as usize)];
        out_rows[output..output + rows.len()].copy_from_slice(rows);
        output += rows.len();
    }
    // Whether the groups come in the hash table order PostgreSQL's plan
    // returns them in, rather than in key order.
    Ok((out_rows, one_table && order.is_some()))
}

/// Each group's table hash: its keys' hashes, each earlier one rotated left
/// a bit, a null key hashing to zero (`ExecBuildHash32FromAttrs`), then
/// `murmurhash32` (`TupleHashTableHash`). `positions` are the key columns
/// of `keys` in hashing order. `None` when a key's type has no ported hash
/// function.
fn group_hashes<'a>(
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    keys: &[&[u8]],
    positions: &[usize],
) -> Result<Option<&'a [u32]>, SqlError> {
    let hashes = arena
        .alloc_slice_with(keys.len(), |_| 0u32)
        .map_err(|_| arena_full())?;
    for (hash, key) in hashes.iter_mut().zip(keys) {
        let mut combined = 0u32;
        for &position in positions {
            combined = combined.rotate_left(1);
            let value = crate::sql::exec::decode_projected_col_record(key, position, arena)?;
            if !matches!(value, Datum::Null) {
                let Some(hashed) = super::join_exec::key_hash(&value, storage, txid, arena)? else {
                    return Ok(None);
                };
                combined ^= hashed;
            }
        }
        *hash = super::simplehash::murmur32(combined);
    }
    Ok(Some(hashes))
}

/// The transition states of `statement`'s aggregates (`agg_nodes`) whose
/// memory a hash aggregate's model replays from their input, in the order
/// PostgreSQL numbers them (its target list, then `HAVING`); `None` when no
/// state allocates as its input arrives, or one's memory is not modelled.
pub(super) fn modelled_transitions<'a>(
    statement: &'a Select<'a>,
    agg_nodes: &[(*const Expr<'a>, &'a Expr<'a>)],
    storage: &Storage,
    txid: u32,
    columns: &dyn crate::sql::exec::ColTypeResolver,
    arena: &'a Arena,
) -> Result<Option<&'a [super::transition_memory::ModelledState]>, SqlError> {
    use super::transition_memory::ModelledState;
    if agg_nodes.is_empty() {
        return Ok(None);
    }
    let mut expressions = ArenaList::new(arena);
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } = item {
            expressions.push(*expression).map_err(|_| arena_full())?;
        }
    }
    for order in statement.order_by {
        expressions
            .push(order.expression)
            .map_err(|_| arena_full())?;
    }
    if let Some(having) = statement.having {
        expressions.push(having).map_err(|_| arena_full())?;
    }
    let Some((costs, transitions)) = super::index_paths::aggregate::aggregate_transitions(
        expressions.as_slice(),
        storage,
        txid,
        columns,
        arena,
    )?
    else {
        return Ok(None);
    };
    if !costs.input_driven || costs.unsized_states {
        return Ok(None);
    }
    let mut states = ArenaList::new(arena);
    for transition in transitions {
        let Some(memory) = transition.memory else {
            return Ok(None);
        };
        let aggregate = agg_nodes
            .iter()
            .position(|&(node, _)| core::ptr::eq(node, transition.call))
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "an aggregate's transition state has no aggregate to feed it"
                )
            })?;
        let argument = match transition.call {
            Expr::Call { args, .. } => args.first().copied(),
            _ => None,
        };
        let input_type = match argument {
            Some(argument) => {
                crate::sql::exec::infer_routine_argument_oid(argument, columns).unwrap_or(0)
            }
            None => 0,
        };
        states
            .push(ModelledState {
                memory,
                aggregate,
                input_type,
                computed: !matches!(argument, Some(Expr::Column { .. })),
            })
            .map_err(|_| arena_full())?;
    }
    Ok(Some(states.as_slice()))
}

/// Puts `order` (each group's index) in the order a `HashAggregate` sized
/// by `sizing` returns the groups: inserted in the order their first row
/// arrives, spilling as PostgreSQL's does. `group_of` gives each input
/// row's group and `keys` each group's key row, whose `positions` are its
/// key columns in hashing order; `transitions` the steps each row's
/// transition functions took. Returns what `EXPLAIN ANALYZE` reports, or
/// `None` when a key's type has no ported hash function.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(super) fn hashed_order(
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    group_of: &[u32],
    keys: &[&[u8]],
    positions: &[usize],
    sizing: super::postgres_memory::HashAggSizing,
    transitions: Option<super::transition_memory::TransitionLog<'_>>,
    order: &mut [u32],
) -> Result<Option<super::hashagg::HashAggFigures>, SqlError> {
    let Some(hashes) = group_hashes(storage, txid, arena, keys, positions)? else {
        return Ok(None);
    };
    let entry_lens = arena
        .alloc_slice_with(keys.len(), |_| 0usize)
        .map_err(|_| arena_full())?;
    // A composite value's fields are sized through the catalog.
    let catalog = super::storage_catalog(storage, arena, txid);
    let value_sizing = super::postgres_memory::Sizing {
        catalog: Some(&catalog),
        scratch: arena,
    };
    for (length, key) in entry_lens.iter_mut().zip(keys) {
        *length =
            super::postgres_memory::projected_tuple_len(Some(&value_sizing), key, Some(positions));
    }
    super::hashagg::hashed_group_order(
        storage.plan_build(),
        sizing,
        group_of,
        hashes,
        entry_lens,
        None,
        transitions,
        order,
    )
    .map(Some)
}

/// Whether the hash order of `hashed`'s key types is known: `false` when
/// PostgreSQL sorts the rows to group them (a key type without a hash
/// operator class), an error when a type's hash function is not ported.
pub(super) fn hash_order_supported(
    hashed: &crate::sql::explain::HashedGrouping<'_>,
    storage: &Storage,
    txid: u32,
) -> Result<bool, ColType> {
    for &ctype in &hashed.types[..hashed.len] {
        if !key_type_hash_order(ctype, storage, txid)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// [`hash_order_supported`] for one key type. A named composite hashes
/// with `hash_record` when every field type has a hash function, and
/// sorts when one has none (the type cache's field hashing flag); an
/// array of one hashes as its element type does (`hash_array`).
pub(super) fn key_type_hash_order(
    ctype: ColType,
    storage: &Storage,
    txid: u32,
) -> Result<bool, ColType> {
    if let ColType::Composite(creation) = ctype {
        let mut fields = [ColType::Bool; MAX_PROJ];
        let mut count = 0usize;
        let mut overflow = false;
        crate::sql::exec::visit_catalog_composite_fields(
            storage,
            txid,
            creation,
            &mut |_, meta| {
                if count < fields.len() {
                    fields[count] = meta.ctype;
                    count += 1;
                } else {
                    overflow = true;
                }
            },
        )
        .filter(|_| !overflow)
        .ok_or(ctype)?;
        for &field in &fields[..count] {
            if !key_type_hash_order(field, storage, txid)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    if let ColType::Array(element) = ctype
        && let element @ ColType::Composite(_) = element.to_coltype()
    {
        return key_type_hash_order(element, storage, txid);
    }
    if super::join_exec::key_type_sorts_only(ctype) {
        return Ok(false);
    }
    if !super::join_exec::key_type_hashable(ctype) {
        return Err(ctype);
    }
    Ok(true)
}

std::thread_local! {
    /// The select list of the statement a consumer reads as a set (an `IN`,
    /// `ANY` or `ALL` subquery's rows), whose groups' order no one observes.
    static UNOBSERVED_ORDER: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// Runs `run` with the row order of `statement`'s grouping unobserved: its
/// consumer reads the rows as a set.
pub(super) fn with_unobserved_order<R>(statement: &Select<'_>, run: impl FnOnce() -> R) -> R {
    let held = UNOBSERVED_ORDER.with(|cell| cell.replace(statement.items.as_ptr() as usize));
    let result = run();
    UNOBSERVED_ORDER.with(|cell| cell.set(held));
    result
}

/// Whether no one observes the order of `statement`'s groups: its consumer
/// reads its rows as a set, and no `LIMIT` or `OFFSET` picks among them.
fn order_unobserved(statement: &Select<'_>) -> bool {
    statement.limit.is_none()
        && statement.offset.is_none()
        && !statement.items.is_empty()
        && UNOBSERVED_ORDER.with(|cell| cell.get()) == statement.items.as_ptr() as usize
}

/// Whether the statement reading a derived table can tell the order of the
/// rows the derived table's query returns.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RowOrder {
    Observed,
    /// The reader's own `ORDER BY` or aggregation fixes its output whatever
    /// order the rows arrive in.
    Unobserved,
}

/// Whether two equal values of type `ctype` (under `collation`) always
/// print alike, so rows equal on such columns are indistinguishable.
/// `numeric`, floats, `interval`, `jsonb` and `bpchar` have equal values
/// that print differently (`1.0` and `1.00`, `-0` and `0`, `1 day` and
/// `24:00:00`); a catalog collation may be nondeterministic.
pub(super) fn equal_values_print_alike(ctype: ColType, collation: Collation) -> bool {
    match ctype {
        ColType::Int2
        | ColType::Int4
        | ColType::Int8
        | ColType::Oid
        | ColType::Bool
        | ColType::Char
        | ColType::Bytea
        | ColType::Uuid
        | ColType::Date
        | ColType::Timestamp
        | ColType::Timestamptz
        | ColType::Time
        | ColType::Timetz
        | ColType::Money
        | ColType::PgLsn
        | ColType::Macaddr
        | ColType::Macaddr8
        | ColType::Enum(_) => true,
        ColType::Text | ColType::Varchar | ColType::Name => {
            !matches!(collation, Collation::Catalog(_))
        }
        ColType::Array(element) => equal_values_print_alike(element.to_coltype(), collation),
        _ => false,
    }
}

/// How `consumer`, whose only FROM item is the derived table `alias` with
/// output `columns`, can observe the order of that table's rows. They are
/// unobserved when the consumer's output is the derived table's columns
/// and its `ORDER BY` names every output column of a type whose equal
/// values print alike, or when it aggregates them into one row with `count`,
/// or `min` and `max` of such columns. Anything else (a filter, a function,
/// a window, a grouping) is taken to observe the order.
pub(crate) fn derived_row_order(
    consumer: &Select<'_>,
    alias: &str,
    columns: &[crate::storage::ColumnMeta],
) -> RowOrder {
    let sole_reader = consumer
        .from
        .as_ref()
        .is_some_and(|from| from.joins.is_empty())
        && consumer.set_body.is_none()
        && consumer.where_clause.is_none()
        && consumer.group_by.is_empty()
        && consumer.grouping_sets.is_empty()
        && consumer.having.is_none()
        && consumer.windows.is_empty()
        && consumer.distinct_on.is_empty()
        && consumer.locking.is_empty();
    if !sole_reader {
        return RowOrder::Observed;
    }
    // The derived column a plain reference names, if its name is unique.
    let column = |expression: &Expr<'_>| match expression {
        Expr::Column { qualifier, name } if qualifier.is_none_or(|q| q == alias) => {
            let mut found = columns
                .iter()
                .enumerate()
                .filter(|(_, meta)| meta.name.as_str() == *name);
            match (found.next(), found.next()) {
                (Some((at, _)), None) => Some(at),
                _ => None,
            }
        }
        _ => None,
    };
    let alike = |at: usize| equal_values_print_alike(columns[at].ctype, columns[at].collation);
    // The output: each column the select list shows, or each aggregate.
    let mut shown = [usize::MAX; MAX_PROJ];
    let mut n_shown = 0usize;
    let mut aggregates = 0usize;
    for item in consumer.items {
        let range = match item {
            SelectItem::Wildcard(_) => 0..columns.len(),
            SelectItem::TableWildcard(q) if *q == alias => 0..columns.len(),
            SelectItem::Expr { expression, .. } => match (column(expression), expression) {
                (Some(at), _) => at..at + 1,
                (
                    None,
                    Expr::Call {
                        name,
                        args,
                        star,
                        distinct: false,
                        order_by: [],
                        over: None,
                        filter: None,
                        bound_oid: None,
                        ..
                    },
                ) => {
                    let insensitive = match *name {
                        "count" => *star || args.len() == 1,
                        "min" | "max" => {
                            matches!(args, [argument] if column(argument).is_some_and(alike))
                        }
                        _ => false,
                    };
                    if !insensitive {
                        return RowOrder::Observed;
                    }
                    aggregates += 1;
                    continue;
                }
                _ => return RowOrder::Observed,
            },
            _ => return RowOrder::Observed,
        };
        for at in range {
            if n_shown == MAX_PROJ {
                return RowOrder::Observed;
            }
            shown[n_shown] = at;
            n_shown += 1;
        }
    }
    if aggregates > 0 {
        // One aggregated row; a bare column beside the aggregates is an
        // error the grouping reports.
        return if n_shown == 0 {
            RowOrder::Unobserved
        } else {
            RowOrder::Observed
        };
    }
    let shown = &shown[..n_shown];
    // An `ORDER BY` ordinal or output name names a select-list entry (an
    // output alias before an input column), any other name a column.
    let named_by_alias = |name: &str| {
        consumer.items.iter().find_map(|item| match item {
            SelectItem::Expr {
                expression,
                alias: Some(alias),
            } if *alias == name => Some(column(expression)),
            _ => None,
        })
    };
    let ordered = |at: usize| {
        consumer
            .order_by
            .iter()
            .any(|order| match order.expression {
                Expr::Int(ordinal) if *ordinal >= 1 => {
                    shown.get(*ordinal as usize - 1) == Some(&at)
                }
                Expr::Column {
                    qualifier: None,
                    name,
                } if named_by_alias(name).is_some() => named_by_alias(name) == Some(Some(at)),
                expression => column(expression) == Some(at),
            })
    };
    if !shown.is_empty() && shown.iter().all(|&at| alike(at) && ordered(at)) {
        RowOrder::Unobserved
    } else {
        RowOrder::Observed
    }
}

/// Whether `scope` reads one plain local table, the planner model's domain:
/// no derived table, function or foreign table.
fn one_plain_table(storage: &Storage, scope: &QueryScope<'_>, txid: u32) -> bool {
    scope.n == 1
        && scope.slots[0] != usize::MAX
        && scope.defs.stored(0).is_some()
        && u16::try_from(scope.slots[0])
            .is_ok_and(|slot| storage.foreign_table(slot, txid).is_none())
}

/// How a one-table `SELECT DISTINCT` forms its rows.
pub(super) enum DistinctPlan {
    /// A sort and `Unique`: the rows in key order.
    Sorted,
    /// A `HashAggregate`: the output columns it hashes, in hashing order,
    /// and what sizes its table.
    Hashed {
        positions: [usize; super::index_paths::MAX_ORDER_KEYS],
        len: usize,
        sizing: super::postgres_memory::HashAggSizing,
    },
}

/// Whether `statement`'s `ORDER BY` orders its rows totally whatever order
/// the grouping returns them in: it names every one of `keys`.
fn order_names_every_key<'a>(
    statement: &'a Select<'a>,
    keys: &[&'a Expr<'a>],
    scope: &QueryScope<'a>,
) -> bool {
    keys.iter().all(|&key| {
        // A grouping key names an input column before an output alias.
        let key = output_expression(statement, key, scope, false);
        statement
            .order_by
            .iter()
            .any(|order| *output_expression(statement, order.expression, scope, true) == *key)
    })
}

/// The select-list expression an ordinal or a bare output-column name in
/// `ORDER BY` or `GROUP BY` stands for; an `ORDER BY` name prefers the
/// output column (`prefer_output`), a `GROUP BY` name the input column.
fn output_expression<'a>(
    statement: &'a Select<'a>,
    expression: &'a Expr<'a>,
    scope: &QueryScope<'a>,
    prefer_output: bool,
) -> &'a Expr<'a> {
    match expression {
        Expr::Int(ordinal) if *ordinal >= 1 => match statement.items.get(*ordinal as usize - 1) {
            Some(SelectItem::Expr { expression, .. }) => expression,
            _ => expression,
        },
        Expr::Column {
            qualifier: None,
            name,
        } if prefer_output || scope.probe_column(None, name).is_none() => {
            let mut named = statement.items.iter().filter_map(|item| match item {
                SelectItem::Expr {
                    expression,
                    alias: Some(alias),
                } if alias == name => Some(*expression),
                _ => None,
            });
            match (named.next(), named.next()) {
                (Some(item), None) => item,
                _ => expression,
            }
        }
        _ => expression,
    }
}

/// Whether the rows a grouping returns, in whatever order, leave the
/// statement's output order fixed: its `ORDER BY` names every grouping key
/// or every output column (rows equal on all of them are alike), or a
/// `WHERE` equality with a constant fixes every key, so at most one group
/// forms.
fn grouping_order_irrelevant<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    keys: &[&'a Expr<'a>],
    scope: &QueryScope<'a>,
    arena: &'a Arena,
) -> Result<bool, SqlError> {
    let mut items = ArenaList::new(arena);
    let mut all_items = true;
    for item in statement.items {
        match item {
            SelectItem::Expr { expression, .. } => {
                items.push(*expression).map_err(|_| arena_full())?;
            }
            _ => all_items = false,
        }
    }
    if order_names_every_key(statement, keys, scope)
        || (all_items && order_names_every_key(statement, items.as_slice(), scope))
    {
        return Ok(true);
    }
    let conjuncts = super::partition_prune::conjuncts(statement.where_clause, arena)?;
    let column = |expression: &Expr<'_>| match expression {
        Expr::Column { qualifier, name } => match scope.probe_column(*qualifier, name) {
            Some(super::ResolvedColumn::Table(0, column)) => Some(column),
            _ => None,
        },
        _ => None,
    };
    let resolver = super::CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    for &key in keys {
        let key = output_expression(statement, key, scope, false);
        let mut reads_column = false;
        key.for_each_column_reference(&mut |_, _| reads_column = true);
        if !reads_column && !key.contains_subquery() {
            // A key reading no column, calling nothing volatile or
            // set-returning, is one value for every row.
            if super::srf::expression_has_project_set(key, storage, txid)
                || super::predicate_safety::expression_properties(
                    key,
                    &resolver,
                    storage,
                    txid,
                    super::predicate_safety::AnalysisStage::RuntimeProjection,
                    arena,
                )?
                .volatile
            {
                return Ok(false);
            }
            continue;
        }
        let Some(key) = column(key) else {
            return Ok(false);
        };
        let fixed = conjuncts.iter().any(|conjunct| match conjunct {
            Expr::Binary {
                operator: crate::sql::ast::BinaryOp::Eq,
                left,
                right,
                ..
            } => {
                (column(left) == Some(key) && right.is_constant(false))
                    || (column(right) == Some(key) && left.is_constant(false))
            }
            _ => false,
        });
        if !fixed {
            return Ok(false);
        }
    }
    Ok(true)
}

/// How a one-table `SELECT DISTINCT` PostgreSQL's planner plans forms its
/// rows, `None` for any other query. A `DISTINCT` whose hash order pos3ql
/// does not replay returns its rows in key order.
pub(super) fn hashed_distinct_plan<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
) -> Result<Option<DistinctPlan>, SqlError> {
    if !statement.distinct || !statement.distinct_on.is_empty() {
        return Ok(None);
    }
    if !statement.group_by.is_empty()
        || !statement.grouping_sets.is_empty()
        || statement.having.is_some()
        || !one_plain_table(storage, scope, txid)
    {
        return Ok(None);
    }
    let unobserved = order_unobserved(statement);
    let statement = planner_statement(statement, scope, storage, txid, arena)?;
    let Some(from) = statement.from.as_ref() else {
        return Ok(None);
    };
    let columns = super::CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    // A subquery item may read the outer query's columns, which the model
    // does not resolve.
    let subquery_item = statement.items.iter().any(
        |item| matches!(item, SelectItem::Expr { expression, .. } if expression.contains_subquery()),
    );
    // An aggregate without a grouping returns one row, whatever its order.
    if !subquery_item {
        for item in statement.items {
            if let SelectItem::Expr { expression, .. } = item
                && super::expr_has_aggregate(expression, storage, txid, &columns)?
            {
                return Ok(None);
            }
        }
    }
    let from = &*arena.alloc(*from).map_err(|_| arena_full())?;
    let strategy = match (
        subquery_item,
        crate::sql::explain::distinct_as_grouping(statement, scope, arena)?,
    ) {
        (false, Some(grouping)) => crate::sql::explain::grouping_strategy(
            storage, txid, grouping, true, scope, from, &columns, arena,
        )?,
        _ => None,
    };
    let mut items = ArenaList::new(arena);
    let mut all_items = true;
    for item in statement.items {
        match item {
            SelectItem::Expr { expression, .. } => {
                items.push(*expression).map_err(|_| arena_full())?;
            }
            _ => all_items = false,
        }
    }
    // Rows equal on every output column are alike, whatever order the
    // `DISTINCT` returns them in.
    let irrelevant = unobserved
        || (all_items
            && grouping_order_irrelevant(
                storage,
                txid,
                statement,
                items.as_slice(),
                scope,
                arena,
            )?);
    // A `DISTINCT` whose hash order pos3ql does not replay returns its rows
    // in key order.
    let hashed = match strategy {
        Some(hashed) if !irrelevant => hashed,
        _ => return Ok(Some(DistinctPlan::Sorted)),
    };
    if !matches!(hash_order_supported(&hashed, storage, txid), Ok(true)) {
        return Ok(Some(DistinctPlan::Sorted));
    }
    let grouping = crate::sql::explain::distinct_as_grouping(statement, scope, arena)?
        .expect("a hashed DISTINCT is a grouping");
    // Each hashed key's position among the output columns: the first item
    // computing it.
    let mut positions = [0usize; super::index_paths::MAX_ORDER_KEYS];
    for (slot, &entry) in positions.iter_mut().zip(&hashed.entries[..hashed.len]) {
        let key = grouping.group_by[entry];
        *slot = statement
            .items
            .iter()
            .position(
                |item| matches!(item, SelectItem::Expr { expression, .. } if **expression == *key),
            )
            .expect("a hashed key is an output column");
    }
    Ok(Some(DistinctPlan::Hashed {
        positions,
        len: hashed.len,
        sizing: hashed.sizing,
    }))
}

/// Puts the distinct rows of a one-table `SELECT DISTINCT` of columns in
/// the order PostgreSQL's `HashAggregate` returns them, when its plan
/// hashes: each row's hash is its columns' hashes combined as in a
/// grouping, and the rows are inserted in arrival order. Returns the
/// number of distinct rows now leading `rows`, or `None` when the plan
/// sorts (or the query is outside the planner model) and the caller
/// deduplicates by sorting.
pub(super) fn hashed_distinct_rows<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    rows: &mut [&'a [u8]],
    collations: &[Collation],
) -> Result<Option<usize>, SqlError> {
    let (positions, len, sizing) =
        match hashed_distinct_plan(storage, scope, txid, statement, arena)? {
            Some(DistinctPlan::Hashed {
                positions,
                len,
                sizing,
            }) => (positions, len, sizing),
            Some(DistinctPlan::Sorted) | None => return Ok(None),
        };
    let width = planner_statement(statement, scope, storage, txid, arena)?
        .items
        .len();
    let columns = arena
        .alloc_slice_with(width, |column| column)
        .map_err(|_| arena_full())?;
    let order = arena
        .alloc_slice_with(rows.len(), |_| 0u32)
        .map_err(|_| arena_full())?;
    let mut hashed = super::hashagg::HashAgg::new(
        super::hashagg::HeldRows {
            keys: super::hashagg::ProjectedKeys {
                storage,
                txid,
                arena,
                positions: &positions[..len],
                collations: &collations[..width.min(collations.len())],
                columns,
            },
            rows: &*rows,
        },
        sizing,
        storage.plan_build(),
    )?;
    for row in 0..rows.len() {
        hashed.offer(&(row as u32).to_le_bytes())?;
    }
    hashed.finish_input()?;
    let mut kept = 0;
    hashed.emit(&mut |offered| {
        order[kept] = u32::from_le_bytes(offered.try_into().expect("a row index"));
        kept += 1;
        Ok(true)
    })?;
    drop(hashed);
    let ordered = arena
        .alloc_slice_with(kept, |at| rows[order[at] as usize])
        .map_err(|_| arena_full())?;
    rows[..kept].copy_from_slice(ordered);
    Ok(Some(kept))
}

/// A row's keys combined as `ExecBuildHash32FromAttrs` does: each earlier
/// hash rotated left a bit, a null key hashing to zero. Every key type was
/// checked to have a ported hash function.
pub(super) fn hash_row_keys(
    storage: &Storage,
    txid: u32,
    row: &[u8],
    positions: &[usize],
    arena: &Arena,
) -> Result<u32, SqlError> {
    let mut combined = 0u32;
    for &position in positions {
        combined = combined.rotate_left(1);
        let value = crate::sql::exec::decode_projected_col_record(row, position, arena)?;
        if !matches!(value, Datum::Null) {
            combined ^= super::join_exec::key_hash(&value, storage, txid, arena)?
                .expect("a hashed key type has a ported hash function");
        }
    }
    Ok(combined)
}

/// The groups of one table's grouping in the order PostgreSQL's plan
/// returns them when it hashes: `None` when it sorts them (their order
/// then), or when the grouping is outside the planner model.
/// Whether the general executor returns the groups of `statement` in key
/// order: unless they come from a join or from one table whose grouping
/// PostgreSQL's planner hashes with a ported hash function, in an order
/// the plan shows. A reader that forms the groups in key order itself
/// leaves the others to the general executor, which follows a hashed
/// grouping's order and a modelled join's.
///
/// `statement` groups by its keys; `source` is the statement as written,
/// a `DISTINCT` (`distinct`) the planner models as such.
pub(super) fn groups_in_key_order<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    (source, distinct): (&'a Select<'a>, bool),
    arena: &'a Arena,
) -> Result<bool, SqlError> {
    if statement.group_by.is_empty()
        || order_unobserved(statement)
        || grouping_order_irrelevant(storage, txid, statement, statement.group_by, scope, arena)?
    {
        return Ok(true);
    }
    let Some(from) = statement.from.as_ref() else {
        return Ok(true);
    };
    if scope.n > 1 {
        return Ok(false);
    }
    if !one_plain_table(storage, scope, txid) {
        return Ok(true);
    }
    // As the general executor plans a `DISTINCT` or a grouping.
    let (planned, distinct) = if distinct {
        let Some(grouping) = crate::sql::explain::distinct_as_grouping(source, scope, arena)?
        else {
            return Ok(true);
        };
        (grouping, true)
    } else {
        (
            planner_statement(source, scope, storage, txid, arena)?,
            false,
        )
    };
    let columns = super::CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    match crate::sql::explain::grouping_strategy(
        storage, txid, planned, distinct, scope, from, &columns, arena,
    )? {
        Some(hashed) => Ok(!matches!(
            hash_order_supported(&hashed, storage, txid),
            Ok(true)
        )),
        _ => Ok(true),
    }
}

/// Whether PostgreSQL's plan of `statement`, grouping one plain table by its
/// `GROUP BY` or, with `distinct`, by its output list, hashes the grouping
/// in an order the general executor replays: a `HashAggregate` that reads
/// its whole input before its first group.
pub(super) fn plans_hashed_grouping<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    distinct: bool,
    arena: &'a Arena,
) -> Result<bool, SqlError> {
    let Some(from) = statement.from.as_ref() else {
        return Ok(false);
    };
    let scope = QueryScope::resolve_schema(storage, from, txid, arena, None)?;
    if scope.n != 1 || !one_plain_table(storage, &scope, txid) {
        return Ok(false);
    }
    let planned = if distinct {
        let Some(grouping) = crate::sql::explain::distinct_as_grouping(statement, &scope, arena)?
        else {
            return Ok(false);
        };
        grouping
    } else {
        let resolved =
            super::resolve_group_ordinals(statement, Some(&scope), arena, storage, txid, None)?;
        planner_statement(resolved, &scope, storage, txid, arena)?
    };
    let columns = super::CatalogScopeCols {
        scope: &scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    Ok(crate::sql::explain::grouping_strategy(
        storage, txid, planned, distinct, &scope, from, &columns, arena,
    )?
    .is_some())
}

#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
fn hashed_table_group_order<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    group_of: &[u32],
    keys: &[&[u8]],
    transitions: Option<super::transition_memory::TransitionLog<'_>>,
) -> Result<Option<&'a [u32]>, SqlError> {
    if statement.group_by.is_empty() || !one_plain_table(storage, scope, txid) {
        return Ok(None);
    }
    let unobserved = order_unobserved(statement);
    let statement = planner_statement(statement, scope, storage, txid, arena)?;
    let columns = super::CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    let strategy = crate::sql::explain::grouping_strategy(
        storage, txid, statement, false, scope, from, &columns, arena,
    )?;
    // An `ORDER BY` over every grouping key orders the groups whatever
    // the table's order was.
    if keys.len() <= 1
        || unobserved
        || grouping_order_irrelevant(storage, txid, statement, statement.group_by, scope, arena)?
    {
        return Ok(None);
    }
    // A grouping whose hash order pos3ql does not replay returns its groups
    // in key order.
    let Some(hashed) = strategy else {
        return Ok(None);
    };
    if !matches!(hash_order_supported(&hashed, storage, txid), Ok(true)) {
        return Ok(None);
    }
    // Each hashed key's position among the stored group keys: the first
    // `GROUP BY` entry naming it.
    let positions = &hashed.entries;
    let order = arena
        .alloc_slice_with(keys.len(), |at| at as u32)
        .map_err(|_| arena_full())?;
    let hashed_all = hashed_order(
        storage,
        txid,
        arena,
        group_of,
        keys,
        &positions[..hashed.len],
        hashed.sizing,
        transitions,
        order,
    )?;
    // Every key type was checked to have a ported hash function.
    debug_assert!(hashed_all.is_some());
    Ok(Some(order))
}

/// The order a join's grouping PostgreSQL's planner plans returns its
/// groups in: a `HashAggregate` its hash table's (`TupleHashTableHash` of
/// the keys, inserted in the join's row order), a `GroupAggregate` its
/// sort's. `group_of` gives each joined row's group, by its keys'
/// ascending order, and `keys` each group's keys.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
fn modeled_group_order<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    params: &[Datum<'a>],
    arena: &'a Arena,
    planned: &PlannedJoin<'a>,
    group_of: &[u32],
    keys: &[&[u8]],
    group_collations: &[Collation],
    transitions: Option<super::transition_memory::TransitionLog<'_>>,
) -> Result<Option<&'a [u32]>, SqlError> {
    let Some(model) = planned.get(storage, txid, statement, scope, params, arena)? else {
        return Ok(None);
    };
    let Some(group) = model.group else {
        return Ok(None);
    };
    let order = arena
        .alloc_slice_with(keys.len(), |at| at as u32)
        .map_err(|_| arena_full())?;
    if group.hashed {
        let positions = arena
            .alloc_slice_with(group.keys.len(), |at| group.keys[at].0)
            .map_err(|_| arena_full())?;
        // A grouping whose hash order pos3ql does not replay returns its
        // groups in key order, the order `group_of` numbers them in.
        let replayed = match group.hash_agg {
            Some(sizing) => hashed_order(
                storage,
                txid,
                arena,
                group_of,
                keys,
                positions,
                sizing,
                transitions,
                order,
            )?
            .is_some(),
            None => false,
        };
        if !replayed {
            for (at, slot) in order.iter_mut().enumerate() {
                *slot = at as u32;
            }
        }
    } else {
        crate::util::try_sort_unstable_by(order, |&left, &right| {
            for &(position, flags) in group.keys {
                let ordering = super::materialize::compare_ordered_key(
                    storage,
                    txid,
                    group_collations[position],
                    (
                        flags & super::index_paths::joins::KEY_DESCENDING != 0,
                        flags & super::index_paths::joins::KEY_NULLS_FIRST != 0,
                    ),
                    crate::sql::exec::ProjectedValue::column(keys[left as usize], position),
                    crate::sql::exec::ProjectedValue::column(keys[right as usize], position),
                )?;
                if !ordering.is_eq() {
                    return Ok(ordering);
                }
            }
            Ok(core::cmp::Ordering::Equal)
        })?;
    }
    Ok(Some(order))
}

/// The row-producing half of grouped/aggregate execution: runs the scans,
/// folds aggregates per group, applies HAVING, and returns the surviving
/// output rows (self-describing-encoded, `width` visible columns followed by
/// `n_order` hidden ORDER BY key columns) sorted by any ORDER BY. The caller
/// applies LIMIT/OFFSET and emits. Shared by the wire path (`grouped_select`)
/// and the row-source path (`select_into_rows`). Global aggregates scan once;
/// keyed groups use separate counting, key sorting and aggregate passes.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(super) fn grouped_rows<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    agg_nodes: &[(*const Expr<'a>, &'a Expr<'a>)],
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    correlated: &'a [&'a Expr<'a>],
    outer: Option<&dyn ColumnLookup<'a>>,
    stages: &instrument::Stages,
    bound: Option<usize>,
) -> Result<(&'a [&'a [u8]], usize), SqlError> {
    // A star in a grouped select stands for its columns: expand it so each
    // expanded column is validated (and projected) like a written one —
    // PostgreSQL accepts `SELECT * FROM t GROUP BY a, b, c`.
    let statement = expand_grouped_stars(statement, scope, outer, storage, txid, arena)?;
    check_grouped_columns(statement, scope, agg_nodes)?;
    let (statement, filter) = InputFilter::split(statement, storage, txid, correlated, arena)?;
    let call_conditions = filter.calls();

    let expressions: &mut [&Expr] = arena
        .alloc_slice_with(
            statement.items.len()
                + statement.group_by.len()
                + agg_nodes.len()
                + 3
                + statement.order_by.len(),
            |_| &Expr::Null,
        )
        .map_err(|_| arena_full())?;
    let mut count = 0usize;
    for item in statement.items {
        let SelectItem::Expr { expression, .. } = item else {
            unreachable!("grouped stars were expanded and validated")
        };
        expressions[count] = expression;
        count += 1;
    }
    for expression in statement.group_by {
        expressions[count] = expression;
        count += 1;
    }
    for (_, expression) in agg_nodes {
        expressions[count] = expression;
        count += 1;
    }
    if let Some(predicate) = statement.where_clause {
        expressions[count] = predicate;
        count += 1;
    }
    if let Some(predicate) = statement.having {
        expressions[count] = predicate;
        count += 1;
    }
    if let Some(predicate) = call_conditions {
        expressions[count] = predicate;
        count += 1;
    }
    for order in statement.order_by {
        expressions[count] = order.expression;
        count += 1;
    }
    let pax_columns = pax_column_demand(scope, from, &expressions[..count]);
    // Every pass reads the one plan, planned before the grouping sets'
    // scratch, which each set reclaims.
    let planned = PlannedJoin::new();
    if outer.is_none() {
        planned.get(storage, txid, statement, scope, params, arena)?;
    }

    // Pass 1: count rows, so group storage can be arena-allocated. WHERE
    // with correlated subqueries is applied per row here too, so every pass
    // sees the same filtered sequence.
    let scan_where = correlated_scan_conjuncts(statement.where_clause, filter.correlated(), arena)?;
    let mut row_count = 0usize;
    // A global aggregate has one group even for an empty source. It needs no
    // per-row group assignments and must not execute its source just to size them.
    if !statement.group_by.is_empty() {
        // Sizing the groups is not one of the plan's scans.
        let _sizing = instrument::suspend();
        filter.start_pass();
        super::join_exec::scan_statement_source(
            statement,
            true,
            storage,
            scope,
            from,
            txid,
            scan_where,
            arena,
            params,
            hooks,
            outer,
            pax_columns,
            &planned,
            &mut |row| {
                if !filter.passes(arena, params, hooks, row, outer)? {
                    return Ok(true);
                }
                row_count += 1;
                Ok(true)
            },
        )?;
    }
    let n_keys = statement.group_by.len();
    let width = statement.items.len();
    let n_order = statement.order_by.len();
    let n_aggs = agg_nodes.len();
    // Aggregate-call node addresses, resolved once (shared by every set).
    let agg_ptrs: &[*const Expr] = arena
        .alloc_slice_with(n_aggs, |i| agg_nodes[i].0)
        .map_err(|_| arena_full())?;
    // ORDER BY over groups: ordinals resolve to select items; keys evaluate
    // under the group hooks (so aggregates work). Resolved once.
    let order_arr: &mut [Option<super::ResolvedSortKey<'a>>] = arena
        .alloc_slice_with(statement.order_by.len(), |_| None)
        .map_err(|_| arena_full())?;
    for (k, ob) in statement.order_by.iter().enumerate() {
        let target = super::resolve_sort_key(
            ob.expression,
            statement.items,
            scope,
            arena,
            storage,
            txid,
            &order_arr[..k],
            outer,
        )?;
        // The sort key evaluates against the group, so it faces the same
        // grouping rule as a select item (42803, not a missing-column error).
        if let Some(column) =
            ungrouped_column(target.expression, statement.group_by, scope, agg_nodes)
        {
            return Err(ungrouped_error(column, scope));
        }
        order_arr[k] = Some(target);
    }
    let order_exprs = &order_arr[..n_order];

    let group_collations = arena
        .alloc_slice_with(n_keys, |_| Collation::None)
        .map_err(|_| arena_full())?;
    for (index, expression) in statement.group_by.iter().enumerate() {
        group_collations[index] = scope.expression_collation(storage, arena, expression)?;
    }

    // Grouping sets: the explicit set list, or a single implicit set of all
    // grouping columns for a plain GROUP BY / plain aggregate.
    let all_words = if n_keys == 0 {
        &[][..]
    } else {
        let words = n_keys.div_ceil(u64::BITS as usize);
        &*arena
            .alloc_slice_with(words, |index| {
                let tail = n_keys % u64::BITS as usize;
                if index + 1 == words && tail != 0 {
                    (1u64 << tail) - 1
                } else {
                    u64::MAX
                }
            })
            .map_err(|_| arena_full())?
    };
    let single = [GroupingSet { words: all_words }];
    let mut masks: &[GroupingSet] = if statement.grouping_sets.is_empty() {
        &single[..]
    } else {
        statement.grouping_sets
    };
    if statement.grouping_set_quantifier == crate::sql::ast::GroupingSetQuantifier::Distinct {
        let distinct_masks = arena
            .alloc_slice_with(masks.len(), |_| GroupingSet::EMPTY)
            .map_err(|_| arena_full())?;
        let mut count = 0usize;
        for &mask in masks {
            if !distinct_masks[..count].contains(&mask) {
                distinct_masks[count] = mask;
                count += 1;
            }
        }
        masks = &distinct_masks[..count];
    }

    // A limit reads the groups' rows directly, without a sort or `DISTINCT`
    // over them, for one grouping set.
    let group_bound = bound.filter(|&bound| {
        bound > 0 && statement.order_by.is_empty() && !statement.distinct && masks.len() == 1
    });
    let ordered_bound = bound
        .filter(|&bound| bound > 0 && !statement.distinct && masks.len() == 1)
        .and_then(|bound| {
            grouping_order_direction(statement).map(|descending| (bound, descending))
        });
    // Each set's scans, keys, and aggregate states are temporary. Preserve its
    // self-contained encoded rows in the persistent tail, then recycle front
    // scratch before the next set so 4,096 sets do not multiply workspace.
    let mut combined_rows = ArenaList::new_persistent(arena);
    let mut hash_ordered = false;
    for &mask in masks {
        let scratch = arena.mark();
        let (rows, ordered) = groups_for_mask(
            storage,
            scope,
            from,
            txid,
            statement,
            agg_nodes,
            arena,
            params,
            hooks,
            scan_where,
            correlated,
            &filter,
            outer,
            mask,
            group_collations,
            row_count,
            agg_ptrs,
            order_exprs,
            width,
            n_order,
            pax_columns,
            group_bound,
            ordered_bound,
            &planned,
        )?;
        hash_ordered = ordered && masks.len() == 1 && !statement.distinct;
        for &row in rows {
            let saved = arena
                .alloc_persistent_slice_with(row.len(), |index| row[index])
                .map_err(|_| arena_full())?;
            combined_rows.push(&*saved).map_err(|_| arena_full())?;
        }
        // Every front reference produced by groups_for_mask is dead after the
        // encoded rows above are copied to the persistent tail.
        unsafe { arena.rewind_to(scratch) };
    }
    let out_rows = arena
        .alloc_slice_copy(combined_rows.as_slice())
        .map_err(|_| arena_full())?;

    let mut live = out_rows.len();
    if statement.distinct {
        // DISTINCT over the grouped output. ORDER BY keys must be select-list
        // members (as in PostgreSQL); then dedupe on the visible prefix.
        for (oe, written) in order_exprs.iter().zip(statement.order_by) {
            let target = oe.expect("resolved").expression;
            let in_list = statement.items.iter().any(|item| {
                matches!(item, SelectItem::Expr { expression, .. } if **expression == *target)
            });
            if !in_list {
                return Err(super::distinct_order_key_missing(written.expression));
            }
        }
        live = crate::sql::exec::sort_dedup_projected(storage, txid, out_rows, width)?;
    }
    // A sort under a DISTINCT returns every row it sorted, and a sort or
    // DISTINCT reads every group.
    if stages.unique.measured() {
        stages.sort.rows(out_rows.len() as u64);
    }
    if stages.sort.measured() || stages.unique.measured() {
        stages.aggregate.rows(out_rows.len() as u64);
    }
    let out_rows = &mut out_rows[..live];

    if n_order > 0 {
        let mut order_collations = [Collation::None; MAX_PROJ];
        for (index, expression) in order_exprs.iter().enumerate().take(n_order) {
            order_collations[index] = scope.expression_collation(
                storage,
                arena,
                expression.expect("resolved").expression,
            )?;
        }
        for row in out_rows.iter() {
            for (index, &collation) in order_collations.iter().enumerate().take(n_order) {
                storage.validate_text_collation(
                    collation,
                    &crate::sql::exec::decode_projected_pub(row, width + index),
                )?;
            }
        }
        let compare = |a: &&[u8], b: &&[u8]| {
            for (k, ob) in statement.order_by.iter().enumerate() {
                let ordering = super::materialize::compare_ordered_key(
                    storage,
                    txid,
                    order_collations[k],
                    (ob.descending, ob.nulls_first),
                    crate::sql::exec::ProjectedValue::column(a, width + k),
                    crate::sql::exec::ProjectedValue::column(b, width + k),
                )?;
                if !ordering.is_eq() {
                    return Ok(ordering);
                }
            }
            Ok(core::cmp::Ordering::Equal)
        };
        // Past twice its limit's bound the sort keeps only a heap of the
        // rows the limit returns, as PostgreSQL's does.
        let bounded = bound.filter(|_| !statement.distinct);
        let mut columns = [0usize; MAX_PROJ];
        let count = super::postgres_sort_columns(
            width,
            statement.items,
            &order_exprs[..n_order],
            &mut columns,
        );
        let source = super::postgres_memory::SizeSource { storage, txid };
        let computed = super::sole_item_computed(statement.items);
        // The `Sort` over a join's grouping PostgreSQL's planner plans is
        // its tuplesort, over the groups in their grouping's order.
        let modeled = outer.is_none()
            && scope.n > 1
            && planned
                .get(storage, txid, statement, scope, params, arena)?
                .is_some_and(|model| model.group.is_some());
        // So is the `Sort` over a one-table grouping returned in its hash
        // table's order.
        if modeled || hash_ordered {
            let tuples =
                instrument::SortTuples::new(Some(&columns[..count]), 0, bounded.is_some())?
                    .computed(computed);
            let (_, space) = tuples.sort_rows(source, arena, out_rows, bounded, &mut |a, b| {
                compare(&a, &b)
            })?;
            stages.sort.sorted(space);
            return Ok((out_rows, width));
        }
        // A sorted one-table grouping reaches the sort in key order, which
        // its `Sort` keeps for equal groups; the figures are the tuplesort's.
        let space = match bounded {
            Some(bound) if stages.sort.measured() => instrument::SortSpace::postgres_top_n(
                source,
                out_rows,
                Some(&columns[..count]),
                0,
                bound,
                arena,
                compare,
                computed,
                None,
            )?,
            _ => instrument::SortSpace::postgres(
                source,
                out_rows,
                Some(&columns[..count]),
                false,
                computed,
            )?,
        };
        let bound = bounded.filter(|&bound| out_rows.len() > bound * 2);
        match bound {
            Some(bound) => {
                crate::mem::arena::try_stable_top_n_via(arena, out_rows, bound, compare, |_| {
                    arena_full()
                })?
            }
            None => {
                crate::mem::arena::try_stable_sort_via(arena, out_rows, compare, |_| arena_full())?
            }
        }
        stages.sort.sorted(space);
    }

    Ok((out_rows, width))
}

/// The rows a limit over a query's sort reads, which bounds the sort: none
/// with `WITH TIES`, which reads past them, or without a limit.
pub(super) fn sort_bound(statement: &Select<'_>, limit: u64, offset: u64) -> Option<usize> {
    (statement.limit.is_some() && limit != u64::MAX && !statement.with_ties)
        .then(|| offset.saturating_add(limit).min(usize::MAX as u64) as usize)
}

/// GROUP BY / plain-aggregate execution to the wire: produce the grouped rows,
/// then page with LIMIT/OFFSET and emit.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(super) fn grouped_select<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    agg_nodes: &[(*const Expr<'a>, &'a Expr<'a>)],
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    correlated: &'a [&'a Expr<'a>],
    limit: u64,
    offset: u64,
    responder: &mut Responder,
) -> Outcome {
    let stages = super::materialize::materialized_stages(limit != u64::MAX);
    let _stages = stages.start();
    let (out_rows, width) = match grouped_rows(
        storage,
        scope,
        from,
        txid,
        statement,
        agg_nodes,
        arena,
        params,
        hooks,
        correlated,
        None,
        &stages,
        sort_bound(statement, limit, offset),
    ) {
        Ok(x) => x,
        Err(e) => return sql_fail(e),
    };
    let start = (offset as usize).min(out_rows.len());
    let mut end = offset.saturating_add(limit).min(out_rows.len() as u64) as usize;
    // FETCH FIRST ... WITH TIES: extend past the limit while rows tie with the
    // last on the ORDER BY keys (hidden columns after `width`).
    if statement.with_ties && limit > 0 {
        let mut collations = [Collation::None; MAX_PROJ];
        for (index, order) in statement.order_by.iter().enumerate() {
            let expression = match resolve_order_target(
                order.expression,
                statement.items,
                scope,
                arena,
                storage,
                txid,
                None,
            ) {
                Ok(expression) => expression,
                Err(error) => return sql_fail(error),
            };
            collations[index] = match scope.expression_collation(storage, arena, expression) {
                Ok(collation) => collation,
                Err(error) => return sql_fail(error),
            };
        }
        end = match super::materialize::extend_ties(
            storage,
            txid,
            &collations[..statement.order_by.len()],
            out_rows,
            width,
            statement.order_by.len(),
            end,
        ) {
            Ok(end) => end,
            Err(error) => return sql_fail(error),
        };
    }
    let mut emitted = 0u64;
    let below_limit = stages.below_limit();
    below_limit.rows(start as u64);
    for row in &out_rows[start..end] {
        below_limit.row();
        stages.limit.row();
        let mut out = [Datum::Null; MAX_PROJ];
        for (i, slot) in out.iter_mut().take(width).enumerate() {
            *slot = match crate::sql::exec::decode_projected_col_record(row, i, arena) {
                Ok(value) => value,
                Err(error) => return sql_fail(error),
            };
        }
        match super::emit_data_row(storage, txid, arena, responder, &out[..width]) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return sql_fail(error),
            Err(wire) => return Err(wire),
        }
        emitted += 1;
    }
    let tag = stack_format!(48, "SELECT {}", emitted);
    responder.command_complete(tag.as_str())?;
    sql_ok()
}

/// Does this item expression consist only of grouped expressions,
/// aggregates, and constants?
/// Whether two expressions are column references resolving to the same scope
/// column — PostgreSQL's semantic key match, where `a` and `t.a` are one
/// grouping key.
pub(super) fn same_scope_column(scope: &QueryScope, a: &Expr, b: &Expr) -> bool {
    let (
        Expr::Column {
            qualifier: qa,
            name: na,
        },
        Expr::Column {
            qualifier: qb,
            name: nb,
        },
    ) = (a, b)
    else {
        return false;
    };
    match (scope.find_column(*qa, na), scope.find_column(*qb, nb)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Expands every select-list star of a grouped query into column references
/// (a merged join column expands to its COALESCE), leaving every other item as
/// written. Returns the statement unchanged when no star is present.
fn expand_grouped_stars<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a Select<'a>, SqlError> {
    use crate::sql::ast::SelectItem;
    if !statement.items.iter().any(|i| {
        matches!(
            i,
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) | SelectItem::RecordStar(_)
        )
    }) {
        return Ok(statement);
    }
    let mut expanded: [SelectItem<'a>; MAX_PROJ] =
        [SelectItem::Wildcard(crate::sql::ast::SourcePosition::UNKNOWN); MAX_PROJ];
    let mut n = 0usize;
    let mut push = |item: SelectItem<'a>, n: &mut usize| -> Result<(), SqlError> {
        if *n == MAX_PROJ {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "too many select columns"
            ));
        }
        expanded[*n] = item;
        *n += 1;
        Ok(())
    };
    for item in statement.items {
        match item {
            SelectItem::Wildcard(_) => {
                for i in 0..scope.star_columns() {
                    let expression = scope.star_expression(scope.star_entry(i), arena)?;
                    push(
                        SelectItem::Expr {
                            expression,
                            alias: None,
                        },
                        &mut n,
                    )?;
                }
            }
            SelectItem::TableWildcard(q) => {
                for index in 0..scope.qualified_star_columns(q)? {
                    let expression =
                        scope.star_expression(scope.qualified_star_entry(q, index)?, arena)?;
                    push(
                        SelectItem::Expr {
                            expression,
                            alias: None,
                        },
                        &mut n,
                    )?;
                }
            }
            // `(t).*` of a whole-row reference is the table's columns
            // (`ExpandRowReference`), which a grouping can read.
            SelectItem::RecordStar(Expr::WholeRow(table))
            | SelectItem::RecordStar(Expr::Column {
                qualifier: None,
                name: table,
            }) if scope.probe_column(None, table).is_none() && scope.has_entry_named(table) => {
                for index in 0..scope.qualified_star_columns(table)? {
                    let expression =
                        scope.star_expression(scope.qualified_star_entry(table, index)?, arena)?;
                    push(
                        SelectItem::Expr {
                            expression,
                            alias: None,
                        },
                        &mut n,
                    )?;
                }
            }
            SelectItem::RecordStar(base) => {
                let mut error = None;
                let resolver = super::CatalogScopeCols {
                    scope,
                    outer,
                    storage,
                    txid,
                    arena,
                };
                let expanded = crate::sql::exec::record_shape(base, &resolver, |name, _| {
                    if error.is_some() {
                        return;
                    }
                    let result = arena
                        .alloc_str(name)
                        .map_err(|_| arena_full())
                        .and_then(|field| {
                            arena
                                .alloc(Expr::Field { base, field })
                                .map(|expression| SelectItem::Expr {
                                    expression: &*expression,
                                    alias: None,
                                })
                                .map_err(|_| arena_full())
                        })
                        .and_then(|item| push(item, &mut n));
                    if let Err(e) = result {
                        error = Some(e);
                    }
                })?;
                if let Some(error) = error {
                    return Err(error);
                }
                if expanded.is_none() {
                    return Err(crate::sql::exec::row_expansion_error(base, &resolver));
                }
            }
            other => push(*other, &mut n)?,
        }
    }
    let items = arena
        .alloc_slice_copy(&expanded[..n])
        .map_err(|_| arena_full())?;
    let out = arena
        .alloc(Select {
            items,
            ..*statement
        })
        .map_err(|_| arena_full())?;
    Ok(&*out)
}

/// `statement` as PostgreSQL's planner sees it, for the planner model: its
/// stars expanded into columns (`(t).*` of a whole-row reference into the
/// table's columns, as `ExpandRowReference` does), and each select-list,
/// `GROUP BY` or `ORDER BY` field of a whole-row reference or of a row
/// constructor simplified to the column or argument it selects, as
/// `eval_const_expressions` simplifies a `FieldSelect` of a `RowExpr`. Its
/// select-list positions are the output columns'.
pub(super) fn planner_statement<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a Select<'a>, SqlError> {
    // A record the scope alone cannot type (a routine's row variable) stays
    // unexpanded, so the model leaves the statement out.
    let expanded = match expand_grouped_stars(statement, scope, None, storage, txid, arena) {
        Err(error)
            if error.sqlstate == sqlstate::UNDEFINED_COLUMN
                || error.sqlstate == sqlstate::UNDEFINED_TABLE =>
        {
            return Ok(statement);
        }
        expanded => expanded?,
    };
    let resolver = super::CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    let simplify = |expression: &'a Expr<'a>| simplified_field(expression, scope, &resolver, arena);
    let mut changed = !core::ptr::eq(expanded, statement);
    let items = arena
        .alloc_slice_copy(expanded.items)
        .map_err(|_| arena_full())?;
    for item in items.iter_mut() {
        if let SelectItem::Expr { expression, .. } = item {
            let current = *expression;
            let simplified = simplify(current)?;
            changed |= !core::ptr::eq(simplified, current);
            *expression = simplified;
        }
    }
    let group_by = arena
        .alloc_slice_copy(expanded.group_by)
        .map_err(|_| arena_full())?;
    for key in group_by.iter_mut() {
        let current = *key;
        let simplified = simplify(current)?;
        changed |= !core::ptr::eq(simplified, current);
        *key = simplified;
    }
    let order_by = arena
        .alloc_slice_copy(expanded.order_by)
        .map_err(|_| arena_full())?;
    for order in order_by.iter_mut() {
        let simplified = simplify(order.expression)?;
        changed |= !core::ptr::eq(simplified, order.expression);
        order.expression = simplified;
    }
    if !changed {
        return Ok(statement);
    }
    let planned: &'a Select<'a> = arena
        .alloc(Select {
            items,
            group_by,
            order_by,
            ..*expanded
        })
        .map_err(|_| arena_full())?;
    Ok(planned)
}

/// The column or row-constructor argument the field selection `expression`
/// reads, or `expression` itself when it is no such selection or the
/// argument's type is not the field's.
fn simplified_field<'a>(
    expression: &'a Expr<'a>,
    scope: &QueryScope<'a>,
    resolver: &dyn crate::sql::exec::ColTypeResolver,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    let Expr::Field { base, field } = expression else {
        return Ok(expression);
    };
    let base = simplified_field(base, scope, resolver, arena)?;
    // A whole-row reference: the table's column.
    let table = match base {
        Expr::WholeRow(table) => Some(*table),
        Expr::Column {
            qualifier: None,
            name,
        } if scope.probe_column(None, name).is_none() && scope.has_entry_named(name) => Some(*name),
        _ => None,
    };
    if let Some(table) = table {
        if scope.probe_column(Some(table), field).is_none() {
            return Ok(expression);
        }
        let column: &'a Expr<'a> = arena
            .alloc(Expr::Column {
                qualifier: Some(table),
                name: field,
            })
            .map_err(|_| arena_full())?;
        return Ok(column);
    }
    // A row constructor, or one cast to a composite type: the argument at
    // the field's position, when it has the field's type already.
    let (row, typed) = match base {
        Expr::Cast { operand, .. } if operand.is_row_constructor() => (*operand, true),
        row if row.is_row_constructor() => (row, false),
        _ => return Ok(expression),
    };
    let Expr::Call { args, .. } = row else {
        return Ok(expression);
    };
    if args
        .iter()
        .any(|arg| matches!(arg, Expr::WholeRow(_) | Expr::Field { field: "*", .. }))
    {
        return Ok(expression);
    }
    let mut position = None;
    let mut field_type = None;
    let mut at = 0usize;
    crate::sql::exec::record_shape_metadata(
        if typed { base } else { row },
        resolver,
        |name, meta| {
            if position.is_none() && name.eq_ignore_ascii_case(field) {
                position = Some(at);
                field_type = Some(meta);
            }
            at += 1;
        },
    )?;
    let (Some(position), Some(field_type)) = (position, field_type) else {
        return Ok(expression);
    };
    let Some(&argument) = args.get(position) else {
        return Ok(expression);
    };
    let same_type =
        crate::sql::exec::expression_static_metadata(argument, resolver).is_some_and(|meta| {
            meta.ctype == field_type.ctype
                && meta.type_mod == field_type.type_mod
                && meta.collation == field_type.collation
        });
    if same_type {
        simplified_field(argument, scope, resolver, arena)
    } else {
        Ok(expression)
    }
}

/// Non-aggregate select items and `HAVING` must read only grouped columns.
fn check_grouped_columns<'a>(
    statement: &Select<'a>,
    scope: &QueryScope<'a>,
    agg_nodes: &[(*const Expr<'a>, &'a Expr<'a>)],
) -> Result<(), SqlError> {
    for item in statement.items {
        let SelectItem::Expr { expression, .. } = item else {
            return Err(sql_err!(
                sqlstate::GROUPING_ERROR,
                "SELECT * must appear in the GROUP BY clause or be used in an aggregate function"
            ));
        };
        if let Some(column) = ungrouped_column(expression, statement.group_by, scope, agg_nodes) {
            return Err(ungrouped_error(column, scope));
        }
    }
    if let Some(h) = statement.having
        && let Some(column) = ungrouped_column(h, statement.group_by, scope, agg_nodes)
    {
        return Err(ungrouped_error(column, scope));
    }
    Ok(())
}

/// [`grouped_rows`]'s grouping check for a query that is only described.
pub(super) fn validate_grouped_columns<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    agg_nodes: &[(*const Expr<'a>, &'a Expr<'a>)],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let statement = expand_grouped_stars(statement, scope, None, storage, txid, arena)?;
    check_grouped_columns(statement, scope, agg_nodes)
}

/// PostgreSQL's ungrouped-column error, naming the column as `table.column`
/// however the query spelled it.
pub(super) fn ungrouped_error(column: &Expr, scope: &QueryScope) -> SqlError {
    let (qualifier, name) = match column {
        Expr::Column { qualifier, name } => (*qualifier, *name),
        _ => (None, ""),
    };
    let table = match scope.find_column(qualifier, name) {
        Ok(super::ResolvedColumn::Table(t, c)) => Some(scope.column_error_name(t, c).0),
        _ => qualifier,
    };
    let error = match table {
        Some(table) => sql_err!(
            sqlstate::GROUPING_ERROR,
            "column \"{}.{}\" must appear in the GROUP BY clause or be used in an aggregate function",
            table,
            name
        ),
        None => sql_err!(
            sqlstate::GROUPING_ERROR,
            "column \"{}\" must appear in the GROUP BY clause or be used in an aggregate function",
            name
        ),
    };
    crate::sql::error_position::column_reference(error, qualifier, name)
}

/// The first column reference in `expression` that no grouping key covers, or
/// `None` when every one of them is. PostgreSQL names that column in the
/// ungrouped-column error, so this reports which one rather than only whether
/// there was one; a whole expression matching a grouping key is covered
/// outright, and an aggregate's arguments are covered by the aggregate.
pub(super) fn ungrouped_column<'e, 'a>(
    expression: &'e Expr<'a>,
    group_by: &[&Expr<'a>],
    scope: &QueryScope<'a>,
    agg_nodes: &[(*const Expr<'a>, &Expr<'a>)],
) -> Option<&'e Expr<'a>> {
    if group_by
        .iter()
        .any(|g| **g == *expression || same_scope_column(scope, g, expression))
        || agg_nodes
            .iter()
            .any(|(pointer, _)| core::ptr::eq(*pointer, expression))
    {
        return None;
    }
    let first = |parts: &[&'e Expr<'a>]| {
        parts
            .iter()
            .find_map(|e| ungrouped_column(e, group_by, scope, agg_nodes))
    };
    match expression {
        // A column of an enclosing query is constant within each group.
        Expr::Column { qualifier, name } => scope
            .find_column(*qualifier, name)
            .is_ok()
            .then_some(expression),
        Expr::WholeRow(table) => scope.source(table).is_ok().then_some(expression),
        Expr::SchemaColumn { .. } | Expr::RecursiveState { .. } => Some(expression),
        Expr::RoutineParam {
            qualifier, name, ..
        } => scope.find_column(*qualifier, name).ok().map(|_| expression),
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::NumericLit(_)
        | Expr::Str(_)
        | Expr::BoundLiteral { .. }
        | Expr::BitLit(_)
        | Expr::Param(_)
        | Expr::OuterAggregate { .. }
        | Expr::DefaultMarker
        | Expr::Subquery(_)
        | Expr::RowSubquery { .. }
        | Expr::Exists(_)
        | Expr::ArraySubquery(_) => None,
        Expr::HashedExists { any, .. } => ungrouped_column(any, group_by, scope, agg_nodes),
        Expr::Unary { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::BoundDefault {
            expression: operand,
            ..
        }
        | Expr::Collate { operand, .. }
        | Expr::IsNull { operand, .. }
        | Expr::InSubquery { operand, .. }
        | Expr::QuantifiedSubquery { operand, .. } => {
            ungrouped_column(operand, group_by, scope, agg_nodes)
        }
        Expr::Binary { left, right, .. } => first(&[left, right]),
        Expr::Call { args, .. } => args
            .iter()
            .find_map(|a| ungrouped_column(a, group_by, scope, agg_nodes)),
        Expr::InList { operand, list, .. } => ungrouped_column(operand, group_by, scope, agg_nodes)
            .or_else(|| {
                list.iter()
                    .find_map(|e| ungrouped_column(e, group_by, scope, agg_nodes))
            }),
        Expr::Like {
            operand, pattern, ..
        }
        | Expr::Match {
            operand, pattern, ..
        } => first(&[operand, pattern]),
        Expr::Case {
            operand,
            whens,
            otherwise,
            ..
        } => operand
            .and_then(|o| ungrouped_column(o, group_by, scope, agg_nodes))
            .or_else(|| whens.iter().find_map(|(c, r)| first(&[c, r])))
            .or_else(|| otherwise.and_then(|o| ungrouped_column(o, group_by, scope, agg_nodes))),
        Expr::Array(items) => items
            .iter()
            .find_map(|e| ungrouped_column(e, group_by, scope, agg_nodes)),
        Expr::Subscript { base, index } => first(&[base, index]),
        Expr::Slice { base, lower, upper } => ungrouped_column(base, group_by, scope, agg_nodes)
            .or_else(|| lower.and_then(|e| ungrouped_column(e, group_by, scope, agg_nodes)))
            .or_else(|| upper.and_then(|e| ungrouped_column(e, group_by, scope, agg_nodes))),
        Expr::Field { base, .. } | Expr::RecordFieldIndex { base, .. } => {
            ungrouped_column(base, group_by, scope, agg_nodes)
        }
        Expr::AnyAll { operand, array, .. } => first(&[operand, array]),
    }
}

/// Under `EXPLAIN ANALYZE`, records what PostgreSQL's hash aggregate
/// reports for these groups: each input row, in arrival order, looks its
/// group (`group_of`) up, and a group's first row adds its representative
/// tuple of the hashed `columns` of its key (`rep_keys`).
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(super) fn record_hash_agg_memory(
    aggregate: instrument::Node,
    sizing: super::postgres_memory::HashAggSizing,
    group_of: &[u32],
    rep_keys: &[&[u8]],
    columns: &[usize],
    transitions: Option<super::transition_memory::TransitionLog<'_>>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    let order = arena
        .alloc_slice_with(rep_keys.len(), |_| 0u32)
        .map_err(|_| arena_full())?;
    // A key type without a ported hash function reports no figures.
    if let Some(figures) = hashed_order(
        storage,
        txid,
        arena,
        group_of,
        rep_keys,
        columns,
        sizing,
        transitions,
        order,
    )? {
        aggregate.hash_agg_figures(figures);
    }
    Ok(())
}

/// Under `EXPLAIN ANALYZE`, records the memory of a hash aggregate that
/// keeps the distinct rows of `parts` (read in order, each row's first
/// `width` values its key): every row looks its key up, and a key's first
/// row adds its tuple.
pub(super) fn record_distinct_hash_memory(
    node: instrument::Node,
    parts: &[&[&[u8]]],
    width: usize,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    let Some(sizing) = node.hash_agg_sizing() else {
        return Ok(());
    };
    let total = parts.iter().map(|part| part.len()).sum::<usize>();
    // Each row with its arrival position, ordered by key and then
    // position: a key's first row in that order arrived first.
    let mut position = 0usize;
    let ordered = arena
        .alloc_slice_with(total, |_| (&[][..], 0usize))
        .map_err(|_| arena_full())?;
    for part in parts {
        for &row in *part {
            ordered[position] = (row, position);
            position += 1;
        }
    }
    crate::mem::arena::try_stable_sort_via(
        arena,
        ordered,
        |left, right| {
            crate::sql::exec::compare_projected_prefix(storage, txid, left.0, right.0, width)
        },
        |_| arena_full(),
    )?;
    let mut groups = 0u32;
    let group_of = arena
        .alloc_slice_with(total, |_| 0u32)
        .map_err(|_| arena_full())?;
    let keys = arena
        .alloc_slice_with(total, |_| &[][..])
        .map_err(|_| arena_full())?;
    for at in 0..total {
        let new = at == 0
            || !crate::sql::exec::compare_projected_prefix(
                storage,
                txid,
                ordered[at - 1].0,
                ordered[at].0,
                width,
            )?
            .is_eq();
        if new {
            keys[groups as usize] = ordered[at].0;
            groups += 1;
        }
        group_of[ordered[at].1] = groups - 1;
    }
    let columns = arena
        .alloc_slice_with(width, |column| column)
        .map_err(|_| arena_full())?;
    record_hash_agg_memory(
        node,
        sizing,
        group_of,
        &keys[..groups as usize],
        columns,
        None,
        storage,
        txid,
        arena,
    )
}

/// Whether PostgreSQL's sort of a `GroupAggregate`'s input holds only the
/// grouping columns pos3ql's key rows hold: every key is in the set and no
/// aggregate reads a column.
/// Whether the `ORDER BY` is a prefix of the grouping keys, all ascending
/// with NULLs last (`Some(false)`) or all descending with NULLs first
/// (`Some(true)`): the order a sorted grouping returns its groups in.
fn grouping_order_direction(statement: &Select<'_>) -> Option<bool> {
    let item_at = |expression: &Expr<'_>| match expression {
        Expr::Int(position) if *position >= 1 => {
            match statement.items.get(*position as usize - 1) {
                Some(SelectItem::Expr { expression, .. }) => Some(**expression),
                _ => None,
            }
        }
        _ => None,
    };
    let first = statement.order_by.first()?;
    let descending = first.descending;
    (statement.order_by.len() <= statement.group_by.len()
        && statement
            .order_by
            .iter()
            .zip(statement.group_by)
            .all(|(item, key)| {
                let ordered = item_at(item.expression).unwrap_or(*item.expression);
                let grouped = item_at(key).unwrap_or(**key);
                item.descending == descending
                    && item.nulls_first == descending
                    && ordered == grouped
            }))
    .then_some(descending)
}

/// The widest row a grouping's input sort holds: its keys and the columns
/// its aggregates read.
const GROUPING_INPUT_WIDTH: usize = crate::sql::parser::MAX_GROUP_TERMS + MAX_INPUT_COLUMNS;
/// The columns besides its keys a grouping's input sort is modelled for.
const MAX_INPUT_COLUMNS: usize = 64;

/// The distinct columns a grouping's aggregates read, in first-read order:
/// what `make_group_input_target` adds after the grouping keys.
struct GroupingInputColumns<'a> {
    columns: [Option<&'a Expr<'a>>; MAX_INPUT_COLUMNS],
    len: usize,
}

impl<'a> GroupingInputColumns<'a> {
    fn columns(&self) -> impl Iterator<Item = &'a Expr<'a>> + '_ {
        self.columns[..self.len]
            .iter()
            .map(|column| column.expect("collected column"))
    }
}

/// `None` past [`MAX_INPUT_COLUMNS`]: the sort is then sized by its keys.
fn grouping_input_columns<'a>(
    statement: &'a Select<'a>,
    agg_nodes: &[(*const Expr<'a>, &'a Expr<'a>)],
) -> Result<Option<GroupingInputColumns<'a>>, SqlError> {
    let mut collected = GroupingInputColumns {
        columns: [None; MAX_INPUT_COLUMNS],
        len: 0,
    };
    let mut overflow = false;
    for (_, aggregate) in agg_nodes {
        super::walk_expression_tree(aggregate, &mut |node| {
            let Expr::Column { qualifier, name } = node else {
                return;
            };
            let same = |other: &Expr<'_>| matches!(other, Expr::Column { qualifier: q, name: n } if q == qualifier && n == name);
            if statement.group_by.iter().any(|key| same(key)) || collected.columns().any(same) {
                return;
            }
            if collected.len == MAX_INPUT_COLUMNS {
                overflow = true;
                return;
            }
            collected.columns[collected.len] = Some(node);
            collected.len += 1;
        })?;
    }
    Ok((!overflow).then_some(collected))
}

fn grouping_sort_is_keys(
    statement: &Select<'_>,
    agg_nodes: &[(*const Expr<'_>, &Expr<'_>)],
    mask: GroupingSet<'_>,
) -> bool {
    (0..statement.group_by.len()).all(|key| mask.contains(key))
        && agg_nodes.iter().all(|(_, aggregate)| match aggregate {
            Expr::Call { args, filter, .. } => {
                filter.is_none() && args.iter().all(|argument| argument.is_constant(false))
            }
            _ => false,
        })
}
