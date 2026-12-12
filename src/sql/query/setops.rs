//! Set-operation queries: UNION / INTERSECT / EXCEPT.
//!
//! Each SELECT leaf is materialized to self-describing encoded rows coerced to
//! the columns' common type; the operators combine those multisets by sorted
//! merge; then a trailing ORDER BY / LIMIT / OFFSET applies to the whole result.
//! `describe_set_body` and `materialize_set_body` are the shared entry points
//! the derived-table, subquery, and INSERT-source paths reuse.

use crate::mem::arena::{Arena, ArenaList};
use crate::pg::respond::Responder;
use crate::sql::ast::{Collation, Expr, OrderBy, Select, SelectItem, SetOp, SetQuery, SetTree};
use crate::sql::eval::{ColumnLookup, SequenceAccess, SqlError, sqlstate};
use crate::sql::exec::{self, MAX_PROJ};
use crate::sql::external::ExternalRun;
use crate::sql::types::{ColDesc, ColType, CollationDerivation, Datum};
use crate::storage::Storage;
use crate::{sql_err, stack_format};

use super::{
    Outcome, QueryScope, arena_full, describe_scope_items, expand_set_tree_exec, infer_scope_type,
    instrument, select_into_rows_recycling, sql_fail, sql_ok,
};

#[derive(Clone, Copy)]
struct ExternalSetContext<'scope, 'a> {
    storage: &'scope Storage,
    txid: u32,
    arena: &'a Arena,
    params: &'scope [Datum<'a>],
    sequences: Option<&'scope dyn SequenceAccess>,
    outer: Option<&'scope dyn ColumnLookup<'a>>,
}

/// Executes a set-operation query (UNION / INTERSECT / EXCEPT). Each SELECT
/// leaf is materialized to self-describing rows coerced to the columns' common
/// type; the operators combine those multisets; then the trailing ORDER BY /
/// LIMIT / OFFSET apply to the whole result. Grouped/DISTINCT/aggregate leaves
/// are rejected loudly (they flow through `select_into_rows`).
#[allow(clippy::too_many_arguments)]
pub fn set_query<'a>(
    storage: &Storage,
    txid: u32,
    q: &'a SetQuery<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    dml_mats: &[(&'a str, &'a crate::sql::ast::MaterializedCte<'a>)],
    sequences: Option<&dyn SequenceAccess>,
    responder: &mut Responder,
) -> Outcome {
    let bound_catalog = super::storage_catalog(storage, arena, txid);
    let bound_queries = super::ProceduralSubqueries { storage, txid };
    let bound_hooks = crate::sql::eval::EvalHooks {
        catalog: Some(&bound_catalog),
        subquery_executor: Some(&bound_queries),
        sequences,
        ..crate::sql::eval::NO_HOOKS
    };

    // A row-locking clause can never apply to a set operation, matching
    // PostgreSQL's 0A000.
    if let Some(clause) = q.locking.first() {
        return sql_fail(sql_err!(
            crate::sql::eval::sqlstate::FEATURE_NOT_SUPPORTED,
            "{} is not allowed with UNION/INTERSECT/EXCEPT",
            clause.strength.keyword()
        ));
    }
    // WITH CTEs and view references expand across the whole tree first.
    let body = match expand_set_tree_exec(q.with, q.body, storage, txid, arena, params, dml_mats) {
        Ok(b) => b,
        Err(e) => return sql_fail(e),
    };
    // Column names + types from the first leaf, unified across every leaf.
    let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
    let n_cols = match describe_set_body(
        storage,
        body,
        txid,
        &mut columns,
        arena,
        None,
        crate::sql::exec::DescriptionTarget::Wire,
        None,
    ) {
        Ok(n) => n,
        Err(e) => return sql_fail(e),
    };
    if let Err(error) = require_set_equality_execute(storage, txid, arena, body, &columns[..n_cols])
        .and_then(|()| {
            check_set_order(
                storage,
                txid,
                arena,
                (body, None),
                q.order_by,
                &columns[..n_cols],
            )
        })
    {
        return sql_fail(error);
    }
    let mut target = [ColType::Bool; MAX_PROJ];
    for (c, col) in columns[..n_cols].iter().enumerate() {
        let Some((ctype, _)) = exec::catalog_column_type(storage, txid, col.type_oid) else {
            return sql_fail(sql_err!(
                crate::sql::eval::sqlstate::FEATURE_NOT_SUPPORTED,
                "set-operation column {} type (oid {}) is not supported",
                c + 1,
                col.type_oid
            ));
        };
        target[c] = ctype;
    }

    if storage.spill_attached() {
        return external_set_query(
            storage,
            txid,
            body,
            q,
            arena,
            params,
            sequences,
            &target[..n_cols],
            &columns[..n_cols],
            responder,
        );
    }

    // Materialize and combine the tree.
    let collations: [Collation; MAX_PROJ] = core::array::from_fn(|index| columns[index].collation);
    let stages = instrument::Stages::current();
    let _stages = stages.start();
    let rows = match eval_set_tree(
        body,
        storage,
        txid,
        arena,
        params,
        sequences,
        &target[..n_cols],
        &collations[..n_cols],
        None,
        &mut (0, 0),
    ) {
        Ok(r) => r,
        Err(e) => return sql_fail(e),
    };

    // ORDER BY (by output column position or name), then LIMIT/OFFSET.
    let offset = match exec::eval_offset_pub(q.offset, arena, params, &bound_hooks, None) {
        Ok(o) => o,
        Err(e) => return sql_fail(e),
    };
    let limit = match exec::eval_limit_pub(q.limit, arena, params, &bound_hooks, None) {
        Ok(l) => l,
        Err(e) => return sql_fail(e),
    };
    if let Err(e) = sort_set_rows(
        storage,
        txid,
        arena,
        rows,
        (body, None),
        q.order_by,
        &columns[..n_cols],
        set_sort_bound(q.limit.is_some(), q.with_ties, limit, offset),
        stages.sort,
    ) {
        return sql_fail(e);
    }

    responder.row_description(&columns[..n_cols])?;
    let start = (offset as usize).min(rows.len());
    let mut end = offset.saturating_add(limit).min(rows.len() as u64) as usize;
    // FETCH FIRST ... WITH TIES: extend past the limit while rows tie with the
    // last on the ORDER BY output columns (a set-operation ORDER BY names an
    // output column, so ties compare those columns directly).
    if q.with_ties && limit > 0 && end < rows.len() && end > start {
        let boundary = rows[end - 1];
        while end < rows.len() {
            match set_rows_tie(
                storage,
                txid,
                boundary,
                rows[end],
                q.order_by,
                &columns[..n_cols],
            ) {
                Ok(true) => end += 1,
                Ok(false) => break,
                Err(error) => return sql_fail(error),
            }
        }
    }
    let mut emitted = 0u64;
    let below_limit = stages.below_limit();
    below_limit.rows(start as u64);
    for row in &rows[start..end] {
        below_limit.row();
        stages.limit.row();
        let mut out = [Datum::Null; MAX_PROJ];
        for (c, slot) in out[..n_cols].iter_mut().enumerate() {
            *slot = match exec::decode_projected_col_record(row, c, arena) {
                Ok(value) => value,
                Err(error) => return sql_fail(error),
            };
        }
        match super::emit_data_row(storage, txid, arena, responder, &out[..n_cols]) {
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

/// Streams a complete set-operation query into an internal consumer. This is
/// the same semantic boundary as wire output, so function programs, derived
/// consumers, and protocol responses cannot drift in their treatment of
/// CTEs, ordering, limits, or composite values.
pub(crate) fn set_query_into_rows<'a>(
    storage: &Storage,
    txid: u32,
    query: &'a SetQuery<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn SequenceAccess>,
    emit: &mut crate::sql::query::RowSink<'_>,
) -> Result<(), SqlError> {
    let bound_catalog = super::storage_catalog(storage, arena, txid);
    let bound_queries = super::ProceduralSubqueries { storage, txid };
    let bound_hooks = crate::sql::eval::EvalHooks {
        catalog: Some(&bound_catalog),
        subquery_executor: Some(&bound_queries),
        sequences,
        ..crate::sql::eval::NO_HOOKS
    };

    if let Some(clause) = query.locking.first() {
        return Err(sql_err!(
            crate::sql::eval::sqlstate::FEATURE_NOT_SUPPORTED,
            "{} is not allowed with UNION/INTERSECT/EXCEPT",
            clause.strength.keyword()
        ));
    }
    let body = expand_set_tree_exec(query.with, query.body, storage, txid, arena, params, &[])?;
    if storage.spill_attached() {
        return external_set_body_into(
            storage,
            txid,
            body,
            query.order_by,
            query.limit,
            query.offset,
            query.with_ties,
            arena,
            params,
            sequences,
            emit,
            None,
        );
    }
    let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
    let column_count = describe_set_body(
        storage,
        body,
        txid,
        &mut columns,
        arena,
        None,
        crate::sql::exec::DescriptionTarget::Sql,
        None,
    )?;
    require_set_equality_execute(storage, txid, arena, body, &columns[..column_count])?;
    check_set_order(
        storage,
        txid,
        arena,
        (body, None),
        query.order_by,
        &columns[..column_count],
    )?;
    let mut target = [ColType::Bool; MAX_PROJ];
    for (column, desc) in columns[..column_count].iter().enumerate() {
        target[column] = exec::catalog_column_type(storage, txid, desc.type_oid)
            .map(|(ctype, _)| ctype)
            .ok_or_else(|| {
                sql_err!(
                    crate::sql::eval::sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-operation column {} type (oid {}) is not supported",
                    column + 1,
                    desc.type_oid
                )
            })?;
    }
    let collations: [Collation; MAX_PROJ] = core::array::from_fn(|index| columns[index].collation);
    let rows = eval_set_tree(
        body,
        storage,
        txid,
        arena,
        params,
        sequences,
        &target[..column_count],
        &collations[..column_count],
        None,
        &mut (0, 0),
    )?;
    let offset = exec::eval_offset_pub(query.offset, arena, params, &bound_hooks, None)?;
    let limit = exec::eval_limit_pub(query.limit, arena, params, &bound_hooks, None)?;
    sort_set_rows(
        storage,
        txid,
        arena,
        rows,
        (body, None),
        query.order_by,
        &columns[..column_count],
        set_sort_bound(query.limit.is_some(), query.with_ties, limit, offset),
        instrument::node(instrument::Role::Sort),
    )?;
    let start = (offset as usize).min(rows.len());
    let mut end = offset.saturating_add(limit).min(rows.len() as u64) as usize;
    if query.with_ties && limit > 0 && end < rows.len() && end > start {
        let boundary = rows[end - 1];
        while end < rows.len()
            && set_rows_tie(
                storage,
                txid,
                boundary,
                rows[end],
                query.order_by,
                &columns[..column_count],
            )?
        {
            end += 1;
        }
    }
    for row in &rows[start..end] {
        let mut values = [Datum::Null; MAX_PROJ];
        decode_set_row(row, column_count, arena, &mut values)?;
        emit(&values[..column_count])?;
    }
    Ok(())
}

/// Decodes the first `width` columns of the set operation row `row`.
fn decode_set_row<'a>(
    row: &'a [u8],
    width: usize,
    arena: &'a Arena,
    values: &mut [Datum<'a>; MAX_PROJ],
) -> Result<(), SqlError> {
    for (column, value) in values.iter_mut().enumerate().take(width) {
        *value = exec::decode_projected_col_record(row, column, arena)?;
    }
    Ok(())
}

/// Whether the reader's current row equals `row` under SQL equality.
fn same_set_row(
    storage: &Storage,
    txid: u32,
    current: Option<&[u8]>,
    row: &[u8],
) -> Result<bool, SqlError> {
    Ok(match current {
        Some(current) => exec::compare_projected_rows(storage, txid, current, row)?.is_eq(),
        None => false,
    })
}

/// Advances past the reader's staged current row and its duplicates and
/// returns how many there were. The staged row counts without comparing it to
/// itself: like PostgreSQL's sorted grouping, only distinct input rows are
/// compared, so a record field without an ordering is reached only when an
/// earlier field ties between two rows.
fn skip_set_duplicates(
    storage: &Storage,
    txid: u32,
    reader: &mut crate::sql::external::ExternalRunReader,
    staged: usize,
) -> Result<u64, SqlError> {
    let mut count = 0u64;
    loop {
        count += 1;
        storage
            .with_block_store(|blocks| reader.advance(blocks))
            .expect("spill-attached block store")?;
        if !same_set_row(storage, txid, reader.row(), reader.output(staged))? {
            return Ok(count);
        }
    }
}

/// Checks a set operation's ORDER BY against its output `columns`, as
/// PostgreSQL's parse analysis does before any branch runs: a key naming no
/// output column fails for every input, empty or not, and in every execution
/// mode.
pub(crate) fn check_set_order(
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    branches: SetOrderBranches<'_, '_>,
    order_by: &[OrderBy<'_>],
    columns: &[ColDesc],
) -> Result<(), SqlError> {
    if order_by.is_empty() {
        return Ok(());
    }
    let mut keys = [(0usize, false, false); MAX_PROJ];
    resolve_set_order(storage, txid, arena, branches, order_by, columns, &mut keys).map(|_| ())
}

/// [`check_set_order`] for a body its caller has not described yet. Returns
/// the body's output columns for the sort, or `None` without an ORDER BY.
pub(crate) fn check_set_body_order<'s, 'a: 's>(
    storage: &'s Storage,
    txid: u32,
    tree: &'a SetTree<'a>,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
    order_by: &[OrderBy<'_>],
) -> Result<Option<[ColDesc<'s>; MAX_PROJ]>, SqlError> {
    if order_by.is_empty() {
        return Ok(None);
    }
    let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
    // The description reads only the enclosing row's types.
    let outer_types = outer.map(super::scope::OuterColumnTypes);
    let count = describe_set_body(
        storage,
        tree,
        txid,
        &mut columns,
        arena,
        None,
        crate::sql::exec::DescriptionTarget::Sql,
        outer_types
            .as_ref()
            .map(|types| types as &dyn ColumnLookup<'_>),
    )?;
    check_set_order(
        storage,
        txid,
        arena,
        (tree, outer),
        order_by,
        &columns[..count],
    )?;
    Ok(Some(columns))
}

fn resolve_set_order(
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    branches: SetOrderBranches<'_, '_>,
    order_by: &[OrderBy<'_>],
    columns: &[ColDesc],
    keys: &mut [(usize, bool, bool); MAX_PROJ],
) -> Result<usize, SqlError> {
    let mut count = 0usize;
    for order in order_by {
        let Some(index) = set_order_column(order, columns) else {
            return Err(set_order_error(
                storage, txid, arena, branches, order, columns,
            ));
        };
        if columns[index].collation_derivation == CollationDerivation::Indeterminate {
            return Err(crate::sql::eval::indeterminate_string_comparison());
        }
        reject_missing_ordering(columns[index].type_oid)?;
        keys[count] = (index, order.descending, order.nulls_first);
        count += 1;
    }
    Ok(count)
}

/// A set operation's tree and the row enclosing it, whose branches a
/// rejected ORDER BY key's error searches.
pub(crate) type SetOrderBranches<'b, 'r> = (&'b SetTree<'b>, Option<&'b dyn ColumnLookup<'r>>);

/// The output column an ORDER BY key over a set operation names: by
/// position, or by an output column's name. PostgreSQL accepts nothing else.
fn set_order_column(order: &OrderBy<'_>, columns: &[ColDesc<'_>]) -> Option<usize> {
    match order.expression {
        Expr::Int(position) if *position >= 1 && (*position as usize) <= columns.len() => {
            Some(*position as usize - 1)
        }
        Expr::Column {
            name,
            qualifier: None,
        }
        | Expr::RoutineParam {
            name,
            qualifier: None,
            ..
        } => columns.iter().position(|column| column.name == *name),
        _ => None,
    }
}

/// PostgreSQL's error for an ORDER BY key over a set operation that names
/// no output column (`transformSetOperationStmt`). The key is analysed
/// first: a column it reads must be an output column, and a missing one is
/// searched for in the branches, `*SELECT* n` in the query's range table.
/// Anything else would add a sort column, which PostgreSQL rejects.
fn set_order_error(
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    (tree, outer): SetOrderBranches<'_, '_>,
    order: &OrderBy<'_>,
    columns: &[ColDesc],
) -> SqlError {
    use crate::sql::error_position as position;
    let expression = order.expression;
    if let Expr::Int(number) = expression {
        return position::at_expression(
            sql_err!(
                sqlstate::INVALID_COLUMN_REFERENCE,
                "ORDER BY position {} is not in select list",
                number
            ),
            expression,
        );
    }
    let mut missing = None;
    if let Err(error) = super::walk_expression_tree(expression, &mut |node| {
        if missing.is_some() {
            return;
        }
        if let Expr::Column { name, qualifier }
        | Expr::RoutineParam {
            name, qualifier, ..
        } = node
            && (qualifier.is_some() || !columns.iter().any(|column| column.name == *name))
        {
            missing = Some((*qualifier, *name));
        }
    }) {
        return error;
    }
    match missing {
        Some((Some(qualifier), name)) => position::column_reference(
            sql_err!(
                sqlstate::UNDEFINED_TABLE,
                "missing FROM-clause entry for table \"{}\"",
                qualifier
            ),
            Some(qualifier),
            name,
        ),
        Some((None, name)) => {
            // The description reads only the enclosing row's types.
            let outer_types = outer.map(super::scope::OuterColumnTypes);
            match missing_set_order_column(
                storage,
                txid,
                arena,
                tree,
                outer_types
                    .as_ref()
                    .map(|types| types as &dyn ColumnLookup<'_>),
                name,
            ) {
                Ok(error) | Err(error) => error,
            }
        }
        None => position::at_expression(
            position::with_hint(
                position::with_detail(
                    sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "invalid UNION/INTERSECT/EXCEPT ORDER BY clause"
                    ),
                    format_args!(
                        "Only result column names can be used, not expressions or functions."
                    ),
                ),
                "Add the expression/function to every SELECT, or move the UNION into a FROM clause.",
            ),
            expression,
        ),
    }
}

/// PostgreSQL's `errorMissingColumn` for a set operation's ORDER BY: the
/// branches' columns are out of reach, so an exact match explains that, and
/// otherwise the closest is suggested.
fn missing_set_order_column<'s>(
    storage: &'s Storage,
    txid: u32,
    arena: &'s Arena,
    tree: &'s SetTree<'s>,
    outer: Option<&'s dyn ColumnLookup<'s>>,
    name: &str,
) -> Result<SqlError, SqlError> {
    use crate::sql::error_position as position;
    let mut leaves = ArenaList::new(arena);
    collect_set_leaves(tree, &mut leaves)?;
    let mut joins = ArenaList::new(arena);
    collect_set_joins(tree, None, &mut joins)?;
    let joins = joins.as_slice();
    let mut suggestion = crate::sql::column_suggestion::ColumnSuggestion::new(None, name);
    let mut exact: Option<&str> = None;
    let mut exact_count = 0usize;
    let mut number = 0usize;
    for (index, leaf) in leaves.as_slice().iter().enumerate() {
        // A VALUES list's later rows are part of its branch.
        if matches!(joins[index], Some(SetJoin::Values)) {
            continue;
        }
        number += 1;
        let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
        let mut types = [0; MAX_PROJ];
        let count = describe_leaf(storage, leaf, txid, &mut columns, arena, &mut types, outer)?;
        let (branch, names) = earlier_branch(number, &columns[..count], arena)?;
        if names.contains(&name) {
            exact_count += 1;
            exact.get_or_insert(branch);
        }
        suggestion.relation(branch, names.iter().copied());
    }
    // Describing a branch may have recorded the same error for its own
    // reference to `name`; this one is about the ORDER BY key.
    let error = position::at_reference(
        position::unannotated(sql_err!(
            sqlstate::UNDEFINED_COLUMN,
            "column \"{}\" does not exist",
            name
        )),
        name,
    );
    Ok(match (exact, exact_count) {
        (Some(_), 2..) => position::with_hint(
            position::with_detail(
                error,
                format_args!(
                    "There are columns named \"{name}\", but they are in tables that cannot be referenced from this part of the query."
                ),
            ),
            "Try using a table-qualified name.",
        ),
        (Some(branch), _) => position::with_detail(
            error,
            format_args!(
                "There is a column named \"{name}\" in table \"{branch}\", but it cannot be referenced from this part of the query."
            ),
        ),
        (None, _) => position::with_column_suggestion(error, &suggestion),
    })
}

fn missing_equality(ctype: ColType) -> bool {
    !ctype.has_default_equality()
}

fn reject_missing_ordering(type_oid: i32) -> Result<(), SqlError> {
    let Some(ctype) = ColType::from_oid(type_oid) else {
        return Ok(());
    };
    if !ctype.has_builtin_ordering() {
        return Err(crate::sql::error_position::missing_ordering_operator(
            &ctype.name(),
        ));
    }
    Ok(())
}

/// Duplicate-removing set operations call each output type's `=` function,
/// which PostgreSQL's executor checks for EXECUTE.
fn require_set_equality_execute(
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    tree: &SetTree<'_>,
    columns: &[ColDesc<'_>],
) -> Result<(), SqlError> {
    use crate::sql::eval::CatalogAccess;
    let catalog = super::storage_catalog(storage, arena, txid);
    if !catalog.builtin_routine_privileges_present() || !set_tree_requires_equality(tree) {
        return Ok(());
    }
    for column in columns {
        let oid = catalog
            .domain_base_type(column.type_oid)
            .map_or(column.type_oid, ColType::oid);
        crate::sql::eval::require_builtin_operator_types_execute(&catalog, "=", Some(oid), oid)?;
    }
    Ok(())
}

fn set_tree_requires_equality(tree: &SetTree<'_>) -> bool {
    match tree {
        SetTree::Select(_) => false,
        SetTree::Op {
            operator,
            all,
            left,
            right,
            ..
        } => {
            !(*operator == SetOp::Union && *all)
                || set_tree_requires_equality(left)
                || set_tree_requires_equality(right)
        }
    }
}

fn compare_set_order(
    storage: &Storage,
    txid: u32,
    columns: &[ColDesc],
    left: &[u8],
    right: &[u8],
    keys: &[(usize, bool, bool)],
) -> Result<core::cmp::Ordering, SqlError> {
    for &(index, descending, nulls_first) in keys {
        let ordering = super::materialize::compare_ordered_key(
            storage,
            txid,
            columns[index].collation,
            (descending, nulls_first),
            exec::ProjectedValue::column(left, index),
            exec::ProjectedValue::column(right, index),
        )?;
        if !ordering.is_eq() {
            return Ok(ordering);
        }
    }
    Ok(core::cmp::Ordering::Equal)
}

fn push_run(
    storage: &Storage,
    reader: &mut crate::sql::external::ExternalRunReader,
    run: ExternalRun,
    sorter: &mut crate::sql::external::ExternalSorter,
    compare: &mut impl FnMut(&[u8], &[u8]) -> Result<core::cmp::Ordering, SqlError>,
) -> Result<(), SqlError> {
    storage
        .with_block_store(|blocks| reader.start(blocks, run))
        .expect("spill-attached block store")?;
    while let Some(row) = reader.row() {
        storage
            .with_block_store(|blocks| sorter.push_encoded(storage, blocks, row, compare))
            .expect("spill-attached block store")?;
        storage
            .with_block_store(|blocks| reader.advance(blocks))
            .expect("spill-attached block store")?;
    }
    Ok(())
}

fn external_set_leaf<'a>(
    select: &'a Select<'a>,
    context: ExternalSetContext<'_, 'a>,
    target: &[ColType],
    sorted: bool,
) -> Result<Option<ExternalRun>, SqlError> {
    let mut sorter = context.storage.external_sorter()?;
    sorter.reset();
    let mut compare = |left: &[u8], right: &[u8]| {
        if sorted {
            exec::compare_projected_rows(context.storage, context.txid, left, right)
        } else {
            Ok(core::cmp::Ordering::Equal)
        }
    };
    select_into_rows_recycling(
        context.storage,
        context.txid,
        select,
        context.arena,
        context.params,
        context.outer,
        context.sequences,
        &mut |values| {
            if values.len() != target.len() {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "each UNION query must have the same number of columns"
                ));
            }
            let mut coerced = [Datum::Null; MAX_PROJ];
            for column in 0..target.len() {
                coerced[column] = coerce_set_value(values[column], target[column], context.arena)?;
            }
            context
                .storage
                .with_block_store(|blocks| {
                    sorter.push_projected_by(
                        context.storage,
                        blocks,
                        target.len(),
                        |column| Ok(coerced[column]),
                        &mut compare,
                    )
                })
                .expect("spill-attached block store")
        },
    )?;
    context
        .storage
        .with_block_store(|blocks| sorter.finish(blocks, &mut compare))
        .expect("spill-attached block store")
}

/// Runs a set tree into one provider-neutral run, numbering its set
/// operations and leaves for EXPLAIN as [`eval_set_tree`] does.
fn external_set_tree<'a>(
    tree: &'a SetTree<'a>,
    context: ExternalSetContext<'_, 'a>,
    target: &[ColType],
    sorted: bool,
    numbers: &mut (u16, u16),
) -> Result<Option<ExternalRun>, SqlError> {
    let SetTree::Op {
        syntax,
        operator,
        all,
        left,
        right,
    } = tree
    else {
        let SetTree::Select(select) = tree else {
            unreachable!()
        };
        let _branch = instrument::enter(instrument::Segment::Branch(numbers.1));
        numbers.1 = numbers.1.saturating_add(1);
        return external_set_leaf(select, context, target, sorted);
    };
    // EXPLAIN shows a `VALUES` list as one scan; its rows are not numbered
    // branches.
    let mut unnumbered = (0, 0);
    let (_values, numbers, node, input) =
        if matches!(syntax, crate::sql::ast::SetOperationSyntax::Values) {
            (
                Some(instrument::enter(instrument::Segment::Branch(u16::MAX))),
                &mut unnumbered,
                instrument::Node::NONE,
                instrument::Node::NONE,
            )
        } else {
            let node = instrument::node(instrument::Role::SetOperation(numbers.0));
            let input = instrument::node(instrument::Role::SetInput(numbers.0));
            numbers.0 = numbers.0.saturating_add(1);
            (None, numbers, node, input)
        };
    let _loop = node.start();
    let input_loop = input.start();
    let merge_inputs = !(*operator == SetOp::Union && *all);
    let left_run = external_set_tree(left, context, target, sorted || merge_inputs, numbers)?;
    let right_run = external_set_tree(right, context, target, sorted || merge_inputs, numbers)?;
    input.rows(left_run.map_or(0, ExternalRun::rows) + right_run.map_or(0, ExternalRun::rows));
    drop(input_loop);
    if *operator == SetOp::Union && !*all && node.hash_agg_sizing().is_some() {
        // The hashed union's rows, read back from its inputs' runs in
        // order; pos3ql's runs are sorted, so the rows arrive in each
        // input's key order rather than its scan's.
        let mut rows = ArenaList::new(context.arena);
        let mut reader = context.storage.external_run_reader()?;
        for run in [left_run, right_run].into_iter().flatten() {
            context
                .storage
                .with_block_store(|blocks| reader.start(blocks, run))
                .expect("spill-attached block store")?;
            while let Some(row) = reader.row() {
                let row: &[u8] = context
                    .arena
                    .alloc_slice_copy(row)
                    .map_err(|_| arena_full())?;
                rows.push(row).map_err(|_| arena_full())?;
                context
                    .storage
                    .with_block_store(|blocks| reader.advance(blocks))
                    .expect("spill-attached block store")?;
            }
        }
        super::group::record_distinct_hash_memory(
            node,
            &[rows.as_slice()],
            target.len(),
            context.storage,
            context.txid,
            context.arena,
        )?;
    }

    let mut sorter = context.storage.external_sorter()?;
    sorter.reset();
    let output_sorted = sorted || merge_inputs;
    let mut output_compare = |left: &[u8], right: &[u8]| {
        if output_sorted {
            exec::compare_projected_rows(context.storage, context.txid, left, right)
        } else {
            Ok(core::cmp::Ordering::Equal)
        }
    };
    if *operator == SetOp::Union && *all {
        let mut reader = context.storage.external_run_reader()?;
        if let Some(run) = left_run {
            push_run(
                context.storage,
                &mut reader,
                run,
                &mut sorter,
                &mut output_compare,
            )?;
        }
        if let Some(run) = right_run {
            push_run(
                context.storage,
                &mut reader,
                run,
                &mut sorter,
                &mut output_compare,
            )?;
        }
    } else if let Some(left_run) = left_run {
        let mut left_reader = context.storage.external_run_reader()?;
        let mut right_reader = context.storage.external_run_reader()?;
        context
            .storage
            .with_block_store(|blocks| left_reader.start(blocks, left_run))
            .expect("spill-attached block store")?;
        if let Some(right_run) = right_run {
            context
                .storage
                .with_block_store(|blocks| right_reader.start(blocks, right_run))
                .expect("spill-attached block store")?;
        }
        while left_reader.row().is_some() {
            let left_length = left_reader.stage_current().expect("current left row");
            let left_count =
                skip_set_duplicates(context.storage, context.txid, &mut left_reader, left_length)?;
            let left_row = left_reader.output(left_length);
            while right_reader
                .row()
                .map(|row| {
                    exec::compare_projected_rows(context.storage, context.txid, row, left_row)
                })
                .transpose()?
                .is_some_and(|order| order.is_lt())
            {
                let right_length = right_reader.stage_current().expect("current right row");
                if *operator == SetOp::Union {
                    context
                        .storage
                        .with_block_store(|blocks| {
                            sorter.push_encoded(
                                context.storage,
                                blocks,
                                right_reader.output(right_length),
                                &mut output_compare,
                            )
                        })
                        .expect("spill-attached block store")?;
                }
                skip_set_duplicates(
                    context.storage,
                    context.txid,
                    &mut right_reader,
                    right_length,
                )?;
            }
            let mut right_count = 0u64;
            while same_set_row(context.storage, context.txid, right_reader.row(), left_row)? {
                right_count += 1;
                context
                    .storage
                    .with_block_store(|blocks| right_reader.advance(blocks))
                    .expect("spill-attached block store")?;
            }
            let copies = match (*operator, *all) {
                (SetOp::Union, false) => 1,
                (SetOp::Intersect, true) => left_count.min(right_count),
                (SetOp::Intersect, false) => u64::from(right_count > 0),
                (SetOp::Except, true) => left_count.saturating_sub(right_count),
                (SetOp::Except, false) => u64::from(right_count == 0),
                _ => unreachable!(),
            };
            for _ in 0..copies {
                context
                    .storage
                    .with_block_store(|blocks| {
                        sorter.push_encoded(context.storage, blocks, left_row, &mut output_compare)
                    })
                    .expect("spill-attached block store")?;
            }
        }
        if *operator == SetOp::Union && !*all {
            while right_reader.row().is_some() {
                let right_length = right_reader.stage_current().expect("current right row");
                context
                    .storage
                    .with_block_store(|blocks| {
                        sorter.push_encoded(
                            context.storage,
                            blocks,
                            right_reader.output(right_length),
                            &mut output_compare,
                        )
                    })
                    .expect("spill-attached block store")?;
                skip_set_duplicates(
                    context.storage,
                    context.txid,
                    &mut right_reader,
                    right_length,
                )?;
            }
        }
    } else if *operator == SetOp::Union && !*all {
        let mut reader = context.storage.external_run_reader()?;
        if let Some(run) = right_run {
            context
                .storage
                .with_block_store(|blocks| reader.start(blocks, run))
                .expect("spill-attached block store")?;
            while reader.row().is_some() {
                let right_length = reader.stage_current().expect("current right row");
                context
                    .storage
                    .with_block_store(|blocks| {
                        sorter.push_encoded(
                            context.storage,
                            blocks,
                            reader.output(right_length),
                            &mut output_compare,
                        )
                    })
                    .expect("spill-attached block store")?;
                skip_set_duplicates(context.storage, context.txid, &mut reader, right_length)?;
            }
        }
    }
    let run = context
        .storage
        .with_block_store(|blocks| sorter.finish(blocks, &mut output_compare))
        .expect("spill-attached block store")?;
    node.rows(run.map_or(0, ExternalRun::rows));
    Ok(run)
}

/// Streams a set-operation body from immutable provider-neutral runs. This is
/// the retention-free row-source seam used by INSERT/CTAS and derived
/// consumers; decoded values borrow only the reader's current row.
#[expect(
    clippy::too_many_arguments,
    reason = "set-operation execution plumbing"
)]
pub(crate) fn external_set_body_into<'a>(
    storage: &Storage,
    txid: u32,
    tree: &'a SetTree<'a>,
    order_by: &'a [OrderBy<'a>],
    limit: Option<&'a Expr<'a>>,
    offset: Option<&'a Expr<'a>>,
    with_ties: bool,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn SequenceAccess>,
    emit: &mut crate::sql::query::RowSink<'_>,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<(), SqlError> {
    let bound_catalog = super::storage_catalog(storage, arena, txid);
    let bound_queries = super::ProceduralSubqueries { storage, txid };
    let bound_hooks = crate::sql::eval::EvalHooks {
        catalog: Some(&bound_catalog),
        subquery_executor: Some(&bound_queries),
        sequences,
        ..crate::sql::eval::NO_HOOKS
    };

    let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
    // The description reads only the enclosing row's types.
    let outer_types = outer.map(super::scope::OuterColumnTypes);
    let column_count = describe_set_body(
        storage,
        tree,
        txid,
        &mut columns,
        arena,
        None,
        crate::sql::exec::DescriptionTarget::Sql,
        outer_types
            .as_ref()
            .map(|types| types as &dyn ColumnLookup<'_>),
    )?;
    require_set_equality_execute(storage, txid, arena, tree, &columns[..column_count])?;
    check_set_order(
        storage,
        txid,
        arena,
        (tree, outer),
        order_by,
        &columns[..column_count],
    )?;
    let mut target = [ColType::Bool; MAX_PROJ];
    for column in 0..column_count {
        target[column] = exec::catalog_column_type(storage, txid, columns[column].type_oid)
            .map(|(ctype, _)| ctype)
            .ok_or_else(|| {
                sql_err!(
                    crate::sql::eval::sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-operation column {} type (oid {}) is not supported",
                    column + 1,
                    columns[column].type_oid
                )
            })?;
    }
    let stages = instrument::Stages::current();
    let _stages = stages.start();
    let below_limit = stages.below_limit();
    let Some(run) = external_set_tree(
        tree,
        ExternalSetContext {
            storage,
            txid,
            arena,
            params,
            sequences,
            outer,
        },
        &target[..column_count],
        false,
        &mut (0, 0),
    )?
    else {
        return Ok(());
    };
    let limit_written = limit.is_some();
    let offset = exec::eval_offset_pub(offset, arena, params, &bound_hooks, outer)?;
    let limit = exec::eval_limit_pub(limit, arena, params, &bound_hooks, outer)?;
    // A trailing ORDER BY needs one final provider-neutral sort. Set-operation
    // output without ORDER BY retains the multiset merge order.
    let run = if order_by.is_empty() {
        run
    } else {
        let mut keys = [(0usize, false, false); MAX_PROJ];
        let key_count = resolve_set_order(
            storage,
            txid,
            arena,
            (tree, outer),
            order_by,
            &columns[..column_count],
            &mut keys,
        )?;
        let mut reader = storage.external_run_reader()?;
        let mut sorter = storage.external_sorter()?;
        sorter.reset();
        sorter.size_as_postgres(
            instrument::SortTuples::new(
                None,
                0,
                set_sort_bound(limit_written, with_ties, limit, offset).is_some(),
            )?,
            set_sort_bound(limit_written, with_ties, limit, offset),
            txid,
        );
        let mut compare = |left: &[u8], right: &[u8]| {
            compare_set_order(
                storage,
                txid,
                &columns[..column_count],
                left,
                right,
                &keys[..key_count],
            )
        };
        push_run(storage, &mut reader, run, &mut sorter, &mut compare)?;
        if let Some(bound) = set_sort_bound(limit_written, with_ties, limit, offset) {
            sorter.keep_least(storage, bound, &mut compare)?;
        }
        let sorted = storage
            .with_block_store(|blocks| sorter.finish(blocks, &mut compare))
            .expect("spill-attached block store")?
            .unwrap_or(run);
        if let Some(space) = sorter.space() {
            stages.sort.sorted(space);
        }
        sorted
    };
    let mut reader = storage.external_run_reader()?;
    storage
        .with_block_store(|blocks| reader.start(blocks, run))
        .expect("spill-attached block store")?;
    let window = offset.saturating_add(limit);
    let mut logical = 0u64;
    let mut boundary_len = 0usize;
    while let Some(context) = reader.context() {
        let tied = with_ties
            && limit > 0
            && logical >= window
            && boundary_len > 0
            && set_rows_tie(
                storage,
                txid,
                &context.boundary[..boundary_len],
                context.row,
                order_by,
                &columns[..column_count],
            )?;
        if logical >= window && !tied {
            break;
        }
        below_limit.row();
        if logical >= offset {
            stages.limit.row();
            let mut values = [Datum::Null; MAX_PROJ];
            decode_set_row(context.row, column_count, arena, &mut values)?;
            emit(&values[..column_count])?;
        }
        if with_ties && limit > 0 && logical + 1 == window {
            context.boundary[..context.row.len()].copy_from_slice(context.row);
            boundary_len = context.row.len();
        }
        logical += 1;
        storage
            .with_block_store(|blocks| reader.advance(blocks))
            .expect("spill-attached block store")?;
    }
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "set-query execution plumbing")]
fn external_set_query<'a>(
    storage: &Storage,
    txid: u32,
    tree: &'a SetTree<'a>,
    query: &'a SetQuery<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn SequenceAccess>,
    target: &[ColType],
    columns: &[ColDesc<'a>],
    responder: &mut Responder,
) -> Outcome {
    let bound_catalog = super::storage_catalog(storage, arena, txid);
    let bound_queries = super::ProceduralSubqueries { storage, txid };
    let bound_hooks = crate::sql::eval::EvalHooks {
        catalog: Some(&bound_catalog),
        subquery_executor: Some(&bound_queries),
        sequences,
        ..crate::sql::eval::NO_HOOKS
    };

    let stages = instrument::Stages::current();
    let _stages = stages.start();
    let below_limit = stages.below_limit();
    let run = match external_set_tree(
        tree,
        ExternalSetContext {
            storage,
            txid,
            arena,
            params,
            sequences,
            outer: None,
        },
        target,
        false,
        &mut (0, 0),
    ) {
        Ok(run) => run,
        Err(error) => return sql_fail(error),
    };
    let offset = match exec::eval_offset_pub(query.offset, arena, params, &bound_hooks, None) {
        Ok(offset) => offset,
        Err(error) => return sql_fail(error),
    };
    let limit = match exec::eval_limit_pub(query.limit, arena, params, &bound_hooks, None) {
        Ok(limit) => limit,
        Err(error) => return sql_fail(error),
    };
    responder.row_description(columns)?;
    let Some(run) = run else {
        responder.command_complete("SELECT 0")?;
        return sql_ok();
    };
    // A trailing ORDER BY needs one final provider-neutral sort. Set-operation
    // output without ORDER BY retains UNION ALL's left-then-right order.
    let run = if query.order_by.is_empty() {
        run
    } else {
        let mut keys = [(0usize, false, false); MAX_PROJ];
        let key_count = match resolve_set_order(
            storage,
            txid,
            arena,
            (tree, None),
            query.order_by,
            columns,
            &mut keys,
        ) {
            Ok(count) => count,
            Err(error) => return sql_fail(error),
        };
        let mut reader = match storage.external_run_reader() {
            Ok(reader) => reader,
            Err(error) => return sql_fail(error),
        };
        let mut sorter = match storage.external_sorter() {
            Ok(sorter) => sorter,
            Err(error) => return sql_fail(error),
        };
        sorter.reset();
        let tuples = match instrument::SortTuples::new(
            None,
            0,
            set_sort_bound(query.limit.is_some(), query.with_ties, limit, offset).is_some(),
        ) {
            Ok(tuples) => tuples,
            Err(error) => return sql_fail(error),
        };
        sorter.size_as_postgres(
            tuples,
            set_sort_bound(query.limit.is_some(), query.with_ties, limit, offset),
            txid,
        );
        let mut compare = |left: &[u8], right: &[u8]| {
            compare_set_order(storage, txid, columns, left, right, &keys[..key_count])
        };
        if let Err(error) = push_run(storage, &mut reader, run, &mut sorter, &mut compare) {
            return sql_fail(error);
        }
        if let Some(bound) = set_sort_bound(query.limit.is_some(), query.with_ties, limit, offset)
            && let Err(error) = sorter.keep_least(storage, bound, &mut compare)
        {
            return sql_fail(error);
        }
        let sorted = match storage
            .with_block_store(|blocks| sorter.finish(blocks, &mut compare))
            .expect("spill-attached block store")
        {
            Ok(Some(run)) => run,
            Ok(None) => unreachable!("sorting a non-empty run stays non-empty"),
            Err(error) => return sql_fail(error),
        };
        if let Some(space) = sorter.space() {
            stages.sort.sorted(space);
        }
        sorted
    };
    let mut reader = match storage.external_run_reader() {
        Ok(reader) => reader,
        Err(error) => return sql_fail(error),
    };
    if let Err(error) = storage
        .with_block_store(|blocks| reader.start(blocks, run))
        .expect("spill-attached block store")
    {
        return sql_fail(error);
    }
    let mut logical = 0u64;
    let mut emitted = 0u64;
    let window = offset.saturating_add(limit);
    let mut boundary_len = 0usize;
    while reader.row().is_some() {
        let keep_scanning = {
            let context = reader.context().expect("current external set row");
            let tied = if query.with_ties && limit > 0 && logical >= window && boundary_len > 0 {
                match set_rows_tie(
                    storage,
                    txid,
                    &context.boundary[..boundary_len],
                    context.row,
                    query.order_by,
                    columns,
                ) {
                    Ok(value) => value,
                    Err(error) => return sql_fail(error),
                }
            } else {
                false
            };
            if logical >= window && !tied {
                false
            } else {
                below_limit.row();
                if logical >= offset {
                    stages.limit.row();
                    let mut values = [Datum::Null; MAX_PROJ];
                    for (column, value) in values.iter_mut().enumerate().take(target.len()) {
                        *value = match exec::decode_projected_col_record(context.row, column, arena)
                        {
                            Ok(value) => value,
                            Err(error) => return sql_fail(error),
                        };
                    }
                    match super::emit_data_row(
                        storage,
                        txid,
                        arena,
                        responder,
                        &values[..target.len()],
                    ) {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => return sql_fail(error),
                        Err(wire) => return Err(wire),
                    }
                    emitted += 1;
                }
                if query.with_ties && limit > 0 && logical + 1 == window {
                    context.boundary[..context.row.len()].copy_from_slice(context.row);
                    boundary_len = context.row.len();
                }
                logical += 1;
                true
            }
        };
        if !keep_scanning {
            break;
        }
        if let Err(error) = storage
            .with_block_store(|blocks| reader.advance(blocks))
            .expect("spill-attached block store")
        {
            return sql_fail(error);
        }
    }
    let tag = stack_format!(48, "SELECT {}", emitted);
    responder.command_complete(tag.as_str())?;
    sql_ok()
}

/// Walks a set tree collecting its SELECT leaves left-to-right.
pub(super) fn collect_set_leaves<'a>(
    tree: &'a SetTree<'a>,
    out: &mut ArenaList<'a, &'a Select<'a>>,
) -> Result<(), SqlError> {
    match tree {
        SetTree::Select(s) => out.push(s).map_err(|_| arena_full()),
        SetTree::Op { left, right, .. } => {
            collect_set_leaves(left, out)?;
            collect_set_leaves(right, out)
        }
    }
}

/// Visits each branch of a set operation in order, analysing each later
/// branch with the earlier ones as `*SELECT* n` in reach of a missing
/// column's spelling suggestion (see [`crate::sql::column_suggestion::with_set_branches`]).
/// A `VALUES` list's rows are not branches.
pub(super) fn visit_set_branches<'a, 'o>(
    tree: &'a SetTree<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'o>>,
    visit: &mut dyn FnMut(&'a Select<'a>) -> Result<(), SqlError>,
) -> Result<(), SqlError>
where
    'a: 'o,
{
    let mut leaves = ArenaList::new(arena);
    collect_set_leaves(tree, &mut leaves)?;
    let leaves = leaves.as_slice();
    let mut joins = ArenaList::new(arena);
    collect_set_joins(tree, None, &mut joins)?;
    let joins = joins.as_slice();
    let branches = arena
        .alloc_slice_with(leaves.len(), |_| ("", &[] as &[&str]))
        .map_err(|_| arena_full())?;
    for (index, leaf) in leaves.iter().enumerate() {
        if index == 0 || matches!(joins[index], Some(SetJoin::Values)) {
            visit(leaf)?;
        } else {
            crate::sql::column_suggestion::with_set_branches(&branches[..index], || visit(leaf))?;
        }
        if index + 1 < leaves.len() {
            let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
            let mut types = [0; MAX_PROJ];
            // The description reads only the enclosing row's types.
            let outer_types = outer.map(super::scope::OuterColumnTypes);
            let count = describe_leaf(
                storage,
                leaf,
                txid,
                &mut columns,
                arena,
                &mut types,
                outer_types
                    .as_ref()
                    .map(|types| types as &dyn ColumnLookup<'_>),
            )?;
            branches[index] = earlier_branch(index + 1, &columns[..count], arena)?;
        }
    }
    Ok(())
}

/// Runs `analyse` again, the pass over branch `index` of `tree` that found a
/// column missing, with the branches before it as `*SELECT* n` in reach of
/// the column's spelling suggestion, as [`visit_set_branches`] does for a
/// pass that walks the branches in order. `outer` is the enclosing row that
/// correlated branches read.
pub(super) fn reanalyse_with_earlier_branches(
    tree: &SetTree<'_>,
    index: usize,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    outer: Option<&dyn ColumnLookup<'_>>,
    analyse: &mut dyn FnMut() -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let mut leaves = ArenaList::new(arena);
    collect_set_leaves(tree, &mut leaves)?;
    let mut joins = ArenaList::new(arena);
    collect_set_joins(tree, None, &mut joins)?;
    let (leaves, joins) = (leaves.as_slice(), joins.as_slice());
    if index == 0 || matches!(joins[index], Some(SetJoin::Values)) {
        return analyse();
    }
    let branches = arena
        .alloc_slice_with(index, |_| ("", &[] as &[&str]))
        .map_err(|_| arena_full())?;
    // The description reads only the enclosing row's types.
    let outer_types = outer.map(super::scope::OuterColumnTypes);
    for (number, leaf) in leaves[..index].iter().enumerate() {
        let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
        let mut types = [0; MAX_PROJ];
        let count = describe_leaf(
            storage,
            leaf,
            txid,
            &mut columns,
            arena,
            &mut types,
            outer_types
                .as_ref()
                .map(|types| types as &dyn ColumnLookup<'_>),
        )?;
        branches[number] = earlier_branch(number + 1, &columns[..count], arena)?;
    }
    crate::sql::column_suggestion::with_set_branches(branches, analyse)
}

/// An earlier set-operation branch as PostgreSQL names it in the range
/// table: `*SELECT* n` with the branch's output column names.
fn earlier_branch<'a>(
    number: usize,
    columns: &[ColDesc<'_>],
    arena: &'a Arena,
) -> Result<(&'a str, &'a [&'a str]), SqlError> {
    let name = arena
        .alloc_str_display(format_args!("*SELECT* {number}"))
        .map_err(|_| arena_full())?;
    let names = arena
        .alloc_slice_with(columns.len(), |_| "")
        .map_err(|_| arena_full())?;
    for (target, column) in names.iter_mut().zip(columns) {
        *target = arena.alloc_str(column.name).map_err(|_| arena_full())?;
    }
    Ok((name, names))
}

/// The set operation that combines a leaf with the leaves before it, which
/// names it in PostgreSQL's errors.
#[derive(Clone, Copy)]
enum SetJoin {
    Operator(SetOp),
    Values,
}

impl SetJoin {
    fn name(join: Option<Self>) -> &'static str {
        match join {
            Some(Self::Operator(SetOp::Intersect)) => "INTERSECT",
            Some(Self::Operator(SetOp::Except)) => "EXCEPT",
            Some(Self::Values) => "VALUES",
            Some(Self::Operator(SetOp::Union)) | None => "UNION",
        }
    }
}

/// For each leaf in order, the operation of the node where it first meets an
/// earlier leaf: the node whose right input it leads.
fn collect_set_joins<'a>(
    tree: &'a SetTree<'a>,
    joined: Option<SetJoin>,
    out: &mut ArenaList<'a, Option<SetJoin>>,
) -> Result<(), SqlError> {
    match tree {
        SetTree::Select(_) => out.push(joined).map_err(|_| arena_full()),
        SetTree::Op {
            syntax,
            operator,
            left,
            right,
            ..
        } => {
            collect_set_joins(left, joined, out)?;
            collect_set_joins(
                right,
                Some(match syntax {
                    crate::sql::ast::SetOperationSyntax::Values => SetJoin::Values,
                    crate::sql::ast::SetOperationSyntax::Explicit => SetJoin::Operator(*operator),
                }),
                out,
            )
        }
    }
}

/// PostgreSQL positions a set operation's column error at the right input's
/// column, which a leaf written without a star names directly.
fn at_leaf_column(error: SqlError, leaf: &Select<'_>, column: usize) -> SqlError {
    if leaf.set_body.is_some()
        || leaf
            .items
            .iter()
            .any(|item| !matches!(item, SelectItem::Expr { .. }))
    {
        return error;
    }
    match leaf.items.get(column) {
        Some(SelectItem::Expr { expression, .. }) => {
            crate::sql::error_position::at_expression(error, expression)
        }
        _ => error,
    }
}

/// Whether a set-operation leaf's `c`-th output column is an untyped UNKNOWN
/// (a bare NULL or parameter), which the describe path coerces to text but a
/// set operation should let adopt another branch's type.
fn leaf_col_unknown<'a>(
    storage: &Storage,
    s: &'a Select<'a>,
    c: usize,
    txid: u32,
    arena: &'a Arena,
) -> bool {
    if s.set_body.is_some() {
        return false;
    }
    // Find the c-th expression item (wildcards expand to typed columns, never
    // unknown, so they only advance the index).
    let mut idx = 0usize;
    for item in s.items {
        match item {
            SelectItem::Expr { expression, .. } => {
                if idx == c {
                    // A cast is a typed boundary even when catalog-free
                    // inference cannot name its user-defined target. Treating
                    // such a cast as UNKNOWN makes identical composite
                    // branches collapse to text.
                    if matches!(expression, Expr::Cast { .. }) {
                        return false;
                    }
                    // A subquery's output is typed, its untyped literals
                    // resolved inside it, though catalog-free inference
                    // cannot see the type.
                    if matches!(
                        expression,
                        Expr::Subquery(_) | Expr::ArraySubquery(_) | Expr::RowSubquery { .. }
                    ) {
                        return false;
                    }
                    // An untyped literal stays unknown whatever the FROM.
                    if matches!(
                        exec::infer_type_pub(expression, None).map(|t| t.0),
                        Ok(crate::sql::types::oid::UNKNOWN)
                    ) {
                        return true;
                    }
                    let scratch_mark = arena.mark();
                    let raw = match &s.from {
                        None => exec::infer_type_pub(expression, None).map(|t| t.0),
                        Some(f) => QueryScope::resolve_schema(storage, f, txid, arena, None)
                            .and_then(|sc| {
                                infer_scope_type(expression, &sc, storage, txid, arena).map(|t| t.0)
                            }),
                    };
                    // Inference retains only an owned OID/error, not its
                    // temporary FROM scope or catalog rows.
                    unsafe { arena.rewind_to(scratch_mark) };
                    // infer_scope_type already coerces UNKNOWN→TEXT, so only the
                    // FROM-less path (raw infer) can report UNKNOWN.
                    return matches!(raw, Ok(crate::sql::types::oid::UNKNOWN));
                }
                idx += 1;
            }
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) | SelectItem::RecordStar(_) => {
                return false;
            }
        }
    }
    false
}

/// Column descriptions of a set-operation leaf (FROM-less or table-backed).
fn describe_leaf<'a, 'o>(
    storage: &'a Storage,
    s: &'a Select<'a>,
    txid: u32,
    columns: &mut [ColDesc<'a>],
    arena: &'a Arena,
    type_oids: &mut [i32],
    outer: Option<&dyn ColumnLookup<'o>>,
) -> Result<usize, SqlError>
where
    'a: 'o,
{
    let mark = arena.mark();
    let result = (|| {
        let count = describe_leaf_inner(storage, s, txid, columns, arena, type_oids, outer)?;
        let mut names = [crate::storage::SqlName::EMPTY; MAX_PROJ];
        for (name, column) in names.iter_mut().zip(&columns[..count]) {
            *name = crate::storage::SqlName::parse(column.name)?;
        }
        Ok((count, names))
    })();
    // Only scalar descriptor fields and owned names escape the describe scope.
    unsafe {
        arena.rewind_to(mark);
    }
    let (count, names) = result?;
    for (column, name) in columns[..count].iter_mut().zip(&names[..count]) {
        column.name = arena.alloc_str(name.as_str()).map_err(|_| arena_full())?;
    }
    Ok(count)
}

fn describe_leaf_inner<'a, 'o>(
    storage: &'a Storage,
    s: &'a Select<'a>,
    txid: u32,
    columns: &mut [ColDesc<'a>],
    arena: &'a Arena,
    type_oids: &mut [i32],
    outer: Option<&dyn ColumnLookup<'o>>,
) -> Result<usize, SqlError>
where
    'a: 'o,
{
    if let Some(tree) = s.set_body {
        return describe_set_body(
            storage,
            tree,
            txid,
            columns,
            arena,
            Some(type_oids),
            crate::sql::exec::DescriptionTarget::Sql,
            outer,
        );
    }
    if outer.is_some() {
        let count = super::describe_select(
            s,
            storage,
            txid,
            arena,
            columns,
            crate::sql::exec::DescriptionTarget::Sql,
            outer,
        )?;
        for (output, column) in type_oids.iter_mut().zip(&columns[..count]) {
            *output = column.type_oid;
        }
        return Ok(count);
    }
    match &s.from {
        None => {
            let count = super::describe_catalog_items(
                s.items,
                None,
                storage,
                txid,
                arena,
                columns,
                crate::sql::exec::DescriptionTarget::Sql,
            )?;
            super::srf::preserve_projection_type_identities(
                s.items,
                None,
                &exec::CatalogCols {
                    remote_ctid: false,
                    definition: None,
                    alias: None,
                    output_aliases: &[],
                    storage,
                    txid,
                    arena,
                },
                &columns[..count],
                &mut type_oids[..count],
            )?;
            Ok(count)
        }
        Some(from) => {
            let scope = QueryScope::resolve_schema(storage, from, txid, arena, None)?;
            let count = describe_scope_items(
                s.items,
                &scope,
                None,
                storage,
                txid,
                arena,
                columns,
                crate::sql::exec::DescriptionTarget::Sql,
            )?;
            super::srf::preserve_projection_type_identities(
                s.items,
                Some(&scope),
                &super::CatalogScopeCols {
                    scope: &scope,
                    outer: None,
                    storage,
                    txid,
                    arena,
                },
                &columns[..count],
                &mut type_oids[..count],
            )?;
            Ok(count)
        }
    }
}

#[derive(Clone, Copy)]
struct SetColumnCollation {
    value: Collation,
    derivation: CollationDerivation,
}

impl SetColumnCollation {
    const NONE: Self = Self {
        value: Collation::None,
        derivation: CollationDerivation::None,
    };
}

fn merge_set_collations(
    left: SetColumnCollation,
    right: SetColumnCollation,
    allow_indeterminate: bool,
) -> Result<SetColumnCollation, SqlError> {
    use CollationDerivation::{Explicit, Implicit, Indeterminate, None};

    let merged = match (left.derivation, right.derivation) {
        (None, _) => right,
        (_, None) => left,
        (Explicit, Explicit) if left.value != right.value => {
            return Err(sql_err!(
                sqlstate::COLLATION_MISMATCH,
                "collation mismatch between explicit collations \"{}\" and \"{}\"",
                left.value.name(),
                right.value.name()
            ));
        }
        (Explicit, _) => left,
        (_, Explicit) => right,
        (Indeterminate, Indeterminate) => SetColumnCollation {
            value: Collation::None,
            derivation: Indeterminate,
        },
        (Indeterminate, _) => right,
        (_, Indeterminate) => left,
        (Implicit, Implicit)
            if left.value != Collation::Default
                && right.value != Collation::Default
                && left.value != right.value =>
        {
            SetColumnCollation {
                value: Collation::None,
                derivation: Indeterminate,
            }
        }
        (Implicit, Implicit) if left.value == Collation::Default => right,
        (Implicit, Implicit) => left,
    };
    if merged.derivation == Indeterminate && !allow_indeterminate {
        return Err(sql_err!(
            sqlstate::COLLATION_MISMATCH,
            "collation mismatch between implicit collations \"{}\" and \"{}\"",
            left.value.name(),
            right.value.name()
        ));
    }
    Ok(merged)
}

fn describe_set_collations(
    tree: &SetTree<'_>,
    column_count: usize,
    leaves: &[SetColumnCollation],
    next_leaf: &mut usize,
    workspace: &mut [SetColumnCollation],
    next_node: &mut usize,
) -> Result<usize, SqlError> {
    let output = *next_node;
    *next_node += 1;
    match tree {
        SetTree::Select(_) => {
            let source = *next_leaf * column_count;
            let destination = output * column_count;
            workspace[destination..destination + column_count]
                .copy_from_slice(&leaves[source..source + column_count]);
            *next_leaf += 1;
        }
        SetTree::Op {
            operator,
            all,
            left,
            right,
            ..
        } => {
            let left = describe_set_collations(
                left,
                column_count,
                leaves,
                next_leaf,
                workspace,
                next_node,
            )?;
            let right = describe_set_collations(
                right,
                column_count,
                leaves,
                next_leaf,
                workspace,
                next_node,
            )?;
            let allow_indeterminate = *operator == SetOp::Union && *all;
            let left = left * column_count;
            let right = right * column_count;
            let output = output * column_count;
            for column in 0..column_count {
                let mut result = merge_set_collations(
                    workspace[left + column],
                    workspace[right + column],
                    allow_indeterminate,
                )?;
                if result.derivation == CollationDerivation::Explicit {
                    result.derivation = CollationDerivation::Implicit;
                }
                workspace[output + column] = result;
            }
        }
    }
    Ok(output)
}

/// A set operation keeps the first leaf's output identity. Record output is
/// no exception: carry its registered shape with that description so a derived
/// set source remains a typed composite instead of an anonymous record.
fn register_first_leaf_record_shapes(
    storage: &Storage,
    statement: &Select,
    txid: u32,
    arena: &Arena,
    columns: &mut [ColDesc],
    count: usize,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<(), SqlError> {
    if !columns[..count]
        .iter()
        .any(|column| column.type_oid == crate::sql::types::oid::RECORD)
    {
        return Ok(());
    }
    let mark = arena.mark();
    let result =
        register_record_shapes_inner(storage, statement, txid, arena, columns, count, outer);
    // Record fields live in the arena's persistent tail; descriptors retain handles only.
    unsafe {
        arena.rewind_to(mark);
    }
    result
}

fn register_record_shapes_inner(
    storage: &Storage,
    statement: &Select,
    txid: u32,
    arena: &Arena,
    columns: &mut [ColDesc],
    count: usize,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<(), SqlError> {
    let scope = statement
        .from
        .as_ref()
        .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, outer))
        .transpose()?;
    let scope = scope.as_ref();
    let resolver = super::subquery::SubqueryColumns {
        scope,
        outer,
        catalog: exec::CatalogCols {
            remote_ctid: false,
            definition: None,
            alias: None,
            output_aliases: &[],
            storage,
            txid,
            arena,
        },
    };
    let mut slot = 0usize;
    for item in statement.items {
        match item {
            SelectItem::Wildcard(_) => slot += scope.map_or(0, QueryScope::star_columns),
            SelectItem::TableWildcard(name) => {
                slot += scope
                    .and_then(|scope| scope.qualified_star_columns(name).ok())
                    .unwrap_or(0);
            }
            SelectItem::RecordStar(base) => {
                slot += exec::record_shape_metadata(base, &resolver, |_, _| {})?
                    .ok_or_else(|| exec::could_not_identify("*"))?;
            }
            SelectItem::Expr { expression, .. } => {
                if slot < count && columns[slot].type_oid == crate::sql::types::oid::RECORD {
                    let handle = exec::register_shape_for(expression, &resolver, arena)?;
                    if let Some(handle) = handle {
                        columns[slot].type_mod = handle;
                    }
                }
                slot += 1;
            }
        }
    }
    Ok(())
}

/// The common type of two set-operation columns: equal types, the numeric
/// tower, or (else) an error signalled by None.
pub(crate) fn coerce_set_value<'a>(
    value: Datum<'a>,
    target: ColType,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    match (value, target) {
        (value @ Datum::Composite { slot, .. }, ColType::Composite(expected))
            if Some(slot) == expected =>
        {
            Ok(value)
        }
        (value @ Datum::CompositeText { slot, .. }, ColType::Composite(expected))
            if Some(slot) == expected =>
        {
            Ok(value)
        }
        (value, target) => crate::sql::eval::cast_to(value, target, arena),
    }
}

pub(crate) fn unify_set_type(a: ColType, b: ColType) -> Option<ColType> {
    if a == b {
        return Some(a);
    }
    // Catalog object aliases are OID domains. Set operations erase that
    // alias, exactly as PostgreSQL does when an OID catalog column meets a
    // `regclass`/`regproc`-style expression.
    if (a == ColType::Oid && b.is_reg_object()) || (b == ColType::Oid && a.is_reg_object()) {
        return Some(ColType::Oid);
    }
    // The full numeric tower — omitting int2 or real here left `smallint UNION
    // integer` and `real UNION double precision` failing to unify.
    let numeric = |t| {
        matches!(
            t,
            ColType::Int2
                | ColType::Int4
                | ColType::Int8
                | ColType::Float4
                | ColType::Float8
                | ColType::Numeric
        )
    };
    if numeric(a) && numeric(b) {
        return Some(exec::unify_numeric_tower(a, b));
    }
    // The string category: PostgreSQL's select_common_type keeps the
    // running type unless it is not the preferred `text` and only it casts
    // implicitly to the next one, so `varchar UNION text` stays varchar.
    let string = |t| {
        matches!(
            t,
            ColType::Text | ColType::Varchar | ColType::Bpchar | ColType::Name
        )
    };
    if string(a) && string(b) {
        let implicit = |from, to| from != ColType::Name || to == ColType::Text;
        return Some(if a != ColType::Text && implicit(a, b) && !implicit(b, a) {
            b
        } else {
            a
        });
    }
    None
}

/// Materializes a set tree to self-describing rows, coercing every leaf's rows
/// to the columns' common `target` types so the combining operators can match
/// rows by their encoded bytes. Its set operations are numbered in pre-order
/// from `numbers.0` and its leaves left to right from `numbers.1`, as EXPLAIN
/// numbers them; a `VALUES` list is one leaf of neither kind.
#[expect(
    clippy::too_many_arguments,
    reason = "set evaluation carries its scope and its EXPLAIN numbering"
)]
fn eval_set_tree<'a>(
    tree: &'a SetTree<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn SequenceAccess>,
    target: &[ColType],
    collations: &[Collation],
    outer: Option<&dyn ColumnLookup<'a>>,
    numbers: &mut (u16, u16),
) -> Result<&'a mut [&'a [u8]], SqlError> {
    match tree {
        SetTree::Select(s) => {
            let _branch = instrument::enter(instrument::Segment::Branch(numbers.1));
            numbers.1 = numbers.1.saturating_add(1);
            eval_set_leaf(s, storage, txid, arena, params, sequences, target, outer)
        }
        SetTree::Op {
            syntax: crate::sql::ast::SetOperationSyntax::Values,
            operator,
            all,
            left,
            right,
        } => {
            // EXPLAIN shows a `VALUES` list as one scan; its rows are not
            // numbered branches.
            let _values = instrument::enter(instrument::Segment::Branch(u16::MAX));
            let mut unnumbered = (0, 0);
            let l = eval_set_tree(
                left,
                storage,
                txid,
                arena,
                params,
                sequences,
                target,
                collations,
                outer,
                &mut unnumbered,
            )?;
            let r = eval_set_tree(
                right,
                storage,
                txid,
                arena,
                params,
                sequences,
                target,
                collations,
                outer,
                &mut unnumbered,
            )?;
            combine_sets(storage, txid, collations, *operator, *all, l, r, arena)
        }
        SetTree::Op {
            operator,
            all,
            left,
            right,
            ..
        } => {
            let node = instrument::node(instrument::Role::SetOperation(numbers.0));
            let input = instrument::node(instrument::Role::SetInput(numbers.0));
            numbers.0 = numbers.0.saturating_add(1);
            let _loop = node.start();
            let input_loop = input.start();
            let l = eval_set_tree(
                left, storage, txid, arena, params, sequences, target, collations, outer, numbers,
            )?;
            let r = eval_set_tree(
                right, storage, txid, arena, params, sequences, target, collations, outer, numbers,
            )?;
            input.rows((l.len() + r.len()) as u64);
            drop(input_loop);
            if *operator == SetOp::Union && !*all {
                super::group::record_distinct_hash_memory(
                    node,
                    &[l, r],
                    collations.len(),
                    storage,
                    txid,
                    arena,
                )?;
            }
            let combined = combine_sets(storage, txid, collations, *operator, *all, l, r, arena)?;
            node.rows(combined.len() as u64);
            Ok(combined)
        }
    }
}

/// Describes a set-operation body: column names/types come from the first leaf,
/// then each column's type is unified across every leaf (same count required).
/// On success `columns[..n]` carries the final unified OIDs/lengths. Shared by the
/// derived-table, subquery, and INSERT-source paths.
#[expect(
    clippy::too_many_arguments,
    reason = "set output uses the same outer scope as execution"
)]
pub(crate) fn describe_set_body<'a, 'o>(
    storage: &'a Storage,
    tree: &'a SetTree<'a>,
    txid: u32,
    columns: &mut [ColDesc<'a>],
    arena: &'a Arena,
    type_oids: Option<&mut [i32]>,
    description_target: crate::sql::exec::DescriptionTarget,
    outer: Option<&dyn ColumnLookup<'o>>,
) -> Result<usize, SqlError>
where
    'a: 'o,
{
    let mut leaves = ArenaList::new(arena);
    collect_set_leaves(tree, &mut leaves)?;
    let leaves = leaves.as_slice();
    let mut joins = ArenaList::new(arena);
    collect_set_joins(tree, None, &mut joins)?;
    let joins = joins.as_slice();
    let leaf0 = leaves.first().copied().expect(">=1 leaf");
    let mut leaf_types = [0; MAX_PROJ];
    let n_cols = describe_leaf(storage, leaf0, txid, columns, arena, &mut leaf_types, outer)?;
    register_first_leaf_record_shapes(storage, leaf0, txid, arena, columns, n_cols, outer)?;
    let leaf_collations = arena
        .alloc_slice_with(leaves.len() * n_cols, |_| SetColumnCollation::NONE)
        .map_err(|_| arena_full())?;
    // `None` = still undetermined (an untyped NULL / UNKNOWN column adopts the
    // type of the other branches, as PostgreSQL resolves an unknown literal).
    let mut target: [Option<ColType>; MAX_PROJ] = [None; MAX_PROJ];
    let mut identical_types: [Option<i32>; MAX_PROJ] = [None; MAX_PROJ];
    // PostgreSQL keeps a column's type modifier only when every input has
    // the same type and modifier (select_common_typmod).
    let mut identical_mods: [bool; MAX_PROJ] = [true; MAX_PROJ];
    for (c, col) in columns[..n_cols].iter().enumerate() {
        let unknown = leaf_col_unknown(storage, leaf0, c, txid, arena);
        identical_types[c] = Some(if unknown {
            crate::sql::types::oid::UNKNOWN
        } else {
            leaf_types[c]
        });
        if !unknown {
            leaf_collations[c] = SetColumnCollation {
                value: col.collation,
                derivation: col.collation_derivation,
            };
        }
        target[c] = if unknown {
            None
        } else {
            Some(
                exec::catalog_column_type(storage, txid, col.type_oid)
                    .map(|(ctype, _)| ctype)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "set-operation column {} type (oid {}) is not supported",
                            c + 1,
                            col.type_oid
                        )
                    })?,
            )
        };
    }
    // Each later branch sees the earlier ones as `*SELECT* n` (see
    // `visit_set_branches`).
    let branches = arena
        .alloc_slice_with(leaves.len(), |_| ("", &[] as &[&str]))
        .map_err(|_| arena_full())?;
    branches[0] = earlier_branch(1, &columns[..n_cols], arena)?;
    for (leaf_index, leaf) in leaves[1..].iter().enumerate() {
        let mut lc = [ColDesc::new("", 0, 0); MAX_PROJ];
        let join = joins[leaf_index + 1];
        let mut describe =
            || describe_leaf(storage, leaf, txid, &mut lc, arena, &mut leaf_types, outer);
        let ln = if matches!(join, Some(SetJoin::Values)) {
            describe()?
        } else {
            crate::sql::column_suggestion::with_set_branches(&branches[..leaf_index + 1], describe)?
        };
        branches[leaf_index + 1] = earlier_branch(leaf_index + 2, &lc[..ln], arena)?;
        if ln != n_cols {
            let error = match join {
                Some(SetJoin::Values) => sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "VALUES lists must all be the same length"
                ),
                join => sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "each {} query must have the same number of columns",
                    SetJoin::name(join)
                ),
            };
            return Err(at_leaf_column(error, leaf, 0));
        }
        let leaf_ref = *leaf;
        for c in 0..n_cols {
            let unknown = leaf_col_unknown(storage, leaf_ref, c, txid, arena);
            let input_oid = if unknown {
                crate::sql::types::oid::UNKNOWN
            } else {
                leaf_types[c]
            };
            if identical_types[c] != Some(input_oid) {
                identical_types[c] = None;
            }
            if lc[c].type_mod != columns[c].type_mod {
                identical_mods[c] = false;
            }
            if unknown {
                // An untyped column adopts the running type. A set operation
                // resolves each pair of inputs as it combines them, so two
                // untyped inputs become text before a later input is seen;
                // a VALUES list resolves all its rows at once.
                if target[c].is_none() && !matches!(join, Some(SetJoin::Values)) {
                    target[c] = Some(ColType::Text);
                }
                continue;
            }
            leaf_collations[(leaf_index + 1) * n_cols + c] = SetColumnCollation {
                value: lc[c].collation,
                derivation: lc[c].collation_derivation,
            };
            let lt = exec::catalog_column_type(storage, txid, lc[c].type_oid)
                .map(|(ctype, _)| ctype)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "set-operation column {} type (oid {}) is not supported",
                        c + 1,
                        lc[c].type_oid
                    )
                })?;
            match target[c] {
                None => target[c] = Some(lt),
                Some(existing) => match unify_set_type(existing, lt) {
                    Some(t) => target[c] = Some(t),
                    None => {
                        let error = sql_err!(
                            sqlstate::DATATYPE_MISMATCH,
                            "{} types {} and {} cannot be matched",
                            SetJoin::name(join),
                            existing.name(),
                            lt.name()
                        );
                        return Err(at_leaf_column(error, leaf, c));
                    }
                },
            }
        }
    }
    // A column that stayed unknown across every branch (all NULL) is text.
    let target: [ColType; MAX_PROJ] = core::array::from_fn(|c| target[c].unwrap_or(ColType::Text));
    // PostgreSQL coerces each branch's unknown literal to the column's type
    // while analysing the query, positioned at the literal.
    for leaf in leaves {
        if leaf.set_body.is_some()
            || leaf
                .items
                .iter()
                .any(|item| !matches!(item, SelectItem::Expr { .. }))
        {
            continue;
        }
        for (item, ctype) in leaf.items.iter().zip(&target[..n_cols]) {
            if let SelectItem::Expr {
                expression: Expr::Str(literal),
                ..
            } = item
            {
                super::convert_literal(literal, Some(*ctype), arena)?;
            }
        }
    }
    if set_tree_requires_equality(tree) {
        for (c, ctype) in target[..n_cols].iter().enumerate() {
            if missing_equality(*ctype) {
                let error = sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "could not identify an equality operator for type {}",
                    ctype.name()
                );
                // PostgreSQL reports it at the first input's column.
                return Err(match leaves.first() {
                    Some(leaf) => at_leaf_column(error, leaf, c),
                    None => error,
                });
            }
        }
    }
    for (c, col) in columns[..n_cols].iter_mut().enumerate() {
        col.type_oid = identical_types[c]
            .filter(|oid| *oid != crate::sql::types::oid::UNKNOWN)
            .unwrap_or_else(|| target[c].oid());
        col.typlen = target[c].typlen();
        // An anonymous record keeps the leftmost input's shape, which
        // PostgreSQL's field selection reads through a set operation.
        if (identical_types[c].is_none() || !identical_mods[c]) && target[c] != ColType::Record {
            col.type_mod = -1;
        }
    }
    // Set operations retain a domain only when every input has that declared type.
    if let Some(type_oids) = type_oids {
        if type_oids.len() < n_cols {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "set query type output is smaller than its column count"
            ));
        }
        for (index, type_oid) in type_oids[..n_cols].iter_mut().enumerate() {
            *type_oid = identical_types[index]
                .filter(|oid| *oid != crate::sql::types::oid::UNKNOWN)
                .unwrap_or_else(|| target[index].oid());
        }
    }
    let collation_workspace = arena
        .alloc_slice_with((2 * leaves.len() - 1) * n_cols, |_| {
            SetColumnCollation::NONE
        })
        .map_err(|_| arena_full())?;
    let mut next_collation_leaf = 0;
    let mut next_collation_node = 0;
    let collation_root = describe_set_collations(
        tree,
        n_cols,
        leaf_collations,
        &mut next_collation_leaf,
        collation_workspace,
        &mut next_collation_node,
    )?;
    for (index, (column, collation)) in columns[..n_cols]
        .iter_mut()
        .zip(&collation_workspace[collation_root * n_cols..(collation_root + 1) * n_cols])
        .enumerate()
    {
        if target[index].is_collatable() && collation.derivation == CollationDerivation::None {
            column.collation = Collation::Default;
            column.collation_derivation = CollationDerivation::Implicit;
        } else {
            column.collation = collation.value;
            column.collation_derivation = collation.derivation;
        }
    }
    description_target.finish(&mut columns[..n_cols], Some(storage), txid)?;
    Ok(n_cols)
}

/// The column types PostgreSQL's parser gives a set-operation tree
/// (`transformSetOperationTree`): each operation's result types, operation
/// by operation in pre-order, and each input's own output, input by input
/// left to right. A `VALUES` list is one input. An input's untyped literal
/// (`None`) is typed as its operation's column in the input itself.
pub(crate) struct SetTreeTypes<'a> {
    pub(crate) columns: usize,
    pub(crate) input_count: usize,
    operations: &'a [i32],
    inputs: &'a [Option<i32>],
    names: &'a [&'a str],
}

impl<'a> SetTreeTypes<'a> {
    /// The result types of the set operation numbered `index` in pre-order.
    pub(crate) fn operation(&self, index: usize) -> &'a [i32] {
        &self.operations[index * self.columns..(index + 1) * self.columns]
    }

    /// The output types of input `index`.
    pub(crate) fn input(&self, index: usize) -> &'a [Option<i32>] {
        &self.inputs[index * self.columns..(index + 1) * self.columns]
    }

    /// The output column names of input `index`.
    pub(crate) fn input_names(&self, index: usize) -> &'a [&'a str] {
        &self.names[index * self.columns..(index + 1) * self.columns]
    }
}

/// [`SetTreeTypes`] of `tree`.
pub(crate) fn set_tree_types<'a, 'o>(
    storage: &'a Storage,
    tree: &'a SetTree<'a>,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'o>>,
) -> Result<SetTreeTypes<'a>, SqlError>
where
    'a: 'o,
{
    fn counts(tree: &SetTree<'_>) -> (usize, usize) {
        match tree {
            SetTree::Select(_)
            | SetTree::Op {
                syntax: crate::sql::ast::SetOperationSyntax::Values,
                ..
            } => (1, 0),
            SetTree::Op { left, right, .. } => {
                let (left_inputs, left_operations) = counts(left);
                let (right_inputs, right_operations) = counts(right);
                (
                    left_inputs + right_inputs,
                    left_operations + right_operations + 1,
                )
            }
        }
    }
    let (input_count, operation_count) = counts(tree);
    let mut first = tree;
    while let SetTree::Op {
        syntax: crate::sql::ast::SetOperationSyntax::Explicit,
        left,
        ..
    } = first
    {
        first = left;
    }
    let columns = describe_set_input(storage, first, txid, arena, outer, None)?;
    let mut types = SetTreeTypes {
        columns,
        input_count,
        operations: &[],
        inputs: &[],
        names: &[],
    };
    let operations = arena
        .alloc_slice_with(operation_count * columns, |_| 0)
        .map_err(|_| arena_full())?;
    let inputs = arena
        .alloc_slice_with(input_count * columns, |_| None)
        .map_err(|_| arena_full())?;
    let names = arena
        .alloc_slice_with(input_count * columns, |_| "")
        .map_err(|_| arena_full())?;
    let mut numbers = (0, 0);
    let mut output = [None; MAX_PROJ];
    walk_set_types(
        storage,
        tree,
        txid,
        arena,
        outer,
        &mut SetTypeSlots {
            columns,
            operations,
            inputs,
            names,
        },
        &mut numbers,
        &mut output[..columns],
    )?;
    types.operations = operations;
    types.inputs = inputs;
    types.names = names;
    Ok(types)
}

struct SetTypeSlots<'s, 'a> {
    columns: usize,
    operations: &'s mut [i32],
    inputs: &'s mut [Option<i32>],
    names: &'s mut [&'a str],
}

/// Fills `slots` for `tree`, whose operations and inputs are numbered from
/// `numbers`, and its result types into `output`.
#[expect(clippy::too_many_arguments, reason = "the description context")]
fn walk_set_types<'a, 'o>(
    storage: &'a Storage,
    tree: &'a SetTree<'a>,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'o>>,
    slots: &mut SetTypeSlots<'_, 'a>,
    numbers: &mut (usize, usize),
    output: &mut [Option<i32>],
) -> Result<(), SqlError>
where
    'a: 'o,
{
    let columns = slots.columns;
    match tree {
        SetTree::Op {
            syntax: crate::sql::ast::SetOperationSyntax::Explicit,
            left,
            right,
            operator,
            ..
        } => {
            let index = numbers.0;
            numbers.0 += 1;
            walk_set_types(storage, left, txid, arena, outer, slots, numbers, output)?;
            // Held in the arena: a deep tree recurses once per operation.
            let right_types = arena
                .alloc_slice_with(columns, |_| None)
                .map_err(|_| arena_full())?;
            walk_set_types(
                storage,
                right,
                txid,
                arena,
                outer,
                slots,
                numbers,
                right_types,
            )?;
            for (column, (left_type, right_type)) in output.iter_mut().zip(right_types).enumerate()
            {
                let resolved = match (*left_type, *right_type) {
                    // Two untyped inputs resolve as text.
                    (None, None) => crate::sql::types::oid::TEXT,
                    (Some(known), None) | (None, Some(known)) => known,
                    (Some(left_oid), Some(right_oid)) if left_oid == right_oid => left_oid,
                    (Some(left_oid), Some(right_oid)) => {
                        let ctype = |oid| {
                            exec::catalog_column_type(storage, txid, oid).map(|(ctype, _)| ctype)
                        };
                        ctype(left_oid)
                            .zip(ctype(right_oid))
                            .and_then(|(left_ctype, right_ctype)| {
                                unify_set_type(left_ctype, right_ctype)
                            })
                            .map(ColType::oid)
                            .ok_or_else(|| {
                                sql_err!(
                                    sqlstate::DATATYPE_MISMATCH,
                                    "{} types cannot be matched in column {}",
                                    match operator {
                                        SetOp::Union => "UNION",
                                        SetOp::Intersect => "INTERSECT",
                                        SetOp::Except => "EXCEPT",
                                    },
                                    column + 1
                                )
                            })?
                    }
                };
                slots.operations[index * columns + column] = resolved;
                *left_type = Some(resolved);
            }
            Ok(())
        }
        input => {
            let index = numbers.1;
            numbers.1 += 1;
            let at = index * columns;
            let count = describe_set_input(
                storage,
                input,
                txid,
                arena,
                outer,
                Some((
                    &mut slots.inputs[at..at + columns],
                    &mut slots.names[at..at + columns],
                )),
            )?;
            if count != columns {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "each set operation query must have the same number of columns"
                ));
            }
            output.copy_from_slice(&slots.inputs[at..at + columns]);
            Ok(())
        }
    }
}

/// The output column count of one set-operation input, and into `into` its
/// types and names.
#[inline(never)]
fn describe_set_input<'a, 'o>(
    storage: &'a Storage,
    input: &'a SetTree<'a>,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'o>>,
    into: Option<(&mut [Option<i32>], &mut [&'a str])>,
) -> Result<usize, SqlError>
where
    'a: 'o,
{
    let mut described = [ColDesc::new("", 0, 0); MAX_PROJ];
    let mut leaf_types = [0; MAX_PROJ];
    let count = match input {
        SetTree::Select(leaf) => describe_leaf(
            storage,
            leaf,
            txid,
            &mut described,
            arena,
            &mut leaf_types,
            outer,
        )?,
        values => {
            let count = describe_set_body(
                storage,
                values,
                txid,
                &mut described,
                arena,
                None,
                exec::DescriptionTarget::Sql,
                outer,
            )?;
            for (slot, column) in leaf_types.iter_mut().zip(&described[..count]) {
                *slot = column.type_oid;
            }
            count
        }
    };
    if let Some((types, names)) = into
        && count == types.len()
    {
        for column in 0..count {
            let unknown = match input {
                SetTree::Select(leaf) => leaf_col_unknown(storage, leaf, column, txid, arena),
                _ => false,
            };
            types[column] = (!unknown).then_some(leaf_types[column]);
            names[column] = described[column].name;
        }
    }
    Ok(count)
}

/// The result of materializing a set-operation body: the combined encoded rows,
/// the unified per-column types, and the column count.
type MaterializedSet<'a> = (&'a [&'a [u8]], &'a [ColType], usize);

/// Materializes a set-operation body to combined encoded rows plus the unified
/// column types, ready to decode. Shared by subquery and INSERT-source paths.
pub(crate) fn materialize_set_body<'a>(
    storage: &Storage,
    txid: u32,
    tree: &'a SetTree<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn SequenceAccess>,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<MaterializedSet<'a>, SqlError> {
    let materialized =
        materialize_set_body_tied(storage, txid, tree, arena, params, sequences, outer)?;
    // `materialize_set_body_tied` ties all inputs to one lifetime because the
    // row executor may temporarily decode datums borrowed from storage. None
    // of those datums escape: every output row is projected-encoded into
    // `arena`, and the target type slice is allocated there too. Express that
    // provenance at this choke point so callers may release the catalog borrow
    // before mutating storage.
    Ok(unsafe { core::mem::transmute::<MaterializedSet<'_>, MaterializedSet<'a>>(materialized) })
}

pub(super) fn materialize_set_body_tied<'a>(
    storage: &Storage,
    txid: u32,
    tree: &'a SetTree<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn SequenceAccess>,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<MaterializedSet<'a>, SqlError> {
    let (target, collations) = set_body_columns(storage, txid, tree, arena, outer)?;
    let rows = eval_set_tree(
        tree,
        storage,
        txid,
        arena,
        params,
        sequences,
        target,
        collations,
        outer,
        &mut (0, 0),
    )?;
    Ok((rows, target, target.len()))
}

/// Runs a set-operation body as its reader pulls rows, as PostgreSQL's
/// executor does under a `CTE Scan` (see [`stream_set_tree`]). Each row is
/// encoded in the arena's persistent tail before `emit` sees it; an error
/// from `emit` stops the body.
#[expect(
    clippy::too_many_arguments,
    reason = "set body carries its execution scope"
)]
pub(super) fn stream_set_body<'a>(
    storage: &Storage,
    txid: u32,
    tree: &'a SetTree<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn SequenceAccess>,
    outer: Option<&dyn ColumnLookup<'a>>,
    emit: &mut dyn FnMut(&'a [u8]) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let (target, collations) = set_body_columns(storage, txid, tree, arena, outer)?;
    let scope = SetStream {
        storage,
        txid,
        arena,
        params,
        sequences,
        outer,
        target,
        collations,
        recycle: false,
    };
    stream_set_tree(tree, &scope, &mut (0, 0), &mut |values| {
        emit(exec::encode_projected_persistent_pub(values, arena)?)
    })
}

/// An unordered `VALUES` body, with its rows indexed in source order so a
/// reader can resume without evaluating any earlier row again.
#[derive(Clone, Copy)]
pub(super) struct ValuesRows<'a> {
    rows: &'a [&'a SetTree<'a>],
    target: &'a [ColType],
    limit: Option<&'a Expr<'a>>,
    offset: Option<&'a Expr<'a>>,
}

impl<'a> ValuesRows<'a> {
    pub(super) fn open(
        query: &'a SetTree<'a>,
        storage: &Storage,
        txid: u32,
        arena: &'a Arena,
        outer: Option<&dyn ColumnLookup<'a>>,
    ) -> Result<Option<Self>, SqlError> {
        let SetTree::Select(select) = query else {
            return Ok(None);
        };
        let Some(mut tree) = unordered_values_body(select) else {
            return Ok(None);
        };
        let mut left = tree;
        let mut count = 1;
        while let Some((previous, _)) = values_link(left) {
            count += 1;
            left = previous;
        }
        let mark = arena.mark();
        let target =
            set_body_columns(storage, txid, tree, arena, outer).and_then(|(columns, _)| {
                arena
                    .alloc_persistent_slice_with(columns.len(), |index| columns[index])
                    .map_err(|_| arena_full())
            });
        // SAFETY: the target types were copied into the persistent tail.
        unsafe { arena.rewind_to(mark) };
        let target = target?;
        // The parser adds each VALUES row to the right of the previous
        // rows. Follow the left spine, then put the rows in reading order.
        let rows = arena
            .alloc_persistent_slice_with(count, |_| {
                if let Some((left, right)) = values_link(tree) {
                    tree = left;
                    right
                } else {
                    tree
                }
            })
            .map_err(|_| arena_full())?;
        rows.reverse();
        Ok(Some(Self {
            rows,
            target,
            limit: select.limit,
            offset: select.offset,
        }))
    }

    pub(super) fn window(
        self,
        arena: &'a Arena,
        read: super::DeferredCteRead<'_, 'a>,
        outer: Option<&dyn ColumnLookup<'a>>,
    ) -> Result<(usize, usize), SqlError> {
        let (offset, limit) = set_query_bounds(
            read.storage,
            read.txid,
            (self.limit, self.offset),
            arena,
            read.params,
            read.sequences,
            outer,
        )?;
        if limit == 0 {
            return Ok((0, 0));
        }
        let len = self.rows.len() as u64;
        Ok((
            offset.min(len) as usize,
            offset.saturating_add(limit).min(len) as usize,
        ))
    }

    pub(super) fn row(
        self,
        index: usize,
        keep: bool,
        arena: &'a Arena,
        read: super::DeferredCteRead<'_, 'a>,
        outer: Option<&dyn ColumnLookup<'a>>,
    ) -> Result<Option<&'a [u8]>, SqlError> {
        let scope = SetStream {
            storage: read.storage,
            txid: read.txid,
            arena,
            params: read.params,
            sequences: read.sequences,
            outer,
            target: self.target,
            collations: &[],
            recycle: false,
        };
        let _values = instrument::enter(instrument::Segment::Branch(u16::MAX));
        let mut row = None;
        stream_set_tree(self.rows[index], &scope, &mut (0, 0), &mut |values| {
            if keep {
                row = Some(exec::encode_projected_persistent_pub(values, arena)?);
            }
            Ok(())
        })?;
        Ok(row)
    }
}

/// The multi-row VALUES body a WITH query can read without sorting.
pub(crate) fn unordered_values_body<'a>(select: &'a Select<'a>) -> Option<&'a SetTree<'a>> {
    let mut tree = select.set_body.filter(|_| {
        select.order_by.is_empty() && select.with.is_empty() && select.locking.is_empty()
    })?;
    while let SetTree::Select(select) = tree {
        tree = streamed_body(select)?;
    }
    values_link(tree).map(|_| tree)
}

fn values_link<'a>(tree: &'a SetTree<'a>) -> Option<(&'a SetTree<'a>, &'a SetTree<'a>)> {
    match tree {
        SetTree::Op {
            syntax: crate::sql::ast::SetOperationSyntax::Values,
            operator: SetOp::Union,
            all: true,
            left,
            right,
        } => Some((left, right)),
        _ => None,
    }
}

fn set_query_bounds<'a>(
    storage: &Storage,
    txid: u32,
    bounds: (Option<&'a Expr<'a>>, Option<&'a Expr<'a>>),
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn SequenceAccess>,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<(u64, u64), SqlError> {
    let bound_catalog = super::storage_catalog(storage, arena, txid);
    let bound_queries = super::ProceduralSubqueries { storage, txid };
    let bound_hooks = crate::sql::eval::EvalHooks {
        catalog: Some(&bound_catalog),
        subquery_executor: Some(&bound_queries),
        sequences,
        ..crate::sql::eval::NO_HOOKS
    };
    let (limit, offset) = bounds;
    Ok((
        exec::eval_offset_pub(offset, arena, params, &bound_hooks, outer)?,
        exec::eval_limit_pub(limit, arena, params, &bound_hooks, outer)?,
    ))
}

/// Runs a set-operation query without `ORDER BY` as PostgreSQL's `Append`
/// and `Limit` read it: branch after branch, skipping `OFFSET` rows and
/// stopping once `LIMIT` rows came out (`LIMIT 0` reads none), or when
/// `emit` returns `false`. Its bounds are evaluated before any branch runs.
/// `columns` are the body's unified types and collations
/// ([`set_body_columns`]). With `recycle`, a leaf's row frame is reused
/// once `emit` returns.
#[expect(
    clippy::too_many_arguments,
    reason = "set query carries its execution scope"
)]
pub(super) fn stream_set_query<'a>(
    storage: &Storage,
    txid: u32,
    tree: &'a SetTree<'a>,
    bounds: (Option<&'a Expr<'a>>, Option<&'a Expr<'a>>),
    columns: (&'a [ColType], &'a [Collation]),
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn SequenceAccess>,
    outer: Option<&dyn ColumnLookup<'a>>,
    recycle: bool,
    emit: &mut super::RowEmitter<'_>,
) -> Result<(), SqlError> {
    let (offset, limit) = set_query_bounds(storage, txid, bounds, arena, params, sequences, outer)?;
    let stages = instrument::Stages::current();
    let _stages = stages.start();
    let below_limit = stages.below_limit();
    if limit == 0 {
        return Ok(());
    }
    let window = offset.saturating_add(limit);
    let scope = SetStream {
        storage,
        txid,
        arena,
        params,
        sequences,
        outer,
        target: columns.0,
        collations: columns.1,
        recycle,
    };
    let mut read = 0u64;
    let mut stopped = false;
    let result = stream_set_tree(tree, &scope, &mut (0, 0), &mut |values| {
        below_limit.row();
        read += 1;
        if read > offset {
            stages.limit.row();
            if !emit(values)? {
                stopped = true;
            }
        }
        if read >= window {
            stopped = true;
        }
        if stopped {
            return Err(sql_err!(
                sqlstate::INTERNAL_QUERY_CONSUMER_COMPLETE,
                "set-operation reader completed"
            ));
        }
        Ok(())
    });
    match result {
        Err(error) if stopped && error.sqlstate == sqlstate::INTERNAL_QUERY_CONSUMER_COMPLETE => {
            Ok(())
        }
        result => result,
    }
}

/// The set operation a leaf `SELECT` only wraps, which streams as part of
/// the tree around it.
fn streamed_body<'a>(select: &Select<'a>) -> Option<&'a SetTree<'a>> {
    select.set_body.filter(|_| {
        select.order_by.is_empty()
            && select.limit.is_none()
            && select.offset.is_none()
            && select.with.is_empty()
            && select.locking.is_empty()
    })
}

/// The execution scope of a streamed set-operation body.
struct SetStream<'s, 'a> {
    storage: &'s Storage,
    txid: u32,
    arena: &'a Arena,
    params: &'s [Datum<'a>],
    sequences: Option<&'s dyn SequenceAccess>,
    outer: Option<&'s dyn ColumnLookup<'a>>,
    target: &'s [ColType],
    collations: &'s [Collation],
    recycle: bool,
}

/// Streams `tree`'s rows, coerced to the body's column types, to `emit`,
/// as PostgreSQL's executor pulls them: each leaf `SELECT` streams, and a
/// `UNION ALL` or `VALUES` list reads its right input only after its left
/// one ended. Other set operations read both inputs whole first, as their
/// PostgreSQL nodes do. An error from `emit` stops the body.
fn stream_set_tree<'a>(
    tree: &'a SetTree<'a>,
    scope: &SetStream<'_, 'a>,
    numbers: &mut (u16, u16),
    emit: &mut super::RowSink<'_>,
) -> Result<(), SqlError> {
    match tree {
        SetTree::Select(s) => {
            let _branch = instrument::enter(instrument::Segment::Branch(numbers.1));
            numbers.1 = numbers.1.saturating_add(1);
            if let Some(body) = streamed_body(s) {
                // A set operation the leaf only wraps streams too.
                let stages = instrument::Stages::current();
                let _stages = stages.start();
                return stream_set_tree(body, scope, &mut (0, 0), emit);
            }
            let n = scope.target.len();
            super::select_into_rows_mode(
                scope.storage,
                scope.txid,
                s,
                scope.arena,
                scope.params,
                scope.outer,
                scope.sequences,
                scope.recycle,
                &mut |vals| {
                    if vals.len() != n {
                        return Err(sql_err!(
                            sqlstate::SYNTAX_ERROR,
                            "each UNION query must have the same number of columns"
                        ));
                    }
                    let mut coerced = [Datum::Null; MAX_PROJ];
                    for c in 0..n {
                        coerced[c] = coerce_set_value(vals[c], scope.target[c], scope.arena)?;
                    }
                    emit(&coerced[..n])
                },
            )
        }
        SetTree::Op {
            syntax: crate::sql::ast::SetOperationSyntax::Values,
            operator: SetOp::Union,
            all: true,
            left,
            right,
        } => {
            // EXPLAIN shows a `VALUES` list as one scan; its rows are not
            // numbered branches.
            let _values = instrument::enter(instrument::Segment::Branch(u16::MAX));
            let mut unnumbered = (0, 0);
            stream_set_tree(left, scope, &mut unnumbered, emit)?;
            stream_set_tree(right, scope, &mut unnumbered, emit)
        }
        SetTree::Op {
            syntax: crate::sql::ast::SetOperationSyntax::Explicit,
            operator: SetOp::Union,
            all: true,
            left,
            right,
        } => {
            let node = instrument::node(instrument::Role::SetOperation(numbers.0));
            let input = instrument::node(instrument::Role::SetInput(numbers.0));
            numbers.0 = numbers.0.saturating_add(1);
            let _loop = node.start();
            let _input_loop = input.start();
            for side in [left, right] {
                stream_set_tree(side, scope, numbers, &mut |values| {
                    input.row();
                    node.row();
                    emit(values)
                })?;
            }
            Ok(())
        }
        // Spilled rows of an operation that holds them go to an external
        // run, read back as the reader asks.
        SetTree::Op { .. } if scope.storage.spill_attached() => {
            let storage = scope.storage;
            let Some(run) = external_set_tree(
                tree,
                ExternalSetContext {
                    storage,
                    txid: scope.txid,
                    arena: scope.arena,
                    params: scope.params,
                    sequences: scope.sequences,
                    outer: scope.outer,
                },
                scope.target,
                false,
                numbers,
            )?
            else {
                return Ok(());
            };
            let n = scope.target.len();
            let mut reader = storage.external_run_reader()?;
            storage
                .with_block_store(|blocks| reader.start(blocks, run))
                .expect("spill-attached block store")?;
            while let Some(context) = reader.context() {
                let mut values = [Datum::Null; MAX_PROJ];
                decode_set_row(context.row, n, scope.arena, &mut values)?;
                emit(&values[..n])?;
                storage
                    .with_block_store(|blocks| reader.advance(blocks))
                    .expect("spill-attached block store")?;
            }
            Ok(())
        }
        SetTree::Op { .. } => {
            let rows = eval_set_tree(
                tree,
                scope.storage,
                scope.txid,
                scope.arena,
                scope.params,
                scope.sequences,
                scope.target,
                scope.collations,
                scope.outer,
                numbers,
            )?;
            let n = scope.target.len();
            let mut values = [Datum::Null; MAX_PROJ];
            for row in rows.iter() {
                decode_set_row(row, n, scope.arena, &mut values)?;
                emit(&values[..n])?;
            }
            Ok(())
        }
    }
}

/// The unified column types and collations of a set-operation body.
pub(super) fn set_body_columns<'a>(
    storage: &Storage,
    txid: u32,
    tree: &'a SetTree<'a>,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<(&'a [ColType], &'a [Collation]), SqlError> {
    let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
    // The description reads only the enclosing row's types.
    let outer_types = outer.map(super::scope::OuterColumnTypes);
    let n = describe_set_body(
        storage,
        tree,
        txid,
        &mut columns,
        arena,
        None,
        crate::sql::exec::DescriptionTarget::Sql,
        outer_types
            .as_ref()
            .map(|types| types as &dyn ColumnLookup<'_>),
    )?;
    require_set_equality_execute(storage, txid, arena, tree, &columns[..n])?;
    let mut tgt = [ColType::Bool; MAX_PROJ];
    for c in 0..n {
        tgt[c] = exec::catalog_column_type(storage, txid, columns[c].type_oid)
            .map(|(ctype, _)| ctype)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-operation column {} type (oid {}) is not supported",
                    c + 1,
                    columns[c].type_oid
                )
            })?;
    }
    let target = arena
        .alloc_slice_copy(&tgt[..n])
        .map_err(|_| arena_full())?;
    let collations = arena
        .alloc_slice_with(n, |index| columns[index].collation)
        .map_err(|_| arena_full())?;
    Ok((target, collations))
}

#[expect(
    clippy::too_many_arguments,
    reason = "set leaf carries its execution scope"
)]
fn eval_set_leaf<'a>(
    s: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn SequenceAccess>,
    target: &[ColType],
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<&'a mut [&'a [u8]], SqlError> {
    let mut rows = ArenaList::new_persistent(arena);
    let n = target.len();
    select_into_rows_recycling(
        storage,
        txid,
        s,
        arena,
        params,
        outer,
        sequences,
        &mut |vals| {
            if vals.len() != n {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "each UNION query must have the same number of columns"
                ));
            }
            let mut coerced = [Datum::Null; MAX_PROJ];
            for c in 0..n {
                coerced[c] = coerce_set_value(vals[c], target[c], arena)?;
            }
            let encoded = exec::encode_projected_persistent_pub(&coerced[..n], arena)?;
            rows.push(encoded).map_err(|_| arena_full())?;
            Ok(())
        },
    )?;
    rows.into_mut_slice().map_err(|_| arena_full())
}

/// Combines two encoded-row multisets. Both inputs are sorted here (set ops are
/// unordered until the final ORDER BY), then merged by equal runs.
#[expect(
    clippy::too_many_arguments,
    reason = "set comparison receives its transaction, collations and row buffers explicitly"
)]
fn combine_sets<'a>(
    storage: &Storage,
    txid: u32,
    collations: &[Collation],
    operator: SetOp,
    all: bool,
    l: &'a mut [&'a [u8]],
    r: &'a mut [&'a [u8]],
    arena: &'a Arena,
) -> Result<&'a mut [&'a [u8]], SqlError> {
    // UNION ALL preserves order (left rows then right, as scanned); only the
    // distinct set operations sort to merge/dedup.
    if !(operator == SetOp::Union && all) {
        for rows in [&mut *l, &mut *r] {
            crate::mem::arena::try_stable_sort_via(
                arena,
                rows,
                |left, right| compare_set_rows(storage, txid, collations, left, right),
                |_| arena_full(),
            )?;
        }
    }
    let empty: &[u8] = &[];
    let out = arena
        .alloc_slice_with(l.len() + r.len(), |_| empty)
        .map_err(|_| arena_full())?;
    let mut n = 0usize;
    let mut push = |row: &'a [u8], times: usize| {
        for _ in 0..times {
            out[n] = row;
            n += 1;
        }
    };
    match operator {
        SetOp::Union if all => {
            for &row in l.iter().chain(r.iter()) {
                push(row, 1);
            }
        }
        SetOp::Union => {
            // Distinct merge of two sorted runs.
            let (mut i, mut j) = (0, 0);
            let mut last: Option<&[u8]> = None;
            while i < l.len() || j < r.len() {
                let take_l = j >= r.len()
                    || (i < l.len()
                        && compare_set_rows(storage, txid, collations, l[i], r[j])?.is_le());
                let row = if take_l {
                    i += 1;
                    l[i - 1]
                } else {
                    j += 1;
                    r[j - 1]
                };
                let distinct = match last {
                    Some(prior) => {
                        !compare_set_rows(storage, txid, collations, prior, row)?.is_eq()
                    }
                    None => true,
                };
                if distinct {
                    push(row, 1);
                    last = Some(row);
                }
            }
        }
        SetOp::Intersect | SetOp::Except => {
            let (mut i, mut j) = (0, 0);
            while i < l.len() {
                // One equal run in l.
                let row = l[i];
                let mut cl = 0;
                while i < l.len() && compare_set_rows(storage, txid, collations, l[i], row)?.is_eq()
                {
                    cl += 1;
                    i += 1;
                }
                // Advance r past smaller values, then count the matching run.
                while j < r.len() && compare_set_rows(storage, txid, collations, r[j], row)?.is_lt()
                {
                    j += 1;
                }
                let mut chained_row = 0;
                while j < r.len() && compare_set_rows(storage, txid, collations, r[j], row)?.is_eq()
                {
                    chained_row += 1;
                    j += 1;
                }
                let times = match (operator, all) {
                    (SetOp::Intersect, true) => cl.min(chained_row),
                    (SetOp::Intersect, false) => usize::from(chained_row > 0),
                    (SetOp::Except, true) => cl.saturating_sub(chained_row),
                    (SetOp::Except, false) => usize::from(chained_row == 0),
                    _ => unreachable!(),
                };
                push(row, times);
            }
        }
    }
    Ok(&mut out[..n])
}

fn compare_set_rows(
    storage: &Storage,
    txid: u32,
    collations: &[Collation],
    left: &[u8],
    right: &[u8],
) -> Result<core::cmp::Ordering, SqlError> {
    for (index, &collation) in collations.iter().enumerate() {
        let ordering = super::materialize::compare_materialized_key(
            storage,
            txid,
            collation,
            exec::ProjectedValue::column(left, index),
            exec::ProjectedValue::column(right, index),
        )?;
        if !ordering.is_eq() {
            return Ok(ordering);
        }
    }
    Ok(core::cmp::Ordering::Equal)
}

/// Whether two set-operation output rows tie on every ORDER BY column (the
/// `WITH TIES` peer test). The ORDER BY has already been validated by
/// [`sort_set_rows`], so an unresolvable key conservatively counts as no tie.
pub(crate) fn set_rows_tie(
    storage: &Storage,
    txid: u32,
    a: &[u8],
    b: &[u8],
    order_by: &[OrderBy],
    columns: &[ColDesc],
) -> Result<bool, SqlError> {
    for ob in order_by {
        let Some(index) = set_order_column(ob, columns) else {
            return Ok(false);
        };
        if !super::materialize::compare_materialized_key(
            storage,
            txid,
            columns[index].collation,
            exec::ProjectedValue::column(a, index),
            exec::ProjectedValue::column(b, index),
        )?
        .is_eq()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Sorts combined set-operation rows by the trailing ORDER BY, which may
/// reference an output column by 1-based position or by name (from the first
/// leaf); `branches` are the set operation's, for a rejected key's error.
#[expect(
    clippy::too_many_arguments,
    reason = "sort keys and their limit's bound"
)]
pub(crate) fn sort_set_rows<'a>(
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    rows: &mut [&'a [u8]],
    branches: SetOrderBranches<'_, '_>,
    order_by: &[OrderBy],
    columns: &[ColDesc],
    bound: Option<usize>,
    sort: instrument::Node,
) -> Result<(), SqlError> {
    if order_by.is_empty() {
        return Ok(());
    }
    // Resolve each key to an output column index.
    let mut keys: [(usize, bool, bool); MAX_PROJ] = [(0, false, false); MAX_PROJ];
    let nk = resolve_set_order(storage, txid, arena, branches, order_by, columns, &mut keys)?;
    let keys = &keys[..nk];
    // The sort holds every column of a row; past twice its limit's bound it
    // keeps only a heap of the rows the limit returns, as PostgreSQL's does.
    let tuples = instrument::SortTuples::new(None, 0, bound.is_some())?;
    let (_, space) = tuples.sort_rows(
        super::postgres_memory::SizeSource { storage, txid },
        arena,
        rows,
        bound,
        &mut |a, b| compare_set_order(storage, txid, columns, a, b, keys),
    )?;
    sort.sorted(space);
    Ok(())
}

/// The rows a limit over a set operation's sort reads, which bounds the
/// sort; none with `WITH TIES`, which reads past them, or without a limit.
pub(crate) fn set_sort_bound(
    query_limited: bool,
    with_ties: bool,
    limit: u64,
    offset: u64,
) -> Option<usize> {
    (query_limited && limit != u64::MAX && !with_ties)
        .then(|| offset.saturating_add(limit).min(usize::MAX as u64) as usize)
}
