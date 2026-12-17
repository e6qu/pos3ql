//! Materializing a SELECT's rows before they can be returned.
//!
//! Streaming a row straight to the wire is only possible when nothing has to
//! see the whole result first. `GROUP BY`, `DISTINCT` and `ORDER BY` all do, so
//! their rows are projected into the statement arena as self-describing byte
//! strings and sorted or deduplicated there. ORDER BY keys ride along as hidden
//! columns after the visible ones, which is how an arbitrary key expression can
//! order a result. Volatile or expensive output can be evaluated after sorting,
//! in the order and row window requested by LIMIT and OFFSET.

use super::index_paths::join_query::PlannedJoin;
use crate::mem::arena::{Arena, ArenaList};
use crate::pg::respond::Responder;
use crate::sql::ast::{Collation, Expr, FromClause, Select, SelectItem};
use crate::sql::eval::{ColumnLookup, EvalHooks, SqlError, SubqueryValues, eval_full, sqlstate};
use crate::sql::exec::{MAX_PROJ, ProjectedValue};
use crate::sql::types::{ColType, Datum};
use crate::storage::Storage;
use crate::{sql_err, stack_format};

use super::{
    Chained, JoinRow, Outcome, QueryScope, ResolvedColumn, arena_full, correlated_in_expression,
    correlated_scan_conjuncts, correlated_where_passes, has_project_set, instrument,
    pax_column_demand, prepare_project_set, project_row_skipping, record_star_width,
    resolve_order_target, scan_source_recycling_with_indexed_candidates,
    scan_source_recycling_with_pax_columns, sql_fail, sql_ok,
};

/// A flat decoded source row (every column of every scope table, in scope
/// order) resolvable by name, for evaluating postponed projection items after
/// the sort.
struct EncodedRawRow<'s, 'd, 'a> {
    scope: &'s QueryScope<'d>,
    bytes: &'a [u8],
    raw_at: usize,
    arena: &'a Arena,
}

impl<'a> ColumnLookup<'a> for EncodedRawRow<'_, '_, 'a> {
    fn whole_row_field_metadata(
        &self,
        table: &str,
        index: usize,
        catalog: Option<&dyn super::super::eval::CatalogAccess>,
    ) -> Option<(crate::util::StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        ScopeSchema(self.scope).whole_row_field_metadata(table, index, catalog)
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        ScopeSchema(self.scope).column_type_mod(qualifier, name)
    }

    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        ScopeSchema(self.scope).resolve_column_type(qualifier, name)
    }

    fn resolve_column_type_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        ColumnLookup::<'a>::resolve_column_type_unsuggested(
            &ScopeSchema(self.scope),
            qualifier,
            name,
        )
    }

    fn suggest_columns(
        &self,
        suggestion: &mut crate::sql::column_suggestion::ColumnSuggestion<'_>,
    ) {
        self.scope.suggest_columns(suggestion);
    }

    fn is_empty_scope(&self) -> bool {
        self.scope.n == 0
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        self.lookup_unsuggested(qualifier, name)
            .map_err(|error| self.scope.suggested(error, qualifier, name))
    }

    fn lookup_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<Datum<'a>, SqlError> {
        let flat_of = |t: usize, c: usize| -> usize {
            (0..t).map(|i| self.scope.stored_width(i)).sum::<usize>() + c
        };
        match self.scope.find_column_unsuggested(qualifier, name)? {
            ResolvedColumn::Table(t, c) => crate::sql::exec::decode_projected_col_record(
                self.bytes,
                self.raw_at + flat_of(t, c),
                self.arena,
            ),
            ResolvedColumn::Merged(m) => self.scope.merged_value(m, self.arena, &mut |t, c| {
                crate::sql::exec::decode_projected_col_record(
                    self.bytes,
                    self.raw_at + flat_of(t, c),
                    self.arena,
                )
            }),
            ResolvedColumn::TableOid(t) => self.scope.flat_relation_oid(t),
        }
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        match self.scope.probe_column_result(qualifier, name) {
            Ok(entry) => Some(self.scope.output_type(entry)),
            Err(error)
                if error.sqlstate == sqlstate::UNDEFINED_COLUMN
                    && qualifier.is_none()
                    && (self.scope.using_alias(name).is_some()
                        || self.scope.source(name).is_ok()) =>
            {
                self.scope.whole_row_type(name)
            }
            Err(_) => None,
        }
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> Collation {
        self.scope
            .probe_column(qualifier, name)
            .map(|entry| self.scope.output_collation(entry))
            .unwrap_or(Collation::None)
    }

    fn column_user_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::storage::UserTypeName> {
        match self.scope.probe_column(qualifier, name)? {
            ResolvedColumn::Table(table, column) => {
                self.scope.defs.get(table)?.columns.get(column)?.user_type
            }
            ResolvedColumn::Merged(_) | ResolvedColumn::TableOid(_) => None,
        }
    }

    fn column_identity(&self, qualifier: Option<&str>, name: &str) -> Option<(u32, u32)> {
        match self.scope.probe_column(qualifier, name)? {
            ResolvedColumn::Table(table, column) => Some((table as u32, column as u32)),
            ResolvedColumn::Merged(merged) => Some((u32::MAX, merged as u32)),
            ResolvedColumn::TableOid(table) => Some((table as u32, u32::MAX)),
        }
    }

    fn whole_row_is_scalar(&self, table: &str) -> bool {
        self.scope.func_scalar_type(table).is_some()
    }

    fn whole_row_type(&self, table: &str) -> Option<ColType> {
        self.scope.whole_row_type(table)
    }

    fn whole_row_present(&self, table: &str) -> Result<bool, SqlError> {
        if self.scope.using_alias(table).is_some() {
            return Ok(true);
        }
        let source = self.scope.source(table)?;
        let value = crate::sql::exec::decode_projected_col_record(
            self.bytes,
            self.raw_at + self.scope.stored_columns() + source.table,
            self.arena,
        )?;
        let present = match value {
            Datum::Bool(present) => present,
            _ => {
                return Err(sql_err!(
                    sqlstate::DATA_EXCEPTION,
                    "saved projection source-presence flag is not boolean"
                ));
            }
        };
        let Some(column) = source.presence.filter(|_| present) else {
            return Ok(present);
        };
        let offset = (0..source.table)
            .map(|table| self.scope.stored_width(table))
            .sum::<usize>()
            + column;
        super::scope::member_present(crate::sql::exec::decode_projected_col_record(
            self.bytes,
            self.raw_at + offset,
            self.arena,
        )?)
    }

    fn whole_row_fields(
        &self,
        table: &str,
        arena: &'a Arena,
    ) -> Result<Option<&'a [crate::sql::types::RecordField<'a>]>, SqlError> {
        if !self.whole_row_present(table)? {
            return Ok(None);
        }
        self.whole_row_expansion_fields(table, arena).map(Some)
    }

    fn whole_row_expansion_fields(
        &self,
        table: &str,
        arena: &'a Arena,
    ) -> Result<&'a [crate::sql::types::RecordField<'a>], SqlError> {
        let width = self.scope.qualified_star_columns(table)?;
        let fields = arena
            .alloc_slice_with(width, |_| crate::sql::types::RecordField {
                name: "",
                type_oid: 0,
                type_mod: -1,
                value: Datum::Null,
            })
            .map_err(|_| arena_full())?;
        for (index, field) in fields.iter_mut().enumerate() {
            let entry = self.scope.qualified_star_entry(table, index)?;
            let name = self.scope.output_name(entry);
            field.name = arena.alloc_str(name).map_err(|_| arena_full())?;
            field.type_oid = self.scope.output_type(entry).oid();
            field.value = self.lookup(Some(table), name)?;
        }
        Ok(fields)
    }
}

/// The projected values and sort keys of one row, reused from row to row:
/// a row reads only the prefix it wrote.
pub(super) struct ProjectionBuffers<'a> {
    projected: [Datum<'a>; MAX_PROJ],
    keys: [Datum<'a>; MAX_PROJ],
}

impl ProjectionBuffers<'_> {
    pub(super) fn new() -> Self {
        Self {
            projected: [Datum::Null; MAX_PROJ],
            keys: [Datum::Null; MAX_PROJ],
        }
    }
}

/// Projects each source row before deriving its sort keys. Keys that name
/// output columns reuse their saved values, including volatile expressions.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
fn for_each_materialized_projection<'a>(
    buffers: &mut ProjectionBuffers<'a>,
    storage: &Storage,
    scope: &QueryScope<'a>,
    statement: &'a Select<'a>,
    row: &JoinRow<'_, 'a, '_>,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    base: &SubqueryValues<'_, 'a>,
    where_correlated: &[&'a Expr<'a>],
    order_exprs: &[Option<super::ResolvedSortKey<'a>>; MAX_PROJ],
    n_keys: usize,
    postponed: Option<&[bool; MAX_PROJ]>,
    reused_keys: &[ReusedSortKey],
    has_srf: bool,
    outer: Option<&dyn ColumnLookup<'a>>,
    consume: &mut impl FnMut(&JoinRow<'_, 'a, '_>, &[Datum<'a>], &[Datum<'a>]) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    if !where_correlated.is_empty()
        && !correlated_where_passes(
            base,
            statement.where_clause,
            row,
            outer,
            arena,
            params,
            hooks,
        )?
    {
        return Ok(());
    }
    // The row's correlated subqueries run as its expressions reach them.
    let _row_binding = super::subquery::bind_correlated_row(base, row, outer);
    let row_hooks = hooks;
    let project_set = if has_srf {
        prepare_project_set(
            statement.items,
            storage,
            txid,
            arena,
            params,
            row,
            row_hooks,
        )?
    } else {
        super::srf::ProjectSet::single()
    };
    let mut skipped;
    let skip = if reused_keys.is_empty() {
        postponed
    } else {
        skipped = postponed.copied().unwrap_or([false; MAX_PROJ]);
        for reuse in reused_keys {
            skipped[reuse.item] = true;
        }
        Some(&skipped)
    };
    for expansion in 1..=project_set.calls() {
        let srf_hooks;
        let use_hooks: &EvalHooks = if project_set.any || has_srf {
            srf_hooks = EvalHooks {
                srf_index: Some(expansion),
                project_sets: Some(project_set.values),
                ..*row_hooks
            };
            &srf_hooks
        } else {
            row_hooks
        };
        let ProjectionBuffers { projected, keys } = &mut *buffers;
        let width = project_row_skipping(
            statement.items,
            skip,
            scope,
            row,
            arena,
            params,
            use_hooks,
            projected,
            outer,
        )?;
        if !project_set.returns_row(expansion) {
            break;
        }
        let chained_row = Chained { inner: row, outer };
        for (key, expression) in order_exprs.iter().take(n_keys).enumerate() {
            let value = expression.expect("resolved").value(
                &projected[..width],
                &keys[..key],
                |expression| eval_full(expression, arena, params, &chained_row, use_hooks),
            )?;
            keys[key] = value;
        }
        for reuse in reused_keys {
            projected[reuse.column] = keys[reuse.key];
        }
        consume(row, &projected[..width], &keys[..n_keys])?;
    }
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "materialized row layout")]
/// Column `index` of a materialized row: the outputs `projected`, the sort keys, the source columns as
/// read, then each source's presence and identity.
fn materialized_value_at<'a>(
    scope: &QueryScope<'a>,
    row: &JoinRow<'_, 'a, '_>,
    projected: &[Datum<'a>],
    keys: &[Datum<'a>],
    width: usize,
    n_keys: usize,
    identities_at: usize,
    raw_columns: Option<&super::scan::PaxReadDemand>,
    source_columns: usize,
    index: usize,
) -> Result<Datum<'a>, SqlError> {
    let fresh = |value| Ok(value);
    if index < width {
        return Ok(projected[index]);
    }
    if index < width + n_keys {
        return fresh(keys[index - width]);
    }
    if index >= identities_at {
        return fresh(
            row.rowids[index - identities_at]
                .and_then(|rowid| i64::try_from(rowid).ok())
                .map(Datum::Int8)
                .unwrap_or(Datum::Null),
        );
    }
    // Each relation's stored columns (`source_columns` in all), then one
    // presence flag per relation.
    let mut raw_index = index - width - n_keys;
    if raw_index >= source_columns {
        let present = row
            .table_present(raw_index - source_columns)
            .expect("materialized source is joined");
        return fresh(Datum::Bool(present));
    }
    let Some(raw_columns) = raw_columns else {
        return fresh(Datum::Null);
    };
    for table in 0..scope.n {
        let column_count = scope.stored_width(table);
        if raw_index < column_count {
            if !raw_columns.references_column(table, raw_index, column_count) {
                return fresh(Datum::Null);
            }
            let values = row.table_values(table).expect("bound");
            if values.is_empty() {
                return fresh(Datum::Null);
            }
            return Ok(values[raw_index]);
        }
        raw_index -= column_count;
    }
    unreachable!("raw projected column is within scope width")
}

/// A materialized row after its locks.
pub(super) enum LockedOutput<'a> {
    /// The row leaves the result.
    Skip,
    /// The row is returned as read.
    Unchanged,
    /// A locked source changed; the row evaluated again.
    Rebuilt(&'a [u8]),
}

impl<'a> LockedOutput<'a> {
    fn row<'b>(self, read: &'b [u8]) -> Option<&'b [u8]>
    where
        'a: 'b,
    {
        match self {
            LockedOutput::Skip => None,
            LockedOutput::Unchanged => Some(read),
            LockedOutput::Rebuilt(row) => Some(row),
        }
    }
}

/// A source row assembled from per-source values in scope order.
pub(super) fn sources_row<'s, 'a>(
    scope: &'s QueryScope<'a>,
    bound: &'s [Option<super::scan::BoundRow<'a>>],
    order: &'s [usize],
    rowids: &'s [Option<u64>],
    arena: &'a Arena,
) -> JoinRow<'s, 'a, 'a> {
    JoinRow {
        scope,
        values: super::scan::JoinRowValues::Bound {
            bound,
            order,
            count: scope.n,
            buffers: &[],
            buffer_offsets: &[],
        },
        rowids: &rowids[..scope.n],
        visible: scope.n,
        arena,
    }
}

/// Where a materialized row stores each kind of column.
struct MaterializedLayout<'p> {
    width: usize,
    n_keys: usize,
    identities_at: usize,
    stored_width: usize,
    raw_columns: Option<&'p super::scan::PaxReadDemand>,
    /// [`QueryScope::stored_columns`], summed once per statement.
    source_columns: usize,
}

/// Encodes one projected source row into the statement arena's persistent
/// tail, which survives the scan's per-row rewinds.
fn encode_materialized_row<'a>(
    scope: &QueryScope<'a>,
    row: &JoinRow<'_, 'a, '_>,
    projected: &[Datum<'a>],
    keys: &[Datum<'a>],
    layout: &MaterializedLayout<'_>,
    arena: &'a Arena,
) -> Result<&'a [u8], SqlError> {
    encode_materialized_row_in(scope, row, projected, keys, layout, true, arena)
}

/// [`encode_materialized_row`] into the persistent tail, or the arena's
/// front when the caller rewinds it after copying the row out.
fn encode_materialized_row_in<'a>(
    scope: &QueryScope<'a>,
    row: &JoinRow<'_, 'a, '_>,
    projected: &[Datum<'a>],
    keys: &[Datum<'a>],
    layout: &MaterializedLayout<'_>,
    persistent: bool,
    arena: &'a Arena,
) -> Result<&'a [u8], SqlError> {
    let value = |index| {
        materialized_value_at(
            scope,
            row,
            projected,
            keys,
            layout.width,
            layout.n_keys,
            layout.identities_at,
            layout.raw_columns,
            layout.source_columns,
            index,
        )
    };
    let row_bytes = crate::sql::exec::projected_row_len_by(layout.stored_width, value)?;
    let output = if persistent {
        arena.alloc_persistent_slice_with(row_bytes, |_| 0u8)
    } else {
        arena.alloc_slice_with(row_bytes, |_| 0u8)
    }
    .map_err(|_| arena_full())?;
    let len = crate::sql::exec::encode_projected_by_into(layout.stored_width, value, output)?;
    Ok(&output[..len])
}

/// Evaluates a locked result row again when another transaction replaced
/// one of its locked source rows, as PostgreSQL's EvalPlanQual does under
/// read committed: replaced sources contribute their latest versions, the
/// others keep the values read, and the join conditions, WHERE clause, and
/// projection run again. PostgreSQL's LockRows node sits above Sort, so the
/// row keeps its place in the result.
pub(super) struct LockedRowRecheck<'r, 'a> {
    plan: MaterializationPlan<'a>,
    statement: &'a Select<'a>,
    scope: &'r QueryScope<'a>,
    from: &'a FromClause<'a>,
    base: &'r SubqueryValues<'r, 'a>,
    params: &'r [Datum<'a>],
    hooks: &'r EvalHooks<'r, 'a>,
    outer: Option<&'r dyn ColumnLookup<'a>>,
    changed: &'a mut [Option<usize>],
}

/// Rechecks `predicate` for a locked row's latest version, as PostgreSQL's
/// EvalPlanQual runs the query's plan again over it. A top-level `IN
/// (subquery)` without outer references and a top-level correlated `EXISTS`
/// are semi-joins in PostgreSQL's plan, whose recheck keeps the subquery row
/// first matched: the `IN` operand must still equal its first value, and the
/// `EXISTS` condition runs over the subquery row the version `first` matched
/// first. Every other condition runs again over `latest`, with correlated
/// subqueries evaluated for it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn locked_row_where_passes<'a>(
    storage: &Storage,
    txid: u32,
    predicate: &'a Expr<'a>,
    first: &dyn ColumnLookup<'a>,
    latest: &dyn ColumnLookup<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
) -> Result<bool, SqlError> {
    let correlated_subqueries = super::ProceduralSubqueries { storage, txid };
    let hooks = EvalHooks {
        subquery_executor: Some(&correlated_subqueries),
        ..*hooks
    };
    let first = Chained {
        inner: first,
        outer: None,
    };
    let latest = Chained {
        inner: latest,
        outer: None,
    };
    let mut conjuncts = [predicate; super::plan::MAX_CONJUNCTS];
    let mut count = 0;
    if !super::plan::flatten_and(predicate, &mut conjuncts, &mut count) {
        conjuncts[0] = predicate;
        count = 1;
    }
    for conjunct in &conjuncts[..count] {
        let passes = match conjunct {
            Expr::InSubquery {
                operand,
                negated: false,
                ..
            } if !super::subquery::subquery_node_correlated(conjunct, storage, txid, arena)? => {
                let before = eval_full(operand, arena, params, &first, &hooks)?;
                let after = eval_full(operand, arena, params, &latest, &hooks)?;
                let catalog = super::storage_catalog(storage, arena, txid);
                !before.is_null()
                    && !after.is_null()
                    && crate::sql::eval::compare_datums_collated(
                        storage,
                        txid,
                        crate::sql::eval::resolved_expression_collation(
                            operand,
                            &latest,
                            Some(&catalog),
                        )?,
                        &before,
                        &after,
                    )?
                    .is_eq()
            }
            Expr::Exists(select)
                if semi_join_exists(select, storage, txid)
                    && super::subquery::subquery_node_correlated(
                        conjunct, storage, txid, arena,
                    )? =>
            {
                super::semi_join_first_match_passes(
                    storage,
                    select,
                    txid,
                    arena,
                    params,
                    &first,
                    &latest,
                    hooks.sequences,
                )?
            }
            _ => super::plan::conjunct_passes(conjunct, arena, params, &latest, &hooks)?,
        };
        if !passes {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether PostgreSQL turns `EXISTS (select)` into a semi-join
/// (`convert_EXISTS_sublink_to_join` after `simplify_EXISTS_query`): a plain
/// query over ordinary relations without grouping, aggregates, window
/// functions, set operations, `OFFSET` or a non-constant `LIMIT`, whose
/// `WHERE` calls no volatile function.
pub(super) fn semi_join_exists(select: &Select<'_>, storage: &Storage, txid: u32) -> bool {
    let Some(from) = select.from.as_ref() else {
        return false;
    };
    let plain = |table: &crate::sql::ast::TableRef<'_>| {
        table.subquery.is_none() && !table.is_function_source() && table.cte.is_none()
    };
    let limit_removable = match select.limit {
        None => true,
        Some(Expr::Int(limit)) => *limit > 0,
        Some(_) => false,
    };
    plain(&from.base)
        && from.joins.iter().all(|join| plain(&join.table))
        && select.set_body.is_none()
        && select.with.is_empty()
        && select.locking.is_empty()
        && select.group_by.is_empty()
        && select.grouping_sets.is_empty()
        && select.having.is_none()
        && select.offset.is_none()
        && limit_removable
        && !select.items.iter().any(|item| match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                super::expr_has_window(expression)
                    || expression_has_aggregate_use(expression, storage, txid)
            }
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => false,
        })
        && !select.where_clause.is_some_and(|predicate| {
            super::cte::expression_contains_function(predicate, &|name, arguments| {
                crate::sql::ast::is_volatile_function(name)
                    || storage.has_volatile_function_routine_candidate(name, arguments, txid)
            })
        })
}

/// How a locked row's recheck treats a `LATERAL` source, following the plan
/// PostgreSQL's EvalPlanQual re-runs. A simple subquery without `FROM` is
/// pulled up into the outer query, so its expressions and `WHERE` run again
/// over the latest row. A function, a `VALUES` list of several rows and a
/// subquery the planner keeps separate (aggregates, `GROUP BY`, `DISTINCT`,
/// `LIMIT`/`OFFSET`, set operations, window or set-returning functions,
/// volatile output expressions) keep the row the statement first read.
enum LateralRecheck<'a> {
    Keep,
    Rerun,
    /// A simple subquery with `FROM`, pulled up with its source rows.
    RerunJoined(&'a Select<'a>),
}

fn lateral_recheck<'a>(
    storage: &Storage,
    txid: u32,
    tref: &crate::sql::ast::TableRef<'a>,
) -> Result<LateralRecheck<'a>, SqlError> {
    let Some(select) = tref.subquery else {
        return Ok(LateralRecheck::Keep);
    };
    if let Some(body) = select.set_body {
        return Ok(match body {
            crate::sql::ast::SetTree::Select(select) if select.from.is_none() => {
                lateral_recheck_select(storage, txid, select)
            }
            crate::sql::ast::SetTree::Select(_) => {
                return Err(lateral_recheck_unsupported());
            }
            // PostgreSQL flattens a `UNION ALL` of simple branches into an
            // append whose recheck returns the first branch's row again.
            crate::sql::ast::SetTree::Op {
                operator: crate::sql::ast::SetOp::Union,
                all: true,
                syntax: crate::sql::ast::SetOperationSyntax::Explicit,
                ..
            } => {
                if !union_all_branches_rerun(storage, txid, body) {
                    return Err(lateral_recheck_unsupported());
                }
                LateralRecheck::Rerun
            }
            crate::sql::ast::SetTree::Op { .. } => LateralRecheck::Keep,
        });
    }
    let rerun = lateral_recheck_select(storage, txid, select);
    if matches!(rerun, LateralRecheck::Rerun) && select.from.is_some() {
        return Ok(LateralRecheck::RerunJoined(select));
    }
    Ok(rerun)
}

fn lateral_recheck_select<'a>(
    storage: &Storage,
    txid: u32,
    select: &Select<'_>,
) -> LateralRecheck<'a> {
    if select.distinct
        || !select.distinct_on.is_empty()
        || !select.group_by.is_empty()
        || !select.grouping_sets.is_empty()
        || select.having.is_some()
        || select.limit.is_some()
        || select.offset.is_some()
        || !select.with.is_empty()
        || !select.locking.is_empty()
        || super::srf::has_project_set(select.items, storage, txid)
    {
        return LateralRecheck::Keep;
    }
    for item in select.items {
        let (SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression)) = item
        else {
            continue;
        };
        if super::expr_has_window(expression)
            || expression_has_aggregate_use(expression, storage, txid)
            || super::cte::expression_contains_function(expression, &|name, arguments| {
                crate::sql::ast::is_volatile_function(name)
                    || storage.has_volatile_function_routine_candidate(name, arguments, txid)
            })
        {
            return LateralRecheck::Keep;
        }
    }
    LateralRecheck::Rerun
}

/// Whether every branch of a `UNION ALL` tree is a simple query without
/// `FROM`, so running the tree again reproduces PostgreSQL's append recheck.
fn union_all_branches_rerun(
    storage: &Storage,
    txid: u32,
    tree: &crate::sql::ast::SetTree<'_>,
) -> bool {
    match tree {
        crate::sql::ast::SetTree::Select(select) => {
            select.from.is_none()
                && select.set_body.is_none()
                && matches!(
                    lateral_recheck_select(storage, txid, select),
                    LateralRecheck::Rerun
                )
        }
        crate::sql::ast::SetTree::Op {
            operator: crate::sql::ast::SetOp::Union,
            all: true,
            syntax: crate::sql::ast::SetOperationSyntax::Explicit,
            left,
            right,
        } => {
            union_all_branches_rerun(storage, txid, left)
                && union_all_branches_rerun(storage, txid, right)
        }
        crate::sql::ast::SetTree::Op { .. } => false,
    }
}

/// Whether `expression` calls an aggregate outside a nested subquery. The
/// subquery's own columns are not in scope here, so a call is classified by
/// name: a built-in aggregate or any visible user-defined aggregate.
pub(crate) fn expression_has_aggregate_use(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
) -> bool {
    if let Expr::Call {
        name,
        args,
        over: None,
        ..
    } = expression
        && (expression.is_aggregate()
            || storage.has_aggregate_routine_candidate(name, args.len(), txid))
    {
        return true;
    }
    let mut found = false;
    super::walk_children(expression, &mut |child| {
        found |= expression_has_aggregate_use(child, storage, txid);
        Ok(())
    })
    .expect("expression visitor cannot fail");
    found
}

/// A pulled-up `LATERAL` subquery with `FROM` keeps the rows its tables
/// first matched. pos3ql finds them again from the values the statement read,
/// which a `UNION ALL` branch with `FROM` or several source rows producing
/// the same values leave ambiguous.
fn lateral_recheck_unsupported() -> SqlError {
    sql_err!(
        sqlstate::FEATURE_NOT_SUPPORTED,
        "a concurrently updated row locked with a LATERAL subquery that reads tables cannot be rechecked"
    )
}

impl<'r, 'a> LockedRowRecheck<'r, 'a> {
    #[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
    pub(super) fn new(
        storage: &Storage,
        txid: u32,
        statement: &'a Select<'a>,
        scope: &'r QueryScope<'a>,
        from: &'a FromClause<'a>,
        correlated: &'a [&'a Expr<'a>],
        base: &'r SubqueryValues<'r, 'a>,
        params: &'r [Datum<'a>],
        hooks: &'r EvalHooks<'r, 'a>,
        outer: Option<&'r dyn ColumnLookup<'a>>,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let plan =
            prepare_materialization(storage, txid, statement, scope, correlated, outer, arena)?;
        let changed = arena
            .alloc_slice_with(scope.n, |_| None)
            .map_err(|_| arena_full())?;
        Ok(Self {
            plan,
            statement,
            scope,
            from,
            base,
            params,
            hooks,
            outer,
            changed,
        })
    }

    /// Locks the sources of materialized `row`.
    pub(super) fn lock(
        &mut self,
        storage: &Storage,
        txid: u32,
        row: &[u8],
        rowids: &[Option<u64>],
        arena: &'a Arena,
    ) -> Result<LockedOutput<'a>, SqlError> {
        match super::lock_result_row(
            storage,
            txid,
            self.statement,
            self.scope,
            rowids,
            self.changed,
        )? {
            super::ResultRowLock::Skip => Ok(LockedOutput::Skip),
            super::ResultRowLock::Current => Ok(LockedOutput::Unchanged),
            super::ResultRowLock::Changed => {
                let mark = arena.mark();
                let rebuilt = arena
                    .alloc_slice_copy(row)
                    .map_err(|_| arena_full())
                    .and_then(|row| self.rebuild(storage, txid, row, rowids, arena));
                // Only the rebuilt row, in the persistent tail, outlives the
                // recheck.
                unsafe { arena.rewind_to(mark) };
                Ok(match rebuilt? {
                    Some(row) => LockedOutput::Rebuilt(row),
                    None => LockedOutput::Skip,
                })
            }
        }
    }

    fn rebuild(
        &mut self,
        storage: &Storage,
        txid: u32,
        row: &'a [u8],
        rowids: &[Option<u64>],
        arena: &'a Arena,
    ) -> Result<Option<&'a [u8]>, SqlError> {
        use super::scan::BoundRow;
        let scope = self.scope;
        let raw_at = self.plan.width + self.plan.n_keys;
        let presence_at = raw_at + scope.stored_columns();
        // `read` holds every source as the statement read it; `bound` swaps in
        // the latest versions of the changed sources.
        let read = arena
            .alloc_slice_with(scope.n, |_| None::<BoundRow<'a>>)
            .map_err(|_| arena_full())?;
        let bound = arena
            .alloc_slice_with(scope.n, |_| None::<BoundRow<'a>>)
            .map_err(|_| arena_full())?;
        let mut column_at = raw_at;
        for table in 0..scope.n {
            // Raw rows lay each source out at its stored width.
            let n_columns = scope.stored_width(table);
            if matches!(
                crate::sql::exec::decode_projected_pub(row, presence_at + table),
                Datum::Bool(true)
            ) {
                let values = arena
                    .alloc_slice_with(n_columns, |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                for (column, value) in values.iter_mut().enumerate() {
                    *value = crate::sql::exec::decode_projected_col_record(
                        row,
                        column_at + column,
                        arena,
                    )?;
                }
                read[table] = Some(BoundRow::Values { values });
            }
            column_at += n_columns;
            bound[table] = read[table];
            if scope.lateral[table] {
                let tref = if table == 0 {
                    &self.from.base
                } else {
                    &self.from.joins[table - 1].table
                };
                match lateral_recheck(storage, txid, tref)? {
                    LateralRecheck::Keep => {}
                    LateralRecheck::RerunJoined(select) => {
                        if let Some(read_row) = read[table] {
                            let BoundRow::Values {
                                values: read_values,
                                ..
                            } = read_row
                            else {
                                unreachable!("a read source is decoded");
                            };
                            let order = arena
                                .alloc_slice_with(scope.n, |table| table)
                                .map_err(|_| arena_full())?;
                            let as_read_row =
                                sources_row(scope, read, order, rowids, arena).left_of(table);
                            let as_read = Chained {
                                inner: &as_read_row,
                                outer: self.outer,
                            };
                            let left =
                                sources_row(scope, bound, order, rowids, arena).left_of(table);
                            let latest = Chained {
                                inner: &left,
                                outer: self.outer,
                            };
                            match super::joined_from::recheck_lateral_select(
                                storage,
                                txid,
                                select,
                                arena,
                                self.params,
                                &as_read,
                                &latest,
                                read_values,
                                self.hooks.sequences,
                            )? {
                                super::joined_from::LateralRowRecheck::Rerun(values) => {
                                    bound[table] = Some(BoundRow::Values { values });
                                }
                                super::joined_from::LateralRowRecheck::Lost => {
                                    bound[table] = None;
                                    if table == 0
                                        || matches!(
                                            self.from.joins[table - 1].kind,
                                            crate::sql::ast::JoinKind::Inner
                                                | crate::sql::ast::JoinKind::Cross
                                                | crate::sql::ast::JoinKind::Comma
                                        )
                                    {
                                        return Ok(None);
                                    }
                                }
                                super::joined_from::LateralRowRecheck::Ambiguous => {
                                    return Err(lateral_recheck_unsupported());
                                }
                            }
                        }
                    }
                    LateralRecheck::Rerun => {
                        let order = arena
                            .alloc_slice_with(scope.n, |table| table)
                            .map_err(|_| arena_full())?;
                        let left = sources_row(scope, bound, order, rowids, arena).left_of(table);
                        let chained = Chained {
                            inner: &left,
                            outer: self.outer,
                        };
                        let first = super::scan::first_lateral_row(
                            storage,
                            txid,
                            tref,
                            n_columns,
                            arena,
                            self.params,
                            &chained,
                            self.hooks,
                        )?;
                        bound[table] = first.map(|values| BoundRow::Values { values });
                        // An inner or cross join to a source that yields no
                        // row drops the locked row; a left join null-extends.
                        if first.is_none()
                            && (table == 0
                                || matches!(
                                    self.from.joins[table - 1].kind,
                                    crate::sql::ast::JoinKind::Inner
                                        | crate::sql::ast::JoinKind::Cross
                                        | crate::sql::ast::JoinKind::Comma
                                ))
                        {
                            return Ok(None);
                        }
                    }
                }
            }
            if let Some(slot) = self.changed[table] {
                let rowid = rowids[table].ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "a changed locked row has no identity"
                    )
                })?;
                let Some(latest) = super::scan::latest_locked_source(
                    storage, txid, scope, table, slot, rowid, arena,
                )?
                else {
                    return Ok(None);
                };
                bound[table] = Some(latest);
            }
        }
        let order = arena
            .alloc_slice_with(scope.n, |table| table)
            .map_err(|_| arena_full())?;
        for (table, slot) in self.changed.iter().enumerate() {
            if slot.is_none() {
                continue;
            }
            let Some(policy) =
                super::scan::source_select_security(storage, scope, table, txid, arena)?
            else {
                continue;
            };
            let Some(BoundRow::Values { values, .. }) = bound[table] else {
                unreachable!("a changed source is bound");
            };
            let context = crate::sql::exec::RowCtx {
                table_oid: None,
                def: scope.defs.get(table).expect("resolved"),
                values,
                alias: None,
            };
            if !super::row_security_passes(
                policy,
                &context,
                storage,
                txid,
                arena,
                self.params,
                self.hooks,
            )? {
                return Ok(None);
            }
        }
        // Each join condition runs again in join order. A join that no
        // longer matches drops an inner join's row and null-extends an outer
        // join's nullable side, as the re-run join plan would.
        for (join_index, join) in self.from.joins.iter().enumerate() {
            let Some(condition) = join.on.or(self.scope.join_on[join_index]) else {
                continue;
            };
            let right = join_index + 1;
            let left_present = bound[..right].iter().any(Option::is_some);
            let right_present = bound[right].is_some();
            if !left_present || !right_present {
                continue;
            }
            let joined = sources_row(scope, bound, order, rowids, arena);
            let passes = super::plan::where_passes(
                condition,
                arena,
                self.params,
                &Chained {
                    inner: &joined,
                    outer: self.outer,
                },
                self.hooks,
            )?;
            if passes {
                continue;
            }
            match join.kind {
                crate::sql::ast::JoinKind::Inner
                | crate::sql::ast::JoinKind::Cross
                | crate::sql::ast::JoinKind::Comma => {
                    return Ok(None);
                }
                crate::sql::ast::JoinKind::Left => bound[right] = None,
                crate::sql::ast::JoinKind::Right => bound[..right].fill(None),
                crate::sql::ast::JoinKind::Full => {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "a locked row changed on the nullable side of a full join"
                    ));
                }
                // A locking query keeps its subqueries in place.
                crate::sql::ast::JoinKind::Semi | crate::sql::ast::JoinKind::Anti => {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "a locking query joined a pulled-up subquery"
                    ));
                }
            }
        }
        let joined = sources_row(scope, bound, order, rowids, arena);
        if let Some(predicate) = self.statement.where_clause {
            let read_row = sources_row(scope, read, order, rowids, arena);
            let latest = Chained {
                inner: &joined,
                outer: self.outer,
            };
            let first = Chained {
                inner: &read_row,
                outer: self.outer,
            };
            if !locked_row_where_passes(
                storage,
                txid,
                predicate,
                &first,
                &latest,
                arena,
                self.params,
                self.hooks,
            )? {
                return Ok(None);
            }
        }
        let layout = MaterializedLayout {
            width: self.plan.width,
            n_keys: self.plan.n_keys,
            identities_at: self.plan.identities_at,
            stored_width: self.plan.width
                + self.plan.n_keys
                + self.plan.n_raw
                + self.plan.n_identities,
            raw_columns: self.plan.raw_columns.as_ref(),
            source_columns: self.scope.stored_columns(),
        };
        // The re-run plan's first row stands for the locked row, also when a
        // set-returning projection expands it.
        let mut rebuilt = None;
        let mut projection_buffers = ProjectionBuffers::new();
        for_each_materialized_projection(
            &mut projection_buffers,
            storage,
            scope,
            self.statement,
            &joined,
            txid,
            arena,
            self.params,
            self.hooks,
            self.base,
            &[],
            &self.plan.order_exprs,
            self.plan.n_keys,
            if self.plan.any_postponed {
                Some(&self.plan.postponed)
            } else {
                None
            },
            self.plan.reused_keys,
            self.plan.has_srf,
            self.outer,
            &mut |row, projected, keys| {
                if rebuilt.is_none() {
                    rebuilt = Some(encode_materialized_row(
                        scope, row, projected, keys, &layout, arena,
                    )?);
                }
                Ok(())
            },
        )?;
        Ok(rebuilt)
    }
}

/// A schema-only lookup for aggregate and grouped projections: it exposes the
/// scope's column *types* — so static type inference (e.g. `pg_typeof`) still
/// names a column's type when an aggregate over an empty or all-NULL group
/// yields NULL — while resolving no values. Value lookups fail exactly as an
/// empty row's would, so grouped columns still resolve through the group hook
/// and bare ungrouped references remain the same error.
pub(crate) struct ScopeSchema<'s, 'd>(pub(crate) &'s QueryScope<'d>);
impl<'a> ColumnLookup<'a> for ScopeSchema<'_, '_> {
    fn suggest_columns(
        &self,
        suggestion: &mut crate::sql::column_suggestion::ColumnSuggestion<'_>,
    ) {
        self.0.suggest_columns(suggestion);
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        crate::sql::exec::ColTypeResolver::column_meta(&super::ScopeCols(self.0), qualifier, name)
            .map_or(-1, |column| column.type_mod)
    }

    fn whole_row_field_metadata(
        &self,
        table: &str,
        index: usize,
        catalog: Option<&dyn super::super::eval::CatalogAccess>,
    ) -> Option<(crate::util::StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        let entry = self.0.qualified_star_entry(table, index).ok()?;
        match entry {
            super::scope::ResolvedColumn::Table(table, column) => {
                super::super::eval::stored_row_field_metadata(
                    self.0.defs.get(table)?.columns().get(column)?,
                    catalog,
                )
            }
            super::scope::ResolvedColumn::TableOid(_) => None,
            super::scope::ResolvedColumn::Merged(_) => Some((
                crate::util::StackStr::from_str(self.0.output_name(entry)),
                crate::sql::exec::StaticTypeMeta {
                    type_oid: self.0.output_type(entry).oid(),
                    ctype: self.0.output_type(entry),
                    type_mod: -1,
                    collation: self.0.output_collation(entry),
                },
            )),
        }
    }

    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        ColumnLookup::<'a>::resolve_column_type_unsuggested(self, qualifier, name)
            .map_err(|error| self.0.suggested(error, qualifier, name))
    }

    fn resolve_column_type_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        match self.0.find_column_unsuggested(qualifier, name) {
            Ok(column) => Ok(self.0.output_type(column)),
            Err(error) if qualifier.is_none() && error.sqlstate == sqlstate::UNDEFINED_COLUMN => {
                self.whole_row_type(name).ok_or(error)
            }
            Err(error) => Err(error),
        }
    }

    fn is_empty_scope(&self) -> bool {
        self.0.n == 0
    }

    fn lookup(&self, _qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::UNDEFINED_COLUMN,
            "column \"{}\" does not exist",
            name
        ))
    }
    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        match self.0.probe_column_result(qualifier, name) {
            Ok(entry) => Some(self.0.output_type(entry)),
            Err(error)
                if error.sqlstate == sqlstate::UNDEFINED_COLUMN
                    && qualifier.is_none()
                    && (self.0.using_alias(name).is_some() || self.0.source(name).is_ok()) =>
            {
                self.0.whole_row_type(name)
            }
            Err(_) => None,
        }
    }
    fn collation(&self, qualifier: Option<&str>, name: &str) -> Collation {
        self.0
            .probe_column(qualifier, name)
            .map(|entry| self.0.output_collation(entry))
            .unwrap_or(Collation::None)
    }
    fn column_user_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::storage::UserTypeName> {
        match self.0.probe_column(qualifier, name)? {
            super::scope::ResolvedColumn::Table(table, column) => {
                self.0.defs.get(table)?.columns.get(column)?.user_type
            }
            super::scope::ResolvedColumn::Merged(_) | super::scope::ResolvedColumn::TableOid(_) => {
                None
            }
        }
    }
    fn column_identity(&self, qualifier: Option<&str>, name: &str) -> Option<(u32, u32)> {
        match self.0.probe_column(qualifier, name)? {
            super::scope::ResolvedColumn::Table(t, c) => Some((t as u32, c as u32)),
            super::scope::ResolvedColumn::Merged(m) => Some((u32::MAX, m as u32)),
            super::scope::ResolvedColumn::TableOid(table) => Some((table as u32, u32::MAX)),
        }
    }
    fn whole_row_is_scalar(&self, table: &str) -> bool {
        self.0.func_scalar_type(table).is_some()
    }

    fn whole_row_type(&self, table: &str) -> Option<ColType> {
        self.0.whole_row_type(table)
    }
}

/// [`ScopeSchema`] over the first `visible` FROM items of a scope: what a
/// `LATERAL` item's body reads of the items to its left, never its own or a
/// later item's columns.
#[derive(Clone, Copy)]
pub(crate) struct ScopePrefix<'s, 'd> {
    pub(crate) scope: &'s QueryScope<'d>,
    pub(crate) visible: usize,
}

impl ScopePrefix<'_, '_> {
    fn whole(&self) -> bool {
        self.visible >= self.scope.n
    }

    fn entry(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<super::scope::ResolvedColumn, SqlError> {
        self.scope
            .find_column_among_unsuggested(self.visible, qualifier, name)
    }

    fn names_visible_item(&self, table: &str) -> bool {
        self.scope
            .source(table)
            .is_ok_and(|source| source.table < self.visible)
    }
}

impl<'a> ColumnLookup<'a> for ScopePrefix<'_, '_> {
    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        if self.whole() {
            return ColumnLookup::<'a>::column_type_mod(&ScopeSchema(self.scope), qualifier, name);
        }
        match self.entry(qualifier, name) {
            Ok(super::scope::ResolvedColumn::Table(table, column)) => self
                .scope
                .defs
                .get(table)
                .and_then(|definition| definition.columns.get(column))
                .map_or(-1, |column| column.type_mod),
            _ => -1,
        }
    }

    fn whole_row_field_metadata(
        &self,
        table: &str,
        index: usize,
        catalog: Option<&dyn super::super::eval::CatalogAccess>,
    ) -> Option<(crate::util::StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        if !self.whole() && !self.names_visible_item(table) {
            return None;
        }
        ColumnLookup::<'a>::whole_row_field_metadata(
            &ScopeSchema(self.scope),
            table,
            index,
            catalog,
        )
    }

    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        if self.whole() {
            return ColumnLookup::<'a>::resolve_column_type(
                &ScopeSchema(self.scope),
                qualifier,
                name,
            );
        }
        match self.entry(qualifier, name) {
            Ok(column) => Ok(self.scope.output_type(column)),
            Err(error)
                if qualifier.is_none()
                    && error.sqlstate == sqlstate::UNDEFINED_COLUMN
                    && self.names_visible_item(name) =>
            {
                self.scope
                    .whole_row_type(name)
                    .ok_or_else(|| self.scope.suggested(error, qualifier, name))
            }
            Err(error) => Err(self.scope.suggested(error, qualifier, name)),
        }
    }

    fn is_empty_scope(&self) -> bool {
        self.visible.min(self.scope.n) == 0
    }

    fn lookup(&self, _qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::UNDEFINED_COLUMN,
            "column \"{}\" does not exist",
            name
        ))
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        if self.whole() {
            return ColumnLookup::<'a>::col_type(&ScopeSchema(self.scope), qualifier, name);
        }
        match self.entry(qualifier, name) {
            Ok(entry) => Some(self.scope.output_type(entry)),
            Err(error)
                if error.sqlstate == sqlstate::UNDEFINED_COLUMN
                    && qualifier.is_none()
                    && self.names_visible_item(name) =>
            {
                self.scope.whole_row_type(name)
            }
            Err(_) => None,
        }
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> Collation {
        self.entry(qualifier, name)
            .ok()
            .map(|entry| self.scope.output_collation(entry))
            .unwrap_or(Collation::None)
    }

    fn column_user_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::storage::UserTypeName> {
        match self.entry(qualifier, name).ok()? {
            super::scope::ResolvedColumn::Table(table, column) => {
                self.scope.defs.get(table)?.columns.get(column)?.user_type
            }
            super::scope::ResolvedColumn::Merged(_) | super::scope::ResolvedColumn::TableOid(_) => {
                None
            }
        }
    }

    fn column_identity(&self, qualifier: Option<&str>, name: &str) -> Option<(u32, u32)> {
        match self.entry(qualifier, name).ok()? {
            super::scope::ResolvedColumn::Table(t, c) => Some((t as u32, c as u32)),
            super::scope::ResolvedColumn::Merged(m) => Some((u32::MAX, m as u32)),
            super::scope::ResolvedColumn::TableOid(table) => Some((table as u32, u32::MAX)),
        }
    }

    fn whole_row_is_scalar(&self, table: &str) -> bool {
        (self.whole() || self.names_visible_item(table))
            && self.scope.func_scalar_type(table).is_some()
    }

    fn whole_row_type(&self, table: &str) -> Option<ColType> {
        (self.whole() || self.names_visible_item(table))
            .then(|| self.scope.whole_row_type(table))
            .flatten()
    }
}

/// `postponed` marks output deferred until after sorting. Encoded rows append
/// raw source columns and source-presence flags starting at `raw_at`, after
/// the values of the sort `keys`. With `srf`, the postponed output includes
/// the set-returning items, which a `ProjectSet` above the sort expands.
pub(crate) struct PostponedProjection<'a> {
    postponed: [bool; MAX_PROJ],
    srf: bool,
    raw_at: usize,
    keys: &'a [&'a Expr<'a>],
}

impl<'a> PostponedProjection<'a> {
    fn new(
        postponed: [bool; MAX_PROJ],
        srf: bool,
        width: usize,
        order_exprs: &[Option<super::ResolvedSortKey<'a>>],
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let keys = arena
            .alloc_slice_with(order_exprs.len(), |index| {
                order_exprs[index].map_or(&Expr::Null, |key| key.expression)
            })
            .map_err(|_| arena_full())?;
        Ok(Self {
            postponed,
            srf,
            raw_at: width + order_exprs.len(),
            keys,
        })
    }

    /// Whether a `ProjectSet` above the sort expands the rows.
    pub(crate) fn expands(&self) -> bool {
        self.srf
    }
}

/// Runs `run` over a sorted row's saved source columns, with hooks that read
/// each sort key the row carries from it rather than evaluating it again,
/// as PostgreSQL's `setrefs` makes a post-sort projection reference the sort
/// input's columns. A postponed correlated subquery runs over the same row.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
fn with_sorted_row<'a, R>(
    bytes: &'a [u8],
    width: usize,
    d: &PostponedProjection<'a>,
    scope: &QueryScope<'a>,
    arena: &'a Arena,
    hooks: &EvalHooks<'_, 'a>,
    base: &SubqueryValues<'_, 'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
    run: impl FnOnce(&Chained<'_, 'a>, &EvalHooks<'_, 'a>) -> Result<R, SqlError>,
) -> Result<R, SqlError> {
    let raw_row = EncodedRawRow {
        scope,
        bytes,
        raw_at: d.raw_at,
        arena,
    };
    let _row_binding = super::subquery::bind_correlated_row(base, &raw_row, outer);
    let row = Chained {
        inner: &raw_row,
        outer,
    };
    let mut key_values = [Datum::Null; MAX_PROJ];
    for (index, value) in key_values.iter_mut().enumerate().take(d.keys.len()) {
        *value = crate::sql::exec::decode_projected_col_record(bytes, width + index, arena)?;
    }
    if hooks.group.is_none() && !d.keys.is_empty() {
        let keyed = EvalHooks {
            group: Some((
                d.keys,
                &key_values[..d.keys.len()],
                crate::sql::ast::GroupingSet::EMPTY,
            )),
            ..*hooks
        };
        run(&row, &keyed)
    } else {
        run(&row, hooks)
    }
}

/// The set-returning calls of a sorted row's postponed output, run once as
/// the `ProjectSet` above the sort reads the row; one call without them.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(crate) fn postponed_project_set<'a>(
    bytes: &'a [u8],
    width: usize,
    deferred: Option<&PostponedProjection<'a>>,
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    base: &SubqueryValues<'_, 'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<super::srf::ProjectSet<'a>, SqlError> {
    let Some(d) = deferred.filter(|d| d.srf) else {
        return Ok(super::srf::ProjectSet::single());
    };
    with_sorted_row(
        bytes,
        width,
        d,
        scope,
        arena,
        hooks,
        base,
        outer,
        |row, hooks| prepare_project_set(statement.items, storage, txid, arena, params, row, hooks),
    )
}

/// Fills `out` with an encoded row's visible columns, evaluating any postponed
/// projection items from the row's appended raw source columns, as call
/// `call` of the row's postponed set-returning output `set` (see
/// [`postponed_project_set`]). OFFSET rows and WITH TIES' first non-tied
/// lookahead are evaluated too; later rows are not.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(crate) fn finalize_projected_row<'a>(
    bytes: &'a [u8],
    width: usize,
    deferred: Option<&PostponedProjection<'a>>,
    set: (&super::srf::ProjectSet<'a>, usize),
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    base: &SubqueryValues<'_, 'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
    out: &mut [Datum<'a>; MAX_PROJ],
) -> Result<(), SqlError> {
    decode_formed_output(bytes, width, arena, out)?;
    let Some(d) = deferred else { return Ok(()) };
    let (set, call) = set;
    with_sorted_row(
        bytes,
        width,
        d,
        scope,
        arena,
        hooks,
        base,
        outer,
        |row, hooks| {
            let call_hooks;
            let hooks = if set.any {
                call_hooks = EvalHooks {
                    srf_index: Some(call),
                    project_sets: Some(set.values),
                    ..*hooks
                };
                &call_hooks
            } else {
                hooks
            };
            // `postponed` is indexed by item; wildcards (never postponed) advance
            // the output slot by their column count.
            let mut slot = 0usize;
            for (i, item) in statement.items.iter().enumerate() {
                match item {
                    SelectItem::Wildcard(_) => slot += scope.star_columns(),
                    SelectItem::TableWildcard(q) => {
                        slot += scope.qualified_star_columns(q)?;
                    }
                    SelectItem::RecordStar(base) => {
                        slot += record_star_width(base, Some(scope), outer, storage, txid, arena)?;
                    }
                    SelectItem::Expr { expression, .. } => {
                        if d.postponed[i] {
                            out[slot] = eval_full(expression, arena, params, row, hooks)?;
                        }
                        slot += 1;
                    }
                }
            }
            Ok(())
        },
    )
}

/// Materialized rows, visible width, postponed-projection plan, and the hidden
/// column at which physical source row identities begin.
type MaterializedSelect<'a> = (
    &'a [&'a [u8]],
    usize,
    Option<PostponedProjection<'a>>,
    usize,
);

/// Decodes the first `width` columns of the materialized output row `encoded`.
fn decode_formed_output<'a>(
    encoded: &'a [u8],
    width: usize,
    arena: &'a Arena,
    output: &mut [Datum<'a>; MAX_PROJ],
) -> Result<(), SqlError> {
    for (column, value) in output.iter_mut().enumerate().take(width) {
        *value = crate::sql::exec::decode_projected_col_record(encoded, column, arena)?;
    }
    Ok(())
}

type ExternalRowEmitter<'a> =
    dyn for<'row> FnMut(&[Datum<'row>], &[Option<u64>]) -> Result<bool, SqlError> + 'a;

#[derive(Clone, Copy)]
struct ReusedSortKey {
    item: usize,
    column: usize,
    key: usize,
}

pub(super) struct MaterializationPlan<'a> {
    n_order: usize,
    n_on: usize,
    n_keys: usize,
    width: usize,
    n_raw: usize,
    raw_columns: Option<super::scan::PaxReadDemand>,
    identities_at: usize,
    n_identities: usize,
    where_correlated: &'a [&'a Expr<'a>],
    where_in_scan: Option<&'a Expr<'a>>,
    order_exprs: [Option<super::ResolvedSortKey<'a>>; MAX_PROJ],
    key_collations: [Collation; MAX_PROJ],
    postponed: [bool; MAX_PROJ],
    any_postponed: bool,
    reused_keys: &'a [ReusedSortKey],
    has_srf: bool,
    /// Set-returning outputs run after the sort, a `ProjectSet` above it.
    postponed_srf: bool,
}

fn projected_collations<'a>(
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    statement: &Select<'a>,
    scope: &QueryScope<'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<[Collation; MAX_PROJ], SqlError> {
    let mut collations = [Collation::None; MAX_PROJ];
    let mut width = 0;
    for item in statement.items {
        let remaining = match item {
            SelectItem::Expr { .. } => 1,
            SelectItem::Wildcard(_) => scope.star_columns(),
            SelectItem::TableWildcard(qualifier) => scope.qualified_star_columns(qualifier)?,
            SelectItem::RecordStar(base) => {
                record_star_width(base, Some(scope), outer, storage, txid, arena)?
            }
        };
        if width + remaining > MAX_PROJ {
            return Err(sql_err!(
                sqlstate::TOO_MANY_COLUMNS,
                "target lists can have at most 1664 entries"
            ));
        }
        match item {
            SelectItem::Expr { expression, .. } => {
                collations[width] = scope.expression_collation(storage, arena, expression)?;
                width += 1;
            }
            SelectItem::Wildcard(_) => {
                for index in 0..scope.star_columns() {
                    collations[width] = scope.output_collation(scope.star_entry(index));
                    width += 1;
                }
            }
            SelectItem::TableWildcard(qualifier) => {
                for index in 0..scope.qualified_star_columns(qualifier)? {
                    collations[width] =
                        scope.output_collation(scope.qualified_star_entry(qualifier, index)?);
                    width += 1;
                }
            }
            SelectItem::RecordStar(base) => {
                crate::sql::exec::record_shape_metadata(
                    base,
                    &super::CatalogScopeCols {
                        scope,
                        outer,
                        storage,
                        txid,
                        arena,
                    },
                    |_, metadata| {
                        collations[width] = metadata.collation;
                        width += 1;
                    },
                )?;
            }
        }
    }
    Ok(collations)
}

/// DISTINCT over encoded rows; a stable sort keeps each group's first input
/// row, the representative PostgreSQL's hashed DISTINCT returns.
/// The distinct rows of a join's `DISTINCT` as PostgreSQL's planner plans
/// it, in the order its node returns them: a `HashAggregate`'s groups in
/// its `simplehash` table's order (`TupleHashTableHash` of the keys, each
/// group at its first row), or a `Unique` over the rows sorted by its keys
/// (`input_sort`: fully, or incrementally after its first keys), each run
/// of equal rows' first. Returns the rows kept, at the front of `rows`.
fn modeled_distinct<'a>(
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    rows: &mut [&'a [u8]],
    collations: &[Collation],
    group: super::index_paths::join_query::ModeledGroup<'_>,
    input_sort: Option<(f64, f64, u8)>,
) -> Result<usize, SqlError> {
    let held = arena.alloc_slice_copy(rows).map_err(|_| arena_full())?;
    // A `Unique` over a full `Sort` of the DISTINCT list: PostgreSQL's
    // tuplesort of the visible columns, charged as the rows arrive.
    if !group.hashed && matches!(input_sort, Some((_, _, 0))) {
        let mut columns = [0usize; MAX_PROJ];
        for (at, column) in columns.iter_mut().enumerate() {
            *column = at;
        }
        instrument::SortTuples::new(
            Some(
                &columns[..held
                    .first()
                    .map_or(0, |row| crate::sql::exec::projected_row_width(row))],
            ),
            0,
            false,
        )?
        .sort_rows(
            super::postgres_memory::SizeSource { storage, txid },
            arena,
            held,
            None,
            &mut |left, right| {
                for &(position, flags) in group.keys {
                    let ordering = compare_ordered_key(
                        storage,
                        txid,
                        collations[position],
                        (
                            flags & super::index_paths::joins::KEY_DESCENDING != 0,
                            flags & super::index_paths::joins::KEY_NULLS_FIRST != 0,
                        ),
                        crate::sql::exec::ProjectedValue::column(left, position),
                        crate::sql::exec::ProjectedValue::column(right, position),
                    )?;
                    if !ordering.is_eq() {
                        return Ok(ordering);
                    }
                }
                Ok(core::cmp::Ordering::Equal)
            },
        )?;
    }
    let held: &[&[u8]] = held;
    let same = |left: u32, right: u32| -> Result<bool, SqlError> {
        for &(position, _) in group.keys {
            if !compare_materialized_key(
                storage,
                txid,
                collations[position],
                crate::sql::exec::ProjectedValue::column(held[left as usize], position),
                crate::sql::exec::ProjectedValue::column(held[right as usize], position),
            )?
            .is_eq()
            {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let mut kept = 0usize;
    // A hashed `DISTINCT` whose hash table pos3ql does not replay (a key
    // type without a ported hash function, or no modelled table memory)
    // returns its rows in key order.
    if group.hashed
        && let Some(sizing) = group.hash_agg
    {
        // Each row's hash: its keys' hashes, each earlier one rotated left
        // a bit, a null key hashing to zero (`ExecBuildHash32FromAttrs`).
        let hashes = arena
            .alloc_slice_with(held.len(), |_| 0u32)
            .map_err(|_| arena_full())?;
        let mut hashable = true;
        'rows: for (hash, row) in hashes.iter_mut().zip(held.iter()) {
            let mut combined = 0u32;
            for &(position, _) in group.keys {
                combined = combined.rotate_left(1);
                let value = crate::sql::exec::decode_projected_col_record(row, position, arena)?;
                if !matches!(value, Datum::Null) {
                    let Some(key) = super::join_exec::key_hash(&value, storage, txid, arena)?
                    else {
                        hashable = false;
                        break 'rows;
                    };
                    combined ^= key;
                }
            }
            *hash = super::simplehash::murmur32(combined);
        }
        if hashable {
            let lens = arena
                .alloc_slice_with(held.len(), |_| 0usize)
                .map_err(|_| arena_full())?;
            for (length, row) in lens.iter_mut().zip(held.iter()) {
                *length = super::postgres_memory::projected_tuple_len(None, row, None);
            }
            let order = arena
                .alloc_slice_with(held.len(), |_| 0u32)
                .map_err(|_| arena_full())?;
            let (count, _) = super::hashagg::hashed_row_order(
                storage.plan_build(),
                sizing,
                hashes,
                lens,
                |left, right| same(left as u32, right as u32),
                order,
            )?;
            let firsts = &order[..count];
            for &row in firsts {
                rows[kept] = held[row as usize];
                kept += 1;
            }
            return Ok(kept);
        }
    }
    let compare = &mut |left: u32, right: u32| -> Result<core::cmp::Ordering, SqlError> {
        for &(position, flags) in group.keys {
            let ordering = compare_ordered_key(
                storage,
                txid,
                collations[position],
                (
                    flags & super::index_paths::joins::KEY_DESCENDING != 0,
                    flags & super::index_paths::joins::KEY_NULLS_FIRST != 0,
                ),
                crate::sql::exec::ProjectedValue::column(held[left as usize], position),
                crate::sql::exec::ProjectedValue::column(held[right as usize], position),
            )?;
            if !ordering.is_eq() {
                return Ok(ordering);
            }
        }
        Ok(core::cmp::Ordering::Equal)
    };
    let input = arena
        .alloc_slice_with(held.len(), |at| at as u32)
        .map_err(|_| arena_full())?;
    let order: &[u32] = match input_sort {
        None if group.hashed => {
            crate::util::try_sort_unstable_by(input, |&left, &right| compare(left, right))?;
            input
        }
        None => input,
        // Sorted above, in `held` itself.
        Some((_, _, 0)) => input,
        Some((_, _, presorted)) => {
            let prefix = &group.keys[..usize::from(presorted)];
            let scratch = arena
                .alloc_slice_with(held.len() * 2, |_| 0u32)
                .map_err(|_| arena_full())?;
            let out = arena
                .alloc_slice_with(held.len(), |_| 0u32)
                .map_err(|_| arena_full())?;
            crate::sql::pg_qsort::pg_incremental_sort(
                input,
                scratch,
                out,
                None,
                &mut |left, right| {
                    for &(position, _) in prefix {
                        if !compare_materialized_key(
                            storage,
                            txid,
                            collations[position],
                            crate::sql::exec::ProjectedValue::column(held[left as usize], position),
                            crate::sql::exec::ProjectedValue::column(
                                held[right as usize],
                                position,
                            ),
                        )?
                        .is_eq()
                        {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                },
                compare,
                &mut |_, _, _| Ok(()),
            )?;
            out
        }
    };
    let mut last = None::<u32>;
    for &at in order {
        if let Some(previous) = last
            && same(previous, at)?
        {
            continue;
        }
        rows[kept] = held[at as usize];
        kept += 1;
        last = Some(at);
    }
    Ok(kept)
}

/// Fails when a text column of any row cannot be compared under its
/// collation.
pub(super) fn validate_row_collations(
    storage: &Storage,
    rows: &[&[u8]],
    width: usize,
    collations: &[Collation],
) -> Result<(), SqlError> {
    for row in rows {
        for (index, &collation) in collations.iter().take(width).enumerate() {
            storage.validate_text_collation(
                collation,
                &crate::sql::exec::decode_projected_pub(row, index),
            )?;
        }
    }
    Ok(())
}

fn sort_dedup_collated(
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    rows: &mut [&[u8]],
    width: usize,
    collations: &[Collation],
) -> Result<usize, SqlError> {
    validate_row_collations(storage, rows, width, collations)?;
    let compare = |left: &[u8], right: &[u8]| {
        for (index, &collation) in collations.iter().take(width).enumerate() {
            let ordering = compare_materialized_key(
                storage,
                txid,
                collation,
                crate::sql::exec::ProjectedValue::column(left, index),
                crate::sql::exec::ProjectedValue::column(right, index),
            )?;
            if !ordering.is_eq() {
                return Ok(ordering);
            }
        }
        Ok(core::cmp::Ordering::Equal)
    };
    crate::mem::arena::try_stable_sort_via(
        arena,
        rows,
        |left, right| compare(left, right),
        |_| arena_full(),
    )?;
    let mut unique = 0;
    for index in 0..rows.len() {
        if index == 0 || !compare(rows[index - 1], rows[index])?.is_eq() {
            rows[unique] = rows[index];
            unique += 1;
        }
    }
    Ok(unique)
}

pub(super) fn prepare_materialization<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    correlated: &'a [&'a Expr<'a>],
    outer: Option<&dyn ColumnLookup<'a>>,
    arena: &'a Arena,
) -> Result<MaterializationPlan<'a>, SqlError> {
    let n_order = statement.order_by.len();
    let n_on = statement.distinct_on.len();
    let where_correlated = correlated_in_expression(statement.where_clause, correlated, arena)?;
    let where_in_scan = correlated_scan_conjuncts(statement.where_clause, where_correlated, arena)?;

    if n_order + n_on > MAX_PROJ {
        return Err(sql_err!(sqlstate::TOO_MANY_COLUMNS, "too many columns"));
    }
    let mut order_exprs: [Option<super::ResolvedSortKey<'a>>; MAX_PROJ] = [None; MAX_PROJ];
    let mut key_collations = [Collation::None; MAX_PROJ];
    for (key, order) in statement.order_by.iter().enumerate() {
        let resolved = super::resolve_sort_key(
            order.expression,
            statement.items,
            scope,
            arena,
            storage,
            txid,
            &order_exprs[..key],
            outer,
        )?;
        key_collations[key] = scope.expression_collation(storage, arena, resolved.expression)?;
        order_exprs[key] = Some(resolved);
    }
    for (index, on) in statement.distinct_on.iter().enumerate() {
        let resolved = super::resolve_distinct_on_key(
            on,
            statement.items,
            scope,
            arena,
            storage,
            txid,
            &order_exprs[..n_order + index],
            outer,
        )?;
        key_collations[n_order + index] =
            scope.expression_collation(storage, arena, resolved.expression)?;
        order_exprs[n_order + index] = Some(resolved);
    }
    let n_keys = n_order + n_on;
    let mut order_targets = [&Expr::Null; MAX_PROJ];
    for (target, key) in order_targets.iter_mut().zip(&order_exprs[..n_keys]) {
        *target = key.expect("resolved").expression;
    }
    check_distinct_on_order(
        &order_targets[..n_order],
        &order_targets[n_order..n_keys],
        statement.distinct_on,
    )?;
    if statement.distinct && n_on == 0 {
        for (expression, written) in order_exprs.iter().take(n_order).zip(statement.order_by) {
            let target = expression.expect("resolved").expression;
            let in_list = statement.items.iter().any(|item| {
                matches!(item, SelectItem::Expr { expression, .. } if **expression == *target)
            });
            if !in_list {
                return Err(super::distinct_order_key_missing(written.expression));
            }
        }
    }

    let listed_srf = has_project_set(statement.items, storage, txid);
    let mut reused_keys = ArenaList::new(arena);
    let mut width = 0usize;
    for (index, item) in statement.items.iter().enumerate() {
        if !listed_srf
            && statement.items.len() <= MAX_PROJ
            && (!statement.distinct || n_on > 0)
            && let SelectItem::Expr { expression, .. } = item
            && let super::SortProjection::Reuse(key) =
                super::sort_projection(expression, width, &order_exprs[..n_keys])
        {
            reused_keys
                .push(ReusedSortKey {
                    item: index,
                    column: width,
                    key,
                })
                .map_err(|_| arena_full())?;
        }
        width += match item {
            SelectItem::Wildcard(_) => scope.star_columns(),
            SelectItem::TableWildcard(qualifier) => scope.qualified_star_columns(qualifier)?,
            SelectItem::RecordStar(base) => {
                record_star_width(base, Some(scope), outer, storage, txid, arena)?
            }
            SelectItem::Expr { .. } => 1,
        };
    }

    // `make_sort_input_target`: an output with no sort-group reference (not
    // an `ORDER BY` or `DISTINCT ON` key) may run after the sort, and after
    // `DISTINCT ON` keeps each first row. Set-returning outputs run there,
    // in a `ProjectSet` above the sort, unless a sort key returns a set too.
    let defer_allowed =
        n_order > 0 && (!statement.distinct || n_on > 0) && statement.items.len() <= MAX_PROJ;
    let postponed_srf = defer_allowed
        && listed_srf
        && !order_exprs[..n_keys].iter().any(|key| {
            key.is_some_and(|key| {
                super::srf::expression_has_project_set(key.expression, storage, txid)
            })
        });
    // Without postponed sets, set-returning outputs expand before the sort.
    let has_srf = listed_srf && !postponed_srf;
    let mut postponed = [false; MAX_PROJ];
    let mut any_postponed = false;
    let mut raw_needed = false;
    if defer_allowed {
        let schema = ScopeSchema(scope);
        let row = Chained {
            inner: &schema,
            outer,
        };
        let catalog = super::storage_catalog(storage, arena, txid);
        let columns = crate::sql::eval::RuntimeColumnTypes {
            row: &row,
            catalog: Some(&catalog),
        };
        for (index, item) in statement.items.iter().enumerate() {
            let SelectItem::Expr { expression, .. } = item else {
                continue;
            };
            let ordered_by = order_exprs[..n_keys]
                .iter()
                .any(|order| order.is_some_and(|target| *target.expression == **expression));
            if ordered_by {
                continue;
            }
            let returns_set = super::srf::expression_has_project_set(expression, storage, txid);
            if returns_set && !postponed_srf {
                continue;
            }
            let properties = super::predicate_safety::expression_properties(
                expression,
                &columns,
                storage,
                txid,
                super::predicate_safety::AnalysisStage::RuntimeProjection,
                arena,
            )?;
            if returns_set
                || super::plan::volatile_output(expression, properties.volatile, storage, txid)
                || super::plan::sorted_expensive(statement, expression, scope, storage, txid, arena)
            {
                postponed[index] = true;
                any_postponed = true;
                // A correlated subquery reads the row's columns too.
                raw_needed |= properties.columns || !correlated.is_empty();
            }
        }
    }
    let locking = !statement.locking.is_empty();
    let raw_columns = if locking {
        // A locked row whose latest version replaced the one read is
        // evaluated again from its sources, so rows keep every observed
        // source column.
        let from = statement
            .from
            .as_ref()
            .ok_or_else(|| sql_err!(sqlstate::INTERNAL_ERROR, "locked query has no source"))?;
        Some(observed_source_columns(
            statement,
            scope,
            from,
            &order_exprs,
            n_keys,
        ))
    } else if raw_needed {
        let expressions = arena
            .alloc_slice_with(statement.items.len(), |_| &Expr::Null)
            .map_err(|_| arena_full())?;
        let mut count = 0usize;
        for (item, postponed) in statement.items.iter().zip(postponed.iter()) {
            if *postponed && let SelectItem::Expr { expression, .. } = item {
                expressions[count] = expression;
                count += 1;
            }
        }
        let from = statement.from.as_ref().ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "materialized projection has no source"
            )
        })?;
        Some(pax_column_demand(scope, from, &expressions[..count]))
    } else {
        None
    };
    // Presence is independent of field NULLs, including zero-column rows.
    let n_raw = if raw_needed || locking {
        scope.stored_columns() + scope.n
    } else {
        0
    };
    let n_identities = if statement.locking.is_empty() {
        0
    } else {
        scope.n
    };
    let identities_at = width + n_keys + n_raw;
    Ok(MaterializationPlan {
        n_order,
        n_on,
        n_keys,
        width,
        n_raw,
        raw_columns,
        identities_at,
        n_identities,
        where_correlated,
        where_in_scan,
        order_exprs,
        key_collations,
        postponed,
        any_postponed,
        reused_keys: reused_keys.as_slice(),
        has_srf,
        postponed_srf,
    })
}

/// The physical PAX columns a materialization can observe.
///
/// Postponed expressions and correlated predicates are evaluated outside the
/// direct scan, but their source-column dependencies remain statically known
/// and belong in the same physical proof.
fn materialization_pax_columns<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    plan: &MaterializationPlan<'a>,
) -> super::scan::PaxReadDemand {
    observed_source_columns(statement, scope, from, &plan.order_exprs, plan.n_keys)
}

/// The source columns a query's projection, WHERE, and sort keys observe.
fn observed_source_columns<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    order_exprs: &[Option<super::ResolvedSortKey<'a>>; MAX_PROJ],
    n_keys: usize,
) -> super::scan::PaxReadDemand {
    if statement
        .items
        .iter()
        .any(|item| matches!(item, SelectItem::Wildcard(_) | SelectItem::TableWildcard(_)))
    {
        return super::scan::PaxReadDemand::full_row(
            super::scan::PaxFullRowReason::WildcardProjection,
        );
    }
    let mut expressions = [&Expr::Null; MAX_PROJ * 2 + 1];
    if statement.items.len() + 1 + n_keys > expressions.len() {
        return super::scan::PaxReadDemand::full_row(
            super::scan::PaxFullRowReason::WildcardProjection,
        );
    }
    let mut count = 0usize;
    for item in statement.items {
        match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                expressions[count] = expression;
                count += 1;
            }
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => {
                unreachable!("returned above")
            }
        }
    }
    if let Some(predicate) = statement.where_clause {
        expressions[count] = predicate;
        count += 1;
    }
    for expression in order_exprs.iter().take(n_keys) {
        expressions[count] = expression.expect("resolved").expression;
        count += 1;
    }
    let demand = pax_column_demand(scope, from, &expressions[..count]);
    // A pulled-up LATERAL subquery's recheck finds its source row again from
    // every value it produced. The grants still cover the written references.
    if scope.lateral[..scope.n].iter().any(|&lateral| lateral) {
        demand.decode_full(super::scan::PaxFullRowReason::RetainedJoinRow)
    } else {
        demand
    }
}

/// The row-producing half of DISTINCT / ORDER BY execution: materialize
/// projected rows (with hidden ORDER BY key columns), dedupe on the visible
/// prefix for DISTINCT, and sort by the hidden keys. Returns `(rows, width)`;
/// the caller pages with LIMIT/OFFSET and emits. Shared by the wire path
/// (`materialized_select`) and the row-source path (`select_into_rows`).
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(crate) fn materialized_rows<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    correlated: &'a [&'a Expr<'a>],
    base: &SubqueryValues<'_, 'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
    rank_window: Option<usize>,
    lock_window: Option<u64>,
    stages: &instrument::Stages,
    planned: &PlannedJoin<'a>,
) -> Result<MaterializedSelect<'a>, SqlError> {
    let plan = prepare_materialization(storage, txid, statement, scope, correlated, outer, arena)?;
    // A limit counts the rows a postponed `ProjectSet` returns, so it cannot
    // bound the sort below it.
    let rank_window = rank_window.filter(|_| !plan.postponed_srf);
    let visible_collations = projected_collations(storage, txid, arena, statement, scope, outer)?;
    let pax_columns = materialization_pax_columns(statement, scope, from, &plan);
    let MaterializationPlan {
        n_order,
        n_on,
        n_keys,
        width,
        n_raw,
        raw_columns,
        identities_at,
        n_identities,
        where_correlated,
        where_in_scan,
        order_exprs,
        key_collations,
        postponed,
        any_postponed,
        reused_keys,
        has_srf,
        postponed_srf,
    } = plan;
    let ordered_candidates = if !statement.distinct
        && statement.distinct_on.is_empty()
        && n_order > 0
        && n_keys == n_order
        && correlated.is_empty()
        && !has_srf
        && !postponed_srf
        && scope.n == 1
        && from.joins.is_empty()
        && from.base.sample.is_none()
    {
        match super::scan::ordered_index_access_plan(
            storage,
            scope,
            txid,
            from,
            where_in_scan,
            statement.items,
            statement.order_by,
            arena,
            outer,
        )? {
            Some(ordered) => super::scan::ordered_indexed_candidates(
                storage,
                scope,
                txid,
                ordered,
                rank_window.filter(|_| {
                    where_in_scan.is_none() && !statement.with_ties && statement.locking.is_empty()
                }),
                arena,
                params,
                hooks,
            )?,
            None => None,
        }
    } else {
        None
    };

    // A join PostgreSQL's join search plans runs that plan: rows it returns
    // in the query's order need no sort, and its sort sorts as
    // PostgreSQL's does.
    let modeled = if outer.is_none()
        && (n_order > 0 || (statement.distinct && n_on == 0))
        && ordered_candidates.is_none()
    {
        planned.get(storage, txid, statement, scope, params, arena)?
    } else {
        None
    };
    let join_sort = modeled.as_ref().map(|model| model.plan.upper.sort);
    // A limit bounds the sort, which a join's modeled `DISTINCT` and a
    // one-table hashed one run below.
    let sort_bounded = n_on == 0
        && (!statement.distinct
            || modeled
                .as_ref()
                .and_then(|model| model.group)
                .is_some_and(|group| group.distinct)
            || (modeled.is_none()
                && n_order > 0
                && matches!(
                    super::group::hashed_distinct_plan(storage, scope, txid, statement, arena)?,
                    Some(super::group::DistinctPlan::Hashed { .. })
                )));
    let join_presorted = join_sort.is_some_and(|sort| sort.is_none());
    let stored_width = width + n_keys + n_raw + n_identities;
    let mut rows = ArenaList::new_persistent(arena);
    // Rows read in scan order under a limit are locked as the scan returns
    // them, and the scan stops once the limit has its rows, as PostgreSQL's
    // `LockRows` pulls only the rows its `Limit` reads.
    let mut lock_pass = match lock_window {
        Some(window) => Some((
            LockedRowRecheck::new(
                storage, txid, statement, scope, from, correlated, base, params, hooks, outer,
                arena,
            )?,
            arena
                .alloc_slice_with(scope.n, |_| None)
                .map_err(|_| arena_full())?,
            window,
        )),
        None => None,
    };
    let mut locked = 0u64;
    // Rows an index returns in the query's order need no sort: under a
    // limit the scan stops once the limit has its rows, as PostgreSQL's
    // `Limit` stops pulling from the index scan.
    let scan_window = rank_window.filter(|_| {
        (ordered_candidates.is_some() || join_presorted)
            && lock_pass.is_none()
            && !any_postponed
            && !statement.distinct
    });
    // A sort under a limit that its input reaches unsorted keeps only the
    // rows the limit returns once it forms its heap.
    let streamed_bound = rank_window.filter(|&bound| {
        bound > 0
            && sort_bounded
            && n_order > 0
            && n_on == 0
            && !statement.distinct
            && ordered_candidates.is_none()
            && !join_presorted
            && join_sort
                .flatten()
                .is_none_or(|(_, _, presorted)| presorted == 0)
            && lock_pass.is_none()
    });
    let mut sort_columns = [0usize; MAX_PROJ];
    let sort_column_count = super::postgres_sort_columns(
        width,
        statement.items,
        &order_exprs[..n_keys],
        &mut sort_columns,
    );
    let streamed_tuples = match streamed_bound {
        Some(_) => Some(
            instrument::SortTuples::new(
                Some(&sort_columns[..sort_column_count]),
                n_identities,
                true,
            )?
            .computed(super::sole_item_computed(statement.items)),
        ),
        None => None,
    };
    let mut streamed = streamed_tuples
        .as_ref()
        .zip(streamed_bound)
        .map(|(tuples, bound)| {
            super::bounded_sort::BoundedSort::new(
                tuples,
                super::postgres_memory::SizeSource { storage, txid },
                bound,
                width,
                arena,
            )
        });
    let mut streamed_compare = |a: &[u8], b: &[u8]| {
        compare_materialized_rows(
            storage,
            txid,
            &key_collations,
            statement,
            width,
            n_order,
            n_on,
            false,
            a,
            b,
        )
    };
    // Whether rows encode into the arena's front, which the streamed sort
    // rewinds after taking each row.
    let front = core::cell::Cell::new(false);
    let streams = streamed.is_some();
    let source_columns = scope.stored_columns();
    let mut projection_buffers = ProjectionBuffers::new();
    // Evaluate each projection once, in scan order. Encoded rows and their
    // references survive the scan's per-row scratch rewinds in the arena tail.
    // `top` is the first sort key of the streamed sort's formed heap's
    // greatest row: a row whose keys are not less than its keys is one the
    // sort would discard, so it is dropped before its encoding.
    let mut encode_into = |row: &JoinRow<'_, 'a, '_>,
                           rows: &mut ArenaList<'a, &'a [u8]>,
                           scan_window: Option<usize>,
                           top: Option<ProjectedValue<'_>>| {
        for_each_materialized_projection(
            &mut projection_buffers,
            storage,
            scope,
            statement,
            row,
            txid,
            arena,
            params,
            hooks,
            base,
            where_correlated,
            &order_exprs,
            n_keys,
            if any_postponed {
                Some(&postponed)
            } else {
                None
            },
            reused_keys,
            has_srf,
            outer,
            &mut |row, projected, keys| {
                // The streamed sort compares each row as it arrives, so its
                // keys must be comparable under their collations first.
                if streams {
                    for (key, &collation) in key_collations.iter().enumerate().take(n_keys) {
                        storage.validate_text_collation(collation, &keys[key])?;
                    }
                }
                if let Some(top) = top {
                    let length = crate::sql::exec::projected_row_len(keys)?;
                    let incoming = arena
                        .alloc_slice_with(length, |_| 0u8)
                        .map_err(|_| arena_full())?;
                    crate::sql::exec::encode_projected_into(keys, incoming)?;
                    if compare_order_by_keys(
                        storage,
                        txid,
                        &key_collations,
                        statement,
                        top,
                        crate::sql::exec::ProjectedValue::column(incoming, 0),
                    )?
                    .is_le()
                    {
                        return Ok(());
                    }
                }
                let output = encode_materialized_row_in(
                    scope,
                    row,
                    projected,
                    keys,
                    &MaterializedLayout {
                        width,
                        n_keys,
                        identities_at,
                        stored_width,
                        raw_columns: raw_columns.as_ref(),
                        source_columns,
                    },
                    !front.get(),
                    arena,
                )?;
                let output = match lock_pass.as_mut() {
                    Some((recheck, rowids, _)) => {
                        decode_source_rowids(output, identities_at, n_identities, rowids)?;
                        match recheck
                            .lock(storage, txid, output, rowids, arena)?
                            .row(output)
                        {
                            Some(row) => {
                                locked += 1;
                                row
                            }
                            None => return Ok(()),
                        }
                    }
                    None => output,
                };
                rows.push(output).map_err(|_| arena_full())?;
                Ok(())
            },
        )?;
        Ok(lock_pass
            .as_ref()
            .is_none_or(|(_, _, window)| locked < *window)
            && scan_window.is_none_or(|window| rows.len() < window))
    };
    // An incremental sort under a limit reads its input only until it has
    // returned the limit's rows: under `EXPLAIN ANALYZE` a first pass that
    // nothing counts finds how many rows that is, and the counted pass stops
    // the join there.
    let scan_window = match (modeled.as_ref(), join_sort.flatten()) {
        (Some(model), Some((_, _, presorted)))
            if presorted > 0 && rank_window.is_some() && stages.sort.measured() =>
        {
            let mut probe = ArenaList::new_persistent(arena);
            {
                let _uncounted = instrument::suspend();
                super::join_exec::run_modeled(
                    storage,
                    scope,
                    txid,
                    model,
                    arena,
                    params,
                    hooks,
                    &mut |row| encode_into(row, &mut probe, None, None),
                )?;
            }
            let held = probe.borrowed_slice();
            let prefix = &model.sort_items[..usize::from(presorted)];
            let input = arena
                .alloc_slice_with(held.len(), |at| at as u32)
                .map_err(|_| arena_full())?;
            let scratch = arena
                .alloc_slice_with(held.len() * 2, |_| 0u32)
                .map_err(|_| arena_full())?;
            let out = arena
                .alloc_slice_with(held.len(), |_| 0u32)
                .map_err(|_| arena_full())?;
            // How many rows it reads depends on its batches' sizes, not on
            // the order it sorts them in.
            let (_, consumed) = crate::sql::pg_qsort::pg_incremental_sort(
                input,
                scratch,
                out,
                rank_window,
                &mut |a, b| {
                    for &item in prefix {
                        let key = usize::from(item);
                        let left =
                            crate::sql::exec::ProjectedValue::column(held[a as usize], width + key);
                        let right =
                            crate::sql::exec::ProjectedValue::column(held[b as usize], width + key);
                        if !compare_materialized_key(
                            storage,
                            txid,
                            key_collations[key],
                            left,
                            right,
                        )?
                        .is_eq()
                        {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                },
                &mut |a, b| Ok(a.cmp(&b)),
                &mut |_, _, _| Ok(()),
            )?;
            Some(consumed)
        }
        _ => scan_window,
    };
    let mut pending = ArenaList::new_persistent(arena);
    let mut encode = |row: &JoinRow<'_, 'a, '_>| {
        let Some(sort) = streamed.as_mut() else {
            return encode_into(row, &mut rows, scan_window, None);
        };
        // The row's projection scratch, and its encoding once the heap
        // copies the rows it keeps, are rewound after the sort takes it.
        let mark = arena.mark();
        front.set(sort.heap_formed());
        let more = encode_into(row, &mut pending, None, sort.top())?;
        for at in 0..pending.len() {
            let output: &'a [u8] = pending.borrowed_slice()[at];
            sort.push(output, &mut streamed_compare)?;
        }
        pending.truncate(0);
        // SAFETY: the sort copied each row it keeps past its heap's
        // forming, and earlier rows are in the arena's tail.
        unsafe { arena.rewind_to(mark) };
        Ok(more)
    };
    if let Some(model) = modeled.as_ref() {
        super::join_exec::run_modeled(
            storage,
            scope,
            txid,
            model,
            arena,
            params,
            hooks,
            &mut |row| encode(row),
        )?;
    } else if let Some(indexed) = ordered_candidates.as_ref() {
        scan_source_recycling_with_indexed_candidates(
            storage,
            scope,
            from,
            txid,
            where_in_scan,
            arena,
            params,
            hooks,
            outer,
            pax_columns,
            indexed,
            &mut encode,
        )?;
    } else {
        scan_source_recycling_with_pax_columns(
            storage,
            scope,
            from,
            txid,
            where_in_scan,
            arena,
            params,
            hooks,
            outer,
            pax_columns,
            &mut encode,
        )?;
    }
    let (rows, streamed_space) = match streamed {
        Some(sort) => {
            let (rows, space) = sort.finish(&mut streamed_compare)?;
            (rows, Some(space))
        }
        None => (rows.into_mut_slice().map_err(|_| arena_full())?, None),
    };

    // Plain DISTINCT dedups on the visible prefix before the ORDER BY sort.
    // DISTINCT ON dedups on its keys *after* the sort (below), so the first
    // row per key in ORDER BY order survives.
    let mut live = rows.len();
    let scanned = live;
    // A one-table `DISTINCT` PostgreSQL hashes, whose rows reach an
    // `ORDER BY`'s sort in the hash table's order.
    let mut hashed_distinct = false;
    if statement.distinct && n_on == 0 {
        super::group::record_distinct_hash_memory(
            stages.unique,
            &[&rows[..]],
            width,
            storage,
            txid,
            arena,
        )?;
        live = match modeled
            .as_ref()
            .and_then(|model| model.group)
            .filter(|group| group.distinct)
        {
            Some(group) => modeled_distinct(
                storage,
                txid,
                arena,
                rows,
                &visible_collations,
                group,
                modeled
                    .as_ref()
                    .and_then(|model| model.plan.upper.group)
                    .and_then(|chosen| chosen.input_sort),
            )?,
            None => {
                match super::group::hashed_distinct_rows(
                    storage,
                    scope,
                    txid,
                    statement,
                    arena,
                    rows,
                    &visible_collations,
                )? {
                    Some(hashed) => {
                        hashed_distinct = true;
                        hashed
                    }
                    None => {
                        sort_dedup_collated(storage, txid, arena, rows, width, &visible_collations)?
                    }
                }
            }
        };
    }
    let rows = &mut rows[..live];

    // Sort by ORDER BY (a stable sort so DISTINCT ON without ORDER BY keeps
    // the first-scanned row per key). For DISTINCT ON the ON keys are appended
    // ascending as a tiebreak — a no-op when ORDER BY already begins with them
    // (as PostgreSQL requires), but it groups equal keys when ORDER BY is
    // absent so the run dedup below works.
    if let Some(space) = streamed_space {
        stages.sort.sorted(space);
    } else if (n_order > 0 && ordered_candidates.is_none() && !join_presorted) || n_on > 0 {
        for row in rows.iter() {
            for (key, &collation) in key_collations.iter().enumerate().take(n_keys) {
                storage.validate_text_collation(
                    collation,
                    &crate::sql::exec::decode_projected_pub(row, width + key),
                )?;
            }
        }
        let compare = |a: &&[u8], b: &&[u8]| {
            compare_materialized_rows(
                storage,
                txid,
                &key_collations,
                statement,
                width,
                n_order,
                n_on,
                // A sorted `DISTINCT`'s sort keys are the `ORDER BY` items,
                // then the rest of the output columns
                // (`transformDistinctClause`); a hashed one's rows reach the
                // sort in the hash table's order.
                statement.distinct
                    && n_on == 0
                    && !hashed_distinct
                    && !modeled
                        .as_ref()
                        .and_then(|model| model.group)
                        .is_some_and(|group| group.distinct && group.hashed),
                a,
                b,
            )
        };
        let mut columns = [0usize; MAX_PROJ];
        let count = super::postgres_sort_columns(
            width,
            statement.items,
            &order_exprs[..n_keys],
            &mut columns,
        );
        // A limit directly over the sort bounds it: like PostgreSQL's, past
        // twice the bound it keeps only a heap of the rows the limit
        // returns.
        let bounded = rank_window.filter(|_| sort_bounded);
        // The tuples PostgreSQL's sort holds: the output columns, the keys
        // that are not among them and the row identities a lock reads.
        let tuples =
            instrument::SortTuples::new(Some(&columns[..count]), n_identities, bounded.is_some())?
                .computed(super::sole_item_computed(statement.items));
        // An incremental sort's batches, which it reports instead of one
        // sort's method and memory.
        let mut incremental: Option<instrument::IncrementalGroups> = None;
        let incremental_sort = join_sort
            .flatten()
            .is_some_and(|(_, _, presorted)| presorted > 0);
        let mut space = None;
        match join_sort.flatten() {
            // An incremental sort's input is ordered by the keys
            // its first sort items order.
            Some((_, _, presorted)) if presorted > 0 => {
                let order = arena
                    .alloc_slice_with(rows.len(), |at| at as u32)
                    .map_err(|_| arena_full())?;
                let held: &[&[u8]] = rows;
                let model = modeled.as_ref().expect("a modeled join");
                let prefix = &model.sort_items[..usize::from(presorted)];
                let input = arena
                    .alloc_slice_with(held.len(), |at| at as u32)
                    .map_err(|_| arena_full())?;
                let scratch = arena
                    .alloc_slice_with(held.len() * 2, |_| 0u32)
                    .map_err(|_| arena_full())?;
                let kept = crate::sql::pg_qsort::pg_incremental_sort(
                    input,
                    scratch,
                    order,
                    bounded,
                    &mut |a, b| {
                        for &item in prefix {
                            let key = usize::from(item);
                            let left = crate::sql::exec::ProjectedValue::column(
                                held[a as usize],
                                width + key,
                            );
                            let right = crate::sql::exec::ProjectedValue::column(
                                held[b as usize],
                                width + key,
                            );
                            if !compare_materialized_key(
                                storage,
                                txid,
                                key_collations[key],
                                left,
                                right,
                            )?
                            .is_eq()
                            {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    },
                    &mut |a, b| compare(&held[a as usize], &held[b as usize]),
                    // Each batch's sort reports the memory it held,
                    // as a tuplesort of its rows in arrival order.
                    &mut |prefix, batch, sort_bound| {
                        if !stages.sort.measured() {
                            return Ok(());
                        }
                        let batch_rows = arena
                            .alloc_slice_with(batch.len(), |at| held[batch[at] as usize])
                            .map_err(|_| arena_full())?;
                        let groups: &mut instrument::IncrementalGroups =
                            incremental.get_or_insert_with(Default::default);
                        let kind = if prefix {
                            &mut groups.presorted
                        } else {
                            &mut groups.full
                        };
                        let space = match sort_bound {
                            Some(sort_bound) => instrument::SortSpace::postgres_top_n(
                                super::postgres_memory::SizeSource { storage, txid },
                                batch_rows,
                                Some(&columns[..count]),
                                n_identities,
                                sort_bound,
                                arena,
                                compare,
                                super::sole_item_computed(statement.items),
                                Some(&mut kind.array_kept),
                            )?,
                            None => instrument::SortSpace::postgres_locking(
                                super::postgres_memory::SizeSource { storage, txid },
                                batch_rows,
                                Some(&columns[..count]),
                                n_identities,
                                bounded.is_some(),
                                super::sole_item_computed(statement.items),
                                Some(&mut kind.array_kept),
                            )?,
                        };
                        kind.add_sorted(space);
                        Ok(())
                    },
                )?
                .0;
                let sorted = arena
                    .alloc_slice_with(kept, |at| held[order[at] as usize])
                    .map_err(|_| arena_full())?;
                rows[..kept].copy_from_slice(sorted);
            }
            // Every other sort is PostgreSQL's tuplesort, charged tuple by
            // tuple as the rows arrive.
            _ => {
                let (_, sorted) = tuples.sort_rows(
                    super::postgres_memory::SizeSource { storage, txid },
                    arena,
                    rows,
                    bounded,
                    &mut |a, b| compare(&a, &b),
                )?;
                space = Some(sorted);
            }
        }
        if incremental_sort {
            stages
                .sort
                .incremental_sorted(incremental.unwrap_or_default());
        } else {
            stages
                .sort
                .sorted(space.expect("a sort that is not incremental"));
        }
    }
    // A sort under a DISTINCT returns every row it sorted.
    if stages.unique.measured() {
        stages.sort.rows(scanned as u64);
    }

    // DISTINCT ON: keep the first row of each run of equal ON keys.
    let rows: &mut [&[u8]] = if n_on > 0 {
        let mut unique = 0usize;
        for i in 0..rows.len() {
            if i == 0 {
                rows[unique] = rows[i];
                unique += 1;
                continue;
            }
            let mut same = true;
            for j in 0..n_on {
                let ka = crate::sql::exec::ProjectedValue::column(rows[i], width + n_order + j);
                let kb = crate::sql::exec::ProjectedValue::column(rows[i - 1], width + n_order + j);
                let equal =
                    compare_materialized_key(storage, txid, key_collations[n_order + j], ka, kb)?
                        .is_eq();
                if !equal {
                    same = false;
                    break;
                }
            }
            if !same {
                rows[unique] = rows[i];
                unique += 1;
            }
        }
        &mut rows[..unique]
    } else {
        rows
    };

    let deferred = any_postponed
        .then(|| {
            PostponedProjection::new(
                postponed,
                postponed_srf,
                width,
                &order_exprs[..n_keys],
                arena,
            )
        })
        .transpose()?;
    Ok((rows, width, deferred, identities_at))
}

/// Orders two encoded key values, NULL last, under `collation`; see
/// [`crate::sql::exec::compare_projected_key`].
pub(crate) fn compare_materialized_key(
    storage: &Storage,
    txid: u32,
    collation: Collation,
    left: crate::sql::exec::ProjectedValue<'_>,
    right: crate::sql::exec::ProjectedValue<'_>,
) -> Result<core::cmp::Ordering, SqlError> {
    crate::sql::exec::compare_projected_key(
        collation,
        (false, false),
        left,
        right,
        &|collation, x, y| {
            crate::sql::eval::compare_datums_collated(storage, txid, collation, x, y)
        },
    )
}

/// Whether two sorted rows tie on their `n_order` hidden ORDER BY key columns
/// (stored after `width`), with NULLs comparing equal — the `WITH TIES` peer
/// test, independent of ASC/DESC.
fn order_keys_equal_collated(
    storage: &Storage,
    txid: u32,
    collations: &[Collation],
    a: &[u8],
    b: &[u8],
    width: usize,
    n_order: usize,
) -> Result<bool, SqlError> {
    for (k, &collation) in collations.iter().enumerate().take(n_order) {
        let ka = crate::sql::exec::ProjectedValue::column(a, width + k);
        let kb = crate::sql::exec::ProjectedValue::column(b, width + k);
        if !compare_materialized_key(storage, txid, collation, ka, kb)?.is_eq() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Orders one encoded key under its `ORDER BY` direction `(descending,
/// nulls_first)`; see [`crate::sql::exec::compare_projected_key`].
pub(crate) fn compare_ordered_key(
    storage: &Storage,
    txid: u32,
    collation: Collation,
    direction: (bool, bool),
    left: crate::sql::exec::ProjectedValue<'_>,
    right: crate::sql::exec::ProjectedValue<'_>,
) -> Result<core::cmp::Ordering, SqlError> {
    crate::sql::exec::compare_projected_key(
        collation,
        direction,
        left,
        right,
        &|collation, x, y| {
            crate::sql::eval::compare_datums_collated(storage, txid, collation, x, y)
        },
    )
}

/// Orders two rows by their `ORDER BY` keys, each row's keys consecutive
/// from `a` and `b`, stepping through the columns once.
fn compare_order_by_keys(
    storage: &Storage,
    txid: u32,
    key_collations: &[Collation],
    statement: &Select<'_>,
    mut a: crate::sql::exec::ProjectedValue<'_>,
    mut b: crate::sql::exec::ProjectedValue<'_>,
) -> Result<core::cmp::Ordering, SqlError> {
    let last = statement.order_by.len().saturating_sub(1);
    for (key, order) in statement.order_by.iter().enumerate() {
        let ordering = compare_ordered_key(
            storage,
            txid,
            key_collations[key],
            (order.descending, order.nulls_first),
            a,
            b,
        )?;
        if !ordering.is_eq() {
            return Ok(ordering);
        }
        if key < last {
            a = a.next();
            b = b.next();
        }
    }
    Ok(core::cmp::Ordering::Equal)
}

#[expect(
    clippy::too_many_arguments,
    reason = "external sort comparator receives plan fields explicitly"
)]
fn compare_materialized_rows(
    storage: &Storage,
    txid: u32,
    key_collations: &[Collation],
    statement: &Select<'_>,
    width: usize,
    n_order: usize,
    n_on: usize,
    distinct_prefix: bool,
    a: &[u8],
    b: &[u8],
) -> Result<core::cmp::Ordering, SqlError> {
    // The ORDER BY keys follow the row's `width` output columns; a sort
    // without them has no key there to locate.
    if n_order > 0 {
        let ordering = compare_order_by_keys(
            storage,
            txid,
            key_collations,
            statement,
            crate::sql::exec::ProjectedValue::column(a, width),
            crate::sql::exec::ProjectedValue::column(b, width),
        )?;
        if !ordering.is_eq() {
            return Ok(ordering);
        }
    }
    for index in 0..n_on {
        let ordering = compare_materialized_key(
            storage,
            txid,
            key_collations[n_order + index],
            crate::sql::exec::ProjectedValue::column(a, width + n_order + index),
            crate::sql::exec::ProjectedValue::column(b, width + n_order + index),
        )?;
        if !ordering.is_eq() {
            return Ok(ordering);
        }
    }
    if distinct_prefix {
        crate::sql::exec::compare_projected_prefix(storage, txid, a, b, width)
    } else {
        Ok(core::cmp::Ordering::Equal)
    }
}

/// PostgreSQL's rule for `DISTINCT ON` with `ORDER BY`: the leading
/// `ORDER BY` items are the `DISTINCT ON` expressions, in any order, and
/// those missing from `ORDER BY` are allowed only when every item is one.
/// The sort then uses `ORDER BY`, followed by the `DISTINCT ON` expressions
/// ascending. `on` are the resolved `DISTINCT ON` expressions, `written`
/// their text, which a mismatch points at.
pub(super) fn check_distinct_on_order(
    order: &[&Expr<'_>],
    on: &[&Expr<'_>],
    written: &[&Expr<'_>],
) -> Result<(), SqlError> {
    let mismatch = |index: usize| {
        crate::sql::error_position::at_expression(
            sql_err!(
                sqlstate::INVALID_COLUMN_REFERENCE,
                "SELECT DISTINCT ON expressions must match initial ORDER BY expressions"
            ),
            written[index],
        )
    };
    let mut skipped = false;
    for key in order {
        if let Some(index) = on.iter().position(|expression| **expression == **key) {
            if skipped {
                return Err(mismatch(index));
            }
        } else {
            skipped = true;
        }
    }
    if skipped
        && let Some(index) = on
            .iter()
            .position(|expression| !order.iter().any(|key| **key == **expression))
    {
        return Err(mismatch(index));
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "distinct comparison receives its row layout and transaction explicitly"
)]
fn distinct_on_keys_equal(
    storage: &Storage,
    txid: u32,
    collations: &[Collation],
    a: &[u8],
    b: &[u8],
    width: usize,
    n_order: usize,
    n_on: usize,
) -> Result<bool, SqlError> {
    for index in 0..n_on {
        let left = crate::sql::exec::ProjectedValue::column(a, width + n_order + index);
        let right = crate::sql::exec::ProjectedValue::column(b, width + n_order + index);
        if !compare_materialized_key(storage, txid, collations[n_order + index], left, right)?
            .is_eq()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Keeps the WITH TIES boundary row in the reader's fixed buffer.
fn keep_boundary(boundary: &mut [u8], row: &[u8]) -> Result<(), SqlError> {
    boundary
        .get_mut(..row.len())
        .ok_or_else(|| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "query row exceeds the external sort payload limit"
            )
        })?
        .copy_from_slice(row);
    Ok(())
}

fn decode_source_rowids(
    row: &[u8],
    identities_at: usize,
    identity_count: usize,
    output: &mut [Option<u64>],
) -> Result<(), SqlError> {
    output.fill(None);
    for (table, identity) in output.iter_mut().enumerate().take(identity_count) {
        *identity = match crate::sql::exec::decode_projected_pub(row, identities_at + table) {
            Datum::Int8(rowid) if rowid >= 0 => Some(rowid as u64),
            Datum::Null => None,
            _ => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "invalid row identity in external query run"
                ));
            }
        };
    }
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "external lock-pass plumbing")]
fn prelock_external_run<'a>(
    storage: &Storage,
    reader: &mut crate::sql::external::ExternalRunReader,
    run: crate::sql::external::ExternalRun,
    txid: u32,
    statement: &Select<'_>,
    scope: &QueryScope<'_>,
    plan: &MaterializationPlan<'_>,
    recheck: &mut LockedRowRecheck<'_, 'a>,
    limit: u64,
    offset: u64,
    sort: instrument::Node,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let window = offset.saturating_add(limit);
    let mut logical_index = 0u64;
    let mut boundary_len = 0usize;
    let source_rowids = arena
        .alloc_slice_with(scope.n, |_| None)
        .map_err(|_| arena_full())?;
    storage
        .with_block_store(|blocks| reader.start(blocks, run))
        .expect("spill-attached block store")?;
    loop {
        let keep_scanning = {
            let Some(context) = reader.context() else {
                break;
            };
            let crate::sql::external::ExternalRunContext {
                row,
                previous,
                boundary,
                ..
            } = context;
            let duplicate = if let Some(prior) = previous {
                if statement.distinct && plan.n_on == 0 {
                    crate::sql::exec::compare_projected_prefix(
                        storage, txid, row, prior, plan.width,
                    )?
                    .is_eq()
                } else if plan.n_on > 0 {
                    distinct_on_keys_equal(
                        storage,
                        txid,
                        &plan.key_collations[..plan.n_keys],
                        row,
                        prior,
                        plan.width,
                        plan.n_order,
                        plan.n_on,
                    )?
                } else {
                    false
                }
            } else {
                false
            };
            if duplicate {
                true
            } else {
                let past_window = logical_index >= window;
                if past_window && !(statement.with_ties && limit > 0) {
                    false
                } else {
                    // The row locks read this row from the sort.
                    sort.row();
                    decode_source_rowids(
                        row,
                        plan.identities_at,
                        plan.n_identities,
                        source_rowids,
                    )?;
                    match recheck
                        .lock(storage, txid, row, source_rowids, arena)?
                        .row(row)
                    {
                        None => true,
                        Some(row) => {
                            let in_ties = past_window
                                && boundary_len > 0
                                && order_keys_equal_collated(
                                    storage,
                                    txid,
                                    &plan.key_collations[..plan.n_order],
                                    &boundary[..boundary_len],
                                    row,
                                    plan.width,
                                    plan.n_order,
                                )?;
                            let lookahead = past_window && !in_ties;
                            if statement.with_ties && limit > 0 && logical_index + 1 == window {
                                keep_boundary(boundary, row)?;
                                boundary_len = row.len();
                            }
                            logical_index += 1;
                            !lookahead
                        }
                    }
                }
            }
        };
        if !keep_scanning {
            break;
        }
        storage
            .with_block_store(|blocks| reader.advance(blocks))
            .expect("spill-attached block store")?;
    }
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(crate) fn external_materialized_into<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    correlated: &'a [&'a Expr<'a>],
    base: &SubqueryValues<'_, 'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
    limit: u64,
    offset: u64,
    emit: &mut ExternalRowEmitter<'_>,
) -> Result<u64, SqlError> {
    let source_columns = scope.stored_columns();
    let plan = prepare_materialization(storage, txid, statement, scope, correlated, outer, arena)?;
    let pax_columns = materialization_pax_columns(statement, scope, from, &plan);
    let source_rowids = arena
        .alloc_slice_with(scope.n, |_| None)
        .map_err(|_| arena_full())?;
    let ordered_candidates = if !statement.distinct
        && statement.distinct_on.is_empty()
        && plan.n_order > 0
        && plan.n_keys == plan.n_order
        && correlated.is_empty()
        && !plan.has_srf
        && !plan.postponed_srf
        && scope.n == 1
        && from.joins.is_empty()
        && from.base.sample.is_none()
    {
        match super::scan::ordered_index_access_plan(
            storage,
            scope,
            txid,
            from,
            plan.where_in_scan,
            statement.items,
            statement.order_by,
            arena,
            outer,
        )? {
            Some(ordered) => super::scan::ordered_indexed_candidates(
                storage,
                scope,
                txid,
                ordered,
                (statement.limit.is_some()
                    && limit != u64::MAX
                    && !statement.with_ties
                    && statement.locking.is_empty()
                    && plan.where_in_scan.is_none())
                .then_some(offset.saturating_add(limit).min(usize::MAX as u64) as usize),
                arena,
                params,
                hooks,
            )?,
            None => None,
        }
    } else {
        None
    };
    let stages = materialized_stages(limit != u64::MAX);
    let _stages = stages.start();
    if !statement.with_ties
        && statement.locking.is_empty()
        && let Some(indexed) = ordered_candidates.as_ref()
    {
        if limit == 0 {
            return Ok(0);
        }
        let window = offset.saturating_add(limit);
        let mut logical_index = 0u64;
        let mut emitted = 0u64;
        let mut keep_emitting = true;
        let mut projection_buffers = ProjectionBuffers::new();
        scan_source_recycling_with_indexed_candidates(
            storage,
            scope,
            from,
            txid,
            plan.where_in_scan,
            arena,
            params,
            hooks,
            outer,
            pax_columns,
            indexed,
            &mut |row| {
                source_rowids.fill(None);
                source_rowids[..row.rowids.len()].copy_from_slice(row.rowids);
                for_each_materialized_projection(
                    &mut projection_buffers,
                    storage,
                    scope,
                    statement,
                    row,
                    txid,
                    arena,
                    params,
                    hooks,
                    base,
                    plan.where_correlated,
                    &plan.order_exprs,
                    plan.n_keys,
                    None,
                    plan.reused_keys,
                    false,
                    outer,
                    &mut |_row, projected, _keys| {
                        if logical_index >= offset {
                            // The rows an index returns in order need no
                            // sort: the `Limit` reads them from the scan.
                            stages.limit.row();
                            keep_emitting = emit(projected, source_rowids)?;
                            emitted += 1;
                        }
                        logical_index += 1;
                        Ok(())
                    },
                )?;
                Ok(keep_emitting && logical_index < window)
            },
        )?;
        return Ok(emitted);
    }
    let below_limit = stages.below_limit();
    // A sort under a DISTINCT returns every row it sorted; one under row
    // locks returns the rows the lock pass reads.
    let sorted_rows = if stages.unique.measured() {
        stages.sort
    } else {
        instrument::Node::NONE
    };
    let mut sorter = storage.external_sorter()?;
    sorter.reset();
    let mut hashed = if statement.distinct
        && plan.n_on == 0
        && plan.n_keys == 0
        && stages.unique.hash_agg_sizing().is_none()
        && statement.locking.is_empty()
    {
        match super::group::hashed_distinct_plan(storage, scope, txid, statement, arena)? {
            Some(super::group::DistinctPlan::Hashed {
                positions,
                len,
                sizing,
            }) => {
                let positions = &*arena
                    .alloc_slice_copy(&positions[..len])
                    .map_err(|_| arena_full())?;
                let collations =
                    projected_collations(storage, txid, arena, statement, scope, outer)?;
                let collations = &*arena
                    .alloc_slice_copy(&collations[..plan.width])
                    .map_err(|_| arena_full())?;
                let columns = &*arena
                    .alloc_slice_with(plan.width, |column| column)
                    .map_err(|_| arena_full())?;
                Some(super::hashagg::HashAgg::new(
                    super::hashagg::ProjectedKeys {
                        storage,
                        txid,
                        arena,
                        positions,
                        collations,
                        columns,
                    },
                    sizing,
                    storage.plan_build(),
                )?)
            }
            Some(super::group::DistinctPlan::Sorted) | None => None,
        }
    } else {
        None
    };
    if plan.n_keys > 0 || plan.n_on > 0 {
        let mut columns = [0usize; MAX_PROJ];
        let count = super::postgres_sort_columns(
            plan.width,
            statement.items,
            &plan.order_exprs[..plan.n_keys],
            &mut columns,
        );
        let bounded = statement.limit.is_some()
            && limit != u64::MAX
            && !statement.with_ties
            && !statement.distinct
            && plan.n_on == 0;
        sorter.size_as_postgres(
            instrument::SortTuples::new(Some(&columns[..count]), plan.n_identities, bounded)?
                .computed(super::sole_item_computed(statement.items)),
            (bounded && statement.locking.is_empty() && plan.n_order > 0)
                .then(|| offset.saturating_add(limit).min(usize::MAX as u64) as usize),
            txid,
        );
    }
    let mut compare = |left: &[u8], right: &[u8]| {
        compare_materialized_rows(
            storage,
            txid,
            &plan.key_collations[..plan.n_keys],
            statement,
            plan.width,
            plan.n_order,
            plan.n_on,
            statement.distinct && plan.n_on == 0,
            left,
            right,
        )
    };
    // As in memory: rows read in scan order under a limit are locked as the
    // scan returns them, and the scan stops at the limit.
    let mut lock_pass = match locked_scan_window(statement, limit, offset) {
        Some(window) => Some((
            LockedRowRecheck::new(
                storage, txid, statement, scope, from, correlated, base, params, hooks, outer,
                arena,
            )?,
            arena
                .alloc_slice_with(scope.n, |_| None)
                .map_err(|_| arena_full())?,
            window,
        )),
        None => None,
    };
    let mut locked = 0u64;
    // A hashed DISTINCT's rows, which size its table under `EXPLAIN ANALYZE`.
    let mut distinct_rows =
        (statement.distinct && plan.n_on == 0 && stages.unique.hash_agg_sizing().is_some())
            .then(|| ArenaList::new_persistent(arena));
    let mut projection_buffers = ProjectionBuffers::new();
    let mut push = |row: &JoinRow<'_, 'a, '_>| {
        let mark = arena.mark();
        let result = for_each_materialized_projection(
            &mut projection_buffers,
            storage,
            scope,
            statement,
            row,
            txid,
            arena,
            params,
            hooks,
            base,
            plan.where_correlated,
            &plan.order_exprs,
            plan.n_keys,
            if plan.any_postponed {
                Some(&plan.postponed)
            } else {
                None
            },
            plan.reused_keys,
            plan.has_srf,
            outer,
            &mut |row, projected, keys| {
                if let Some((recheck, rowids, _)) = lock_pass.as_mut() {
                    // Copied into the external run before the rewind below.
                    let encoded = encode_materialized_row_in(
                        scope,
                        row,
                        projected,
                        keys,
                        &MaterializedLayout {
                            width: plan.width,
                            n_keys: plan.n_keys,
                            identities_at: plan.identities_at,
                            stored_width: plan.width + plan.n_keys + plan.n_raw + plan.n_identities,
                            raw_columns: plan.raw_columns.as_ref(),
                            source_columns,
                        },
                        false,
                        arena,
                    )?;
                    decode_source_rowids(encoded, plan.identities_at, plan.n_identities, rowids)?;
                    let Some(encoded) = recheck
                        .lock(storage, txid, encoded, rowids, arena)?
                        .row(encoded)
                    else {
                        return Ok(());
                    };
                    locked += 1;
                    return storage
                        .with_block_store(|blocks| {
                            sorter.push_encoded(storage, blocks, encoded, &mut compare)
                        })
                        .expect("spill-attached block store");
                }
                if let Some(hashed) = hashed.as_mut() {
                    let encoded =
                        crate::sql::exec::encode_projected_pub(&projected[..plan.width], arena)?;
                    return hashed.offer(encoded);
                }
                if let Some(distinct_rows) = distinct_rows.as_mut() {
                    // Kept past the rewind below, in the arena's tail.
                    let encoded = crate::sql::exec::encode_projected_persistent_pub(
                        &projected[..plan.width],
                        arena,
                    )?;
                    distinct_rows.push(encoded).map_err(|_| arena_full())?;
                }
                storage
                    .with_block_store(|blocks| {
                        sorter.push_projected_by(
                            storage,
                            blocks,
                            plan.width + plan.n_keys + plan.n_raw + plan.n_identities,
                            |index| {
                                materialized_value_at(
                                    scope,
                                    row,
                                    projected,
                                    keys,
                                    plan.width,
                                    plan.n_keys,
                                    plan.identities_at,
                                    plan.raw_columns.as_ref(),
                                    source_columns,
                                    index,
                                )
                            },
                            &mut compare,
                        )
                    })
                    .expect("spill-attached block store")
            },
        );
        // SAFETY: every value allocated above `mark` was encoded into the
        // external run before the callback returned; none escapes.
        unsafe { arena.rewind_to(mark) };
        result?;
        Ok(lock_pass
            .as_ref()
            .is_none_or(|(_, _, window)| locked < *window))
    };
    if let Some(indexed) = ordered_candidates.as_ref() {
        scan_source_recycling_with_indexed_candidates(
            storage,
            scope,
            from,
            txid,
            plan.where_in_scan,
            arena,
            params,
            hooks,
            outer,
            pax_columns,
            indexed,
            &mut push,
        )?;
    } else {
        scan_source_recycling_with_pax_columns(
            storage,
            scope,
            from,
            txid,
            plan.where_in_scan,
            arena,
            params,
            hooks,
            outer,
            pax_columns,
            &mut push,
        )?;
    }
    if let Some(mut hashed) = hashed {
        hashed.finish_input()?;
        let window = offset.saturating_add(limit);
        let mut logical_index = 0u64;
        let mut emitted = 0u64;
        hashed.emit(&mut |encoded| {
            if logical_index >= window {
                return Ok(false);
            }
            below_limit.row();
            let keep = if logical_index >= offset {
                stages.limit.row();
                let mut output = [Datum::Null; MAX_PROJ];
                decode_formed_output(encoded, plan.width, arena, &mut output)?;
                emitted += 1;
                emit(&output[..plan.width], source_rowids)?
            } else {
                true
            };
            logical_index += 1;
            Ok(keep && logical_index < window)
        })?;
        return Ok(emitted);
    }
    if let Some(rows) = distinct_rows.as_ref() {
        super::group::record_distinct_hash_memory(
            stages.unique,
            &[rows.as_slice()],
            plan.width,
            storage,
            txid,
            arena,
        )?;
    }
    // A limit directly over the sort bounds it, as in the in-memory path.
    if statement.limit.is_some()
        && !plan.postponed_srf
        && limit != u64::MAX
        && !statement.with_ties
        && statement.locking.is_empty()
        && !statement.distinct
        && plan.n_on == 0
        && plan.n_order > 0
    {
        sorter.keep_least(
            storage,
            offset.saturating_add(limit).min(usize::MAX as u64) as usize,
            &mut compare,
        )?;
    }
    let run = storage
        .with_block_store(|blocks| sorter.finish(blocks, &mut compare))
        .expect("spill-attached block store")?;
    if plan.n_keys != 0
        && let Some(space) = sorter.space()
    {
        stages.sort.sorted(space);
    }
    let Some(run) = run else {
        return Ok(0);
    };
    drop(sorter);
    let mut reader = storage.external_run_reader()?;

    let deferred = plan
        .any_postponed
        .then(|| {
            PostponedProjection::new(
                plan.postponed,
                plan.postponed_srf,
                plan.width,
                &plan.order_exprs[..plan.n_keys],
                arena,
            )
        })
        .transpose()?;
    let window = offset.saturating_add(limit);
    let mut logical_index = 0u64;
    let mut emitted = 0u64;
    let mut boundary_len = 0usize;
    let mut recheck = if statement.locking.is_empty() {
        None
    } else {
        Some(LockedRowRecheck::new(
            storage, txid, statement, scope, from, correlated, base, params, hooks, outer, arena,
        )?)
    };
    if let Some(recheck) = recheck.as_mut() {
        prelock_external_run(
            storage,
            &mut reader,
            run,
            txid,
            statement,
            scope,
            &plan,
            recheck,
            limit,
            offset,
            stages.sort,
            arena,
        )?;
    }
    storage
        .with_block_store(|blocks| reader.start(blocks, run))
        .expect("spill-attached block store")?;
    if let Some(d) = deferred.as_ref().filter(|d| d.expands()) {
        return external_project_set_into(
            storage,
            &mut reader,
            txid,
            statement,
            scope,
            &plan,
            d,
            arena,
            params,
            hooks,
            base,
            outer,
            limit,
            offset,
            &stages,
            sorted_rows,
            emit,
        );
    }
    loop {
        let mut staged_len = 0usize;
        source_rowids.fill(None);
        let keep_scanning = {
            let Some(context) = reader.context() else {
                break;
            };
            sorted_rows.row();
            let crate::sql::external::ExternalRunContext {
                row,
                previous,
                boundary,
                output: staged,
            } = context;
            let duplicate = if let Some(prior) = previous {
                if statement.distinct && plan.n_on == 0 {
                    crate::sql::exec::compare_projected_prefix(
                        storage, txid, row, prior, plan.width,
                    )?
                    .is_eq()
                } else if plan.n_on > 0 {
                    distinct_on_keys_equal(
                        storage,
                        txid,
                        &plan.key_collations[..plan.n_keys],
                        row,
                        prior,
                        plan.width,
                        plan.n_order,
                        plan.n_on,
                    )?
                } else {
                    false
                }
            } else {
                false
            };
            if duplicate {
                true
            } else {
                let past_window = logical_index >= window;
                if past_window && !(statement.with_ties && limit > 0) {
                    false
                } else {
                    decode_source_rowids(
                        row,
                        plan.identities_at,
                        plan.n_identities,
                        source_rowids,
                    )?;
                    let locked = match recheck.as_mut() {
                        Some(recheck) => recheck
                            .lock(storage, txid, row, source_rowids, arena)?
                            .row(row),
                        None => Some(row),
                    };
                    if let Some(row) = locked {
                        let in_ties = past_window
                            && boundary_len > 0
                            && order_keys_equal_collated(
                                storage,
                                txid,
                                &plan.key_collations[..plan.n_order],
                                &boundary[..boundary_len],
                                row,
                                plan.width,
                                plan.n_order,
                            )?;
                        let lookahead = past_window && !in_ties;
                        below_limit.row();
                        if logical_index >= offset && !lookahead {
                            stages.limit.row();
                        }
                        let mark = arena.mark();
                        let encoded = if deferred.is_some() {
                            (|| {
                                let encoded =
                                    arena.alloc_slice_copy(row).map_err(|_| arena_full())?;
                                let mut output = [Datum::Null; MAX_PROJ];
                                finalize_projected_row(
                                    encoded,
                                    plan.width,
                                    deferred.as_ref(),
                                    (&super::srf::ProjectSet::single(), 1),
                                    statement,
                                    scope,
                                    storage,
                                    txid,
                                    arena,
                                    params,
                                    hooks,
                                    base,
                                    outer,
                                    &mut output,
                                )?;
                                if logical_index >= offset && !lookahead {
                                    crate::sql::exec::encode_projected_into(
                                        &output[..plan.width],
                                        staged,
                                    )
                                } else {
                                    Ok(0)
                                }
                            })()
                        } else {
                            (|| {
                                let mut output = [Datum::Null; MAX_PROJ];
                                decode_formed_output(row, plan.width, arena, &mut output)?;
                                if logical_index >= offset && !lookahead {
                                    crate::sql::exec::encode_projected_into(
                                        &output[..plan.width],
                                        staged,
                                    )
                                } else {
                                    Ok(0)
                                }
                            })()
                        };
                        let encoded = match encoded {
                            Ok(encoded) => encoded,
                            Err(error) => {
                                // SAFETY: failed row evaluation cannot publish values.
                                unsafe { arena.rewind_to(mark) };
                                return Err(error);
                            }
                        };
                        if statement.with_ties && limit > 0 && logical_index + 1 == window {
                            keep_boundary(boundary, row)?;
                            boundary_len = row.len();
                        }
                        logical_index += 1;
                        // SAFETY: every finalized value was copied into reader-
                        // owned staging. The consumer runs only after this rewind,
                        // so any arena allocation it retains is not discarded.
                        unsafe { arena.rewind_to(mark) };
                        staged_len = encoded;
                        !lookahead
                    } else {
                        // SKIP LOCKED removes this tuple below Limit, so it
                        // consumes neither OFFSET nor LIMIT.
                        true
                    }
                }
            }
        };
        if !keep_scanning {
            break;
        }
        if staged_len > 0 {
            let encoded = reader.output(staged_len);
            // A record column must arrive structurally: decoding it as its
            // rendered text would break row-valued consumers (a `ROW(...) IN
            // (subquery)` probe compares records, not text). The field
            // allocations persist for the emitter exactly as any arena
            // allocation it makes itself.
            let mut output = [Datum::Null; MAX_PROJ];
            decode_formed_output(encoded, plan.width, arena, &mut output)?;
            if !emit(&output[..plan.width], source_rowids)? {
                return Ok(emitted);
            }
            emitted += 1;
        }
        storage
            .with_block_store(|blocks| reader.advance(blocks))
            .expect("spill-attached block store")?;
    }
    Ok(emitted)
}

/// Reads an external sort run through the `ProjectSet` above it, which
/// expands each sorted row's postponed set-returning output (see
/// [`materialized_rows_into`]). Each output row is staged in reader-owned
/// memory before the arena work that formed it is rewound; a sorted row's
/// calls are rewound too once the emitter retained nothing above them.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
fn external_project_set_into<'a>(
    storage: &Storage,
    reader: &mut crate::sql::external::ExternalRunReader,
    txid: u32,
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    plan: &MaterializationPlan<'a>,
    d: &PostponedProjection<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    base: &SubqueryValues<'_, 'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
    limit: u64,
    offset: u64,
    stages: &instrument::Stages,
    sorted_rows: instrument::Node,
    emit: &mut ExternalRowEmitter<'_>,
) -> Result<u64, SqlError> {
    let kept_rows = if stages.unique.measured() {
        stages.unique
    } else {
        stages.sort
    };
    if limit == 0 {
        return Ok(0);
    }
    let no_rowids = [None; 0];
    let mut produced = 0u64;
    let mut emitted = 0u64;
    let mut boundary_len = 0usize;
    while let Some(context) = reader.context() {
        sorted_rows.row();
        let crate::sql::external::ExternalRunContext {
            row,
            previous,
            boundary,
            output: staged,
        } = context;
        let duplicate = match previous {
            Some(prior) if plan.n_on > 0 => distinct_on_keys_equal(
                storage,
                txid,
                &plan.key_collations[..plan.n_keys],
                row,
                prior,
                plan.width,
                plan.n_order,
                plan.n_on,
            )?,
            _ => false,
        };
        if !duplicate {
            kept_rows.row();
            let row_mark = arena.mark();
            let sorted = arena.alloc_slice_copy(row).map_err(|_| arena_full())?;
            let set = postponed_project_set(
                sorted,
                plan.width,
                Some(d),
                statement,
                scope,
                storage,
                txid,
                arena,
                params,
                hooks,
                base,
                outer,
            )?;
            let mut retained = false;
            for call in 1..=set.calls() {
                let returns = set.returns_row(call);
                let mark = arena.mark();
                let mut out = [Datum::Null; MAX_PROJ];
                let encoded = finalize_projected_row(
                    sorted,
                    plan.width,
                    Some(d),
                    (&set, call),
                    statement,
                    scope,
                    storage,
                    txid,
                    arena,
                    params,
                    hooks,
                    base,
                    outer,
                    &mut out,
                )
                .and_then(|()| {
                    if returns {
                        crate::sql::exec::encode_projected_into(&out[..plan.width], staged)
                    } else {
                        Ok(0)
                    }
                });
                // SAFETY: the row's values were copied into reader-owned
                // staging; nothing allocated after `mark` is published.
                unsafe { arena.rewind_to(mark) };
                let encoded = encoded?;
                if !returns {
                    break;
                }
                if produced < offset {
                    produced += 1;
                    continue;
                }
                if emitted >= limit {
                    // `WITH TIES` reads one row past the limit.
                    let tied = boundary_len > 0
                        && order_keys_equal_collated(
                            storage,
                            txid,
                            &plan.key_collations[..plan.n_order],
                            &boundary[..boundary_len],
                            sorted,
                            plan.width,
                            plan.n_order,
                        )?;
                    if !tied {
                        return Ok(emitted);
                    }
                }
                produced += 1;
                stages.limit.row();
                let before = arena.mark();
                let mut output = [Datum::Null; MAX_PROJ];
                decode_formed_output(&staged[..encoded], plan.width, arena, &mut output)?;
                if !emit(&output[..plan.width], &no_rowids)? {
                    return Ok(emitted);
                }
                emitted += 1;
                retained |= !arena.at_mark(before);
                if emitted == limit {
                    if !statement.with_ties {
                        return Ok(emitted);
                    }
                    keep_boundary(boundary, sorted)?;
                    boundary_len = sorted.len();
                }
            }
            if !retained {
                // SAFETY: no value formed since `row_mark` outlives this row.
                unsafe { arena.rewind_to(row_mark) };
            }
        }
        storage
            .with_block_store(|blocks| reader.advance(blocks))
            .expect("spill-attached block store")?;
    }
    Ok(emitted)
}

/// Whether the rows of `statement` are sorted through the external sorter
/// (an object store is attached): not those of a join PostgreSQL sorts
/// within its modeled plan, nor of a hashed `DISTINCT` measured by
/// `EXPLAIN ANALYZE` or sorted by an `ORDER BY`. Any other hashed
/// `DISTINCT` streams its rows
/// through a hash table that spills as PostgreSQL's does.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(super) fn externally_materialized<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    params: &[Datum<'a>],
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
    planned: &PlannedJoin<'a>,
) -> Result<bool, SqlError> {
    if !storage.spill_attached()
        || sorts_modeled_join(
            storage, txid, statement, scope, params, arena, outer, planned,
        )?
    {
        return Ok(false);
    }
    // `EXPLAIN ANALYZE` of a hashed `DISTINCT` measures its table from rows
    // all held in the statement arena, and an `ORDER BY` sorts the rows a
    // hashed one returns there.
    Ok(!(statement.distinct
        && matches!(
            super::group::hashed_distinct_plan(storage, scope, txid, statement, arena)?,
            Some(super::group::DistinctPlan::Hashed { .. })
        )
        && (!statement.order_by.is_empty()
            || instrument::Stages::current()
                .unique
                .hash_agg_sizing()
                .is_some())))
}

#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
fn external_materialized_select<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    correlated: &'a [&'a Expr<'a>],
    base: &SubqueryValues<'_, 'a>,
    limit: u64,
    offset: u64,
    responder: &mut Responder,
) -> Outcome {
    let mut wire_full = false;
    let emitted = match external_materialized_into(
        storage,
        scope,
        from,
        txid,
        statement,
        arena,
        params,
        hooks,
        correlated,
        base,
        None,
        limit,
        offset,
        &mut |values, _rowids| match super::emit_data_row(storage, txid, arena, responder, values) {
            Ok(Ok(())) => Ok(true),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                wire_full = true;
                Ok(false)
            }
        },
    ) {
        Ok(emitted) => emitted,
        Err(error) => return sql_fail(error),
    };
    if wire_full {
        return Err(crate::pg::wire::WireFull);
    }
    let tag = stack_format!(48, "SELECT {}", emitted);
    responder.command_complete(tag.as_str())?;
    sql_ok()
}

/// Extends an exclusive limit window to include every following row that ties
/// with `rows[window - 1]` on the ORDER BY keys (`FETCH FIRST ... WITH TIES`).
/// A `window` at or past the end (or no ORDER BY) is returned clamped.
pub(crate) fn extend_ties(
    storage: &Storage,
    txid: u32,
    collations: &[Collation],
    rows: &[&[u8]],
    width: usize,
    n_order: usize,
    window: usize,
) -> Result<usize, SqlError> {
    if n_order == 0 || window == 0 || window >= rows.len() {
        return Ok(window.min(rows.len()));
    }
    let boundary = rows[window - 1];
    let mut end = window;
    while end < rows.len()
        && order_keys_equal_collated(
            storage, txid, collations, boundary, rows[end], width, n_order,
        )?
    {
        end += 1;
    }
    Ok(end)
}

/// The rows a locking query returning rows in scan order locks before its
/// scan stops: its `OFFSET` and `LIMIT` window. None when the rows are
/// sorted, deduplicated or expanded first, or no limit bounds them.
pub(crate) fn locked_scan_window(statement: &Select<'_>, limit: u64, offset: u64) -> Option<u64> {
    (!statement.locking.is_empty()
        && statement.order_by.is_empty()
        && !statement.distinct
        && statement.distinct_on.is_empty()
        && !statement.with_ties
        && limit != u64::MAX)
        .then(|| offset.saturating_add(limit))
}

/// The stages of a materialized query that `EXPLAIN ANALYZE` counts. A
/// `LIMIT` stops PostgreSQL's `Unique` early, after fewer sorted rows than
/// the deduplication before the sort reads, so that sort is not counted.
pub(crate) fn materialized_stages(limited: bool) -> instrument::Stages {
    let mut stages = instrument::Stages::current();
    if stages.unique.measured() && limited {
        stages.sort = instrument::Node::NONE;
    }
    stages
}

/// Whether the ordered or `DISTINCT` query reads a join PostgreSQL's join
/// search plans, whose rows the in-memory path orders as PostgreSQL's
/// tuplesort does
/// (`pg_tuplesort`, `pg_incremental_sort`): a spilling sort's order of
/// equal rows would differ.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(crate) fn sorts_modeled_join<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    params: &[Datum<'a>],
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
    planned: &PlannedJoin<'a>,
) -> Result<bool, SqlError> {
    Ok(outer.is_none()
        && (!statement.order_by.is_empty() || statement.distinct)
        && scope.n > 1
        && planned
            .get(storage, txid, statement, scope, params, arena)?
            .is_some())
}

/// DISTINCT / ORDER BY execution to the wire: materialize the rows, then page
/// with LIMIT/OFFSET and emit.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(crate) fn materialized_select<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    correlated: &'a [&'a Expr<'a>],
    base: &SubqueryValues<'_, 'a>,
    limit: u64,
    offset: u64,
    responder: &mut Responder,
) -> Outcome {
    let planned = PlannedJoin::new();
    if match externally_materialized(
        storage, txid, statement, scope, params, arena, None, &planned,
    ) {
        Ok(external) => external,
        Err(error) => return sql_fail(error),
    } {
        return external_materialized_select(
            storage, scope, from, txid, statement, arena, params, hooks, correlated, base, limit,
            offset, responder,
        );
    }
    let stages = materialized_stages(limit != u64::MAX);
    let _stages = stages.start();
    let (rows, width, deferred, identities_at) = match materialized_rows(
        storage,
        scope,
        from,
        txid,
        statement,
        arena,
        params,
        hooks,
        correlated,
        base,
        None,
        (statement.limit.is_some()
            && limit != u64::MAX
            && !statement.with_ties
            && statement.locking.is_empty())
        .then_some(offset.saturating_add(limit).min(usize::MAX as u64) as usize),
        locked_scan_window(statement, limit, offset),
        &stages,
        &planned,
    ) {
        Ok(x) => x,
        Err(e) => return sql_fail(e),
    };
    let mut wire_full = false;
    let emitted = match materialized_rows_into(
        storage,
        scope,
        txid,
        statement,
        from,
        correlated,
        base,
        rows,
        width,
        deferred.as_ref(),
        identities_at,
        arena,
        params,
        hooks,
        None,
        limit,
        offset,
        &stages,
        &mut |values| match super::emit_data_row(storage, txid, arena, responder, values) {
            Ok(Ok(())) => Ok(true),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                wire_full = true;
                Ok(false)
            }
        },
    ) {
        Ok(emitted) => emitted,
        Err(error) => return sql_fail(error),
    };
    if wire_full {
        return Err(crate::pg::wire::WireFull);
    }
    let tag = stack_format!(48, "SELECT {}", emitted);
    responder.command_complete(tag.as_str())?;
    sql_ok()
}

#[expect(
    clippy::too_many_arguments,
    reason = "materialized result and locking context"
)]
pub(crate) fn materialized_rows_into<'a>(
    storage: &Storage,
    scope: &QueryScope<'a>,
    txid: u32,
    statement: &'a Select<'a>,
    from: &'a FromClause<'a>,
    correlated: &'a [&'a Expr<'a>],
    base: &SubqueryValues<'_, 'a>,
    rows: &'a [&'a [u8]],
    width: usize,
    deferred: Option<&PostponedProjection<'a>>,
    identities_at: usize,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
    limit: u64,
    offset: u64,
    stages: &instrument::Stages,
    emit: &mut super::RowEmitter<'_>,
) -> Result<u64, SqlError> {
    let mut order_collations = [Collation::None; MAX_PROJ];
    for (index, order) in statement.order_by.iter().enumerate() {
        let expression = resolve_order_target(
            order.expression,
            statement.items,
            scope,
            arena,
            storage,
            txid,
            outer,
        )?;
        order_collations[index] = scope.expression_collation(storage, arena, expression)?;
    }
    let mut emitted = 0u64;
    if !statement.locking.is_empty() {
        let rowids = arena
            .alloc_slice_with(scope.n, |_| None)
            .map_err(|_| arena_full())?;
        // Acquire returned rows and any WITH TIES lookahead before the first
        // DataRow. A later conflict can therefore park and retry the statement
        // without having leaked a partial result to a flushing responder.
        let mut recheck = LockedRowRecheck::new(
            storage, txid, statement, scope, from, correlated, base, params, hooks, outer, arena,
        )?;
        let tied = |boundary: Option<&[u8]>, row: &[u8]| match boundary {
            Some(boundary) if statement.with_ties => order_keys_equal_collated(
                storage,
                txid,
                &order_collations[..statement.order_by.len()],
                boundary,
                row,
                width,
                statement.order_by.len(),
            ),
            _ => Ok(false),
        };
        let mut lock = |row: &'a [u8], rowids: &mut [Option<u64>]| {
            rowids.fill(None);
            for (table, identity) in rowids.iter_mut().enumerate().take(scope.n) {
                *identity = match crate::sql::exec::decode_projected_pub(row, identities_at + table)
                {
                    Datum::Int8(rowid) if rowid >= 0 => Some(rowid as u64),
                    Datum::Null => None,
                    _ => {
                        return Err(sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "invalid row identity in materialized query"
                        ));
                    }
                };
            }
            Ok(recheck.lock(storage, txid, row, rowids, arena)?.row(row))
        };
        // The Limit node reads one row past a WITH TIES window, which the
        // LockRows node below it locks. The rows the preflight reads and
        // locks are the ones PostgreSQL's nodes return.
        let below_locks = [
            stages.unique,
            stages.sort,
            stages.project_set,
            stages.window,
        ]
        .into_iter()
        .find(|node| node.measured())
        .unwrap_or(instrument::Node::NONE);
        let mut preflight_accepted = 0u64;
        let mut preflight_emitted = 0u64;
        let mut preflight_boundary: Option<&[u8]> = None;
        for &row in rows {
            if preflight_emitted >= limit && (!statement.with_ties || limit == 0) {
                break;
            }
            below_locks.row();
            let Some(row) = lock(row, rowids)? else {
                continue;
            };
            stages.lock_rows.row();
            if preflight_emitted >= limit && !tied(preflight_boundary, row)? {
                break;
            }
            if preflight_accepted >= offset {
                preflight_emitted += 1;
                stages.limit.row();
                if preflight_emitted == limit {
                    preflight_boundary = Some(row);
                }
            }
            preflight_accepted += 1;
        }

        let mut accepted = 0u64;
        let mut boundary: Option<&[u8]> = None;
        for &row in rows {
            if emitted >= limit && (!statement.with_ties || limit == 0) {
                break;
            }
            let Some(row) = lock(row, rowids)? else {
                continue;
            };
            let lookahead = emitted >= limit && !tied(boundary, row)?;
            let mut out = [Datum::Null; MAX_PROJ];
            // Row locking refuses set-returning output.
            finalize_projected_row(
                row,
                width,
                deferred,
                (&super::srf::ProjectSet::single(), 1),
                statement,
                scope,
                storage,
                txid,
                arena,
                params,
                hooks,
                base,
                outer,
                &mut out,
            )?;
            if lookahead {
                break;
            }
            if accepted < offset {
                accepted += 1;
                continue;
            }
            let keep_emitting = emit(&out[..width])?;
            accepted += 1;
            emitted += 1;
            if !keep_emitting {
                return Ok(emitted);
            }
            if emitted == limit {
                boundary = Some(row);
            }
        }
        return Ok(emitted);
    }
    if let Some(d) = deferred.filter(|d| d.expands()) {
        // A `ProjectSet` above the sort: `Limit` counts and ties its rows,
        // pulling each only while it needs one, and reads a sorted row's
        // calls in turn, the last of which returns no row.
        if limit == 0 {
            return Ok(0);
        }
        let mut produced = 0u64;
        let kept_rows = if stages.unique.measured() {
            stages.unique
        } else {
            stages.sort
        };
        let mut boundary: Option<&[u8]> = None;
        for &row in rows {
            kept_rows.row();
            let set = postponed_project_set(
                row,
                width,
                Some(d),
                statement,
                scope,
                storage,
                txid,
                arena,
                params,
                hooks,
                base,
                outer,
            )?;
            for call in 1..=set.calls() {
                let mut out = [Datum::Null; MAX_PROJ];
                finalize_projected_row(
                    row,
                    width,
                    Some(d),
                    (&set, call),
                    statement,
                    scope,
                    storage,
                    txid,
                    arena,
                    params,
                    hooks,
                    base,
                    outer,
                    &mut out,
                )?;
                if !set.returns_row(call) {
                    break;
                }
                if produced < offset {
                    produced += 1;
                    continue;
                }
                if emitted >= limit {
                    // `WITH TIES` reads one row past the limit.
                    let tied = match boundary {
                        Some(boundary) => order_keys_equal_collated(
                            storage,
                            txid,
                            &order_collations[..statement.order_by.len()],
                            boundary,
                            row,
                            width,
                            statement.order_by.len(),
                        )?,
                        None => false,
                    };
                    if !tied {
                        return Ok(emitted);
                    }
                }
                produced += 1;
                stages.limit.row();
                let keep_emitting = emit(&out[..width])?;
                emitted += 1;
                if !keep_emitting {
                    return Ok(emitted);
                }
                if emitted == limit {
                    if !statement.with_ties {
                        return Ok(emitted);
                    }
                    boundary = Some(row);
                }
            }
        }
        return Ok(emitted);
    }
    // OFFSET rows flow through PostgreSQL's projection before Limit discards
    // them, so deferred items are evaluated for them too (their errors
    // surface); only rows past the offset are emitted.
    let mut window = offset.saturating_add(limit).min(usize::MAX as u64) as usize;
    // FETCH FIRST ... WITH TIES: keep rows past the limit that tie with the
    // last one on the ORDER BY keys (which ride as hidden columns after
    // `width`). Only meaningful when a row was actually emitted (`limit > 0`).
    if statement.with_ties && limit > 0 {
        window = extend_ties(
            storage,
            txid,
            &order_collations[..statement.order_by.len()],
            rows,
            width,
            statement.order_by.len(),
            window,
        )?;
    }
    let projection_window = if statement.with_ties && limit > 0 && window < rows.len() {
        window + 1
    } else {
        window
    };
    let below_limit = stages.below_limit();
    for (index, row) in rows.iter().take(projection_window).enumerate() {
        let mut out = [Datum::Null; MAX_PROJ];
        finalize_projected_row(
            row,
            width,
            deferred,
            (&super::srf::ProjectSet::single(), 1),
            statement,
            scope,
            storage,
            txid,
            arena,
            params,
            hooks,
            base,
            outer,
            &mut out,
        )?;
        below_limit.row();
        if (index as u64) >= offset && index < window {
            stages.limit.row();
            let keep_emitting = emit(&out[..width])?;
            emitted += 1;
            if !keep_emitting {
                break;
            }
        }
    }
    Ok(emitted)
}
