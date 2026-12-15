//! Subqueries: evaluating a nested SELECT where a scalar, a row, or a set is
//! expected.
//!
//! SQL scans prepare uncorrelated results once and correlated results per
//! outer row. Procedural expressions execute only the subqueries they reach,
//! preserving CASE and boolean short-circuit behavior. Outer columns and
//! variables are chained onto the inner scope; returned bytes are detached
//! before a procedural command can change their storage.

use crate::mem::arena::{Arena, ArenaList};
use crate::sql::ast::{BinaryOp, Collation, Expr, Select, SelectItem, SetTree};
use crate::sql::eval::{
    ColumnLookup, EvalHooks, ScannedRows, SqlError, SubqueryList, SubqueryListProbe,
    SubqueryValues, eval_full, sqlstate,
};
use crate::sql::types::{ColType, Datum, RecordField};
use crate::sql_err;
use crate::stack_format;
use crate::storage::Storage;

use super::{
    AggState, CatalogScopeCols, Chained, QueryScope, SUBQUERY_DEPTH, ScopeCols, ScopeSchema,
    arena_full, cmp_key_rows, collect_aggs, collect_table_sample_expressions, fold_aggregates,
    fromless_aggregate_hooks, pax_column_demand, scan_source_with_pax_columns, select_into_rows,
    select_into_rows_recycling, where_passes,
};
use crate::sql::exec::MAX_PROJ;

pub(super) const fn empty_subquery_list<'a>() -> SubqueryList<'a> {
    SubqueryList {
        node: core::ptr::null(),
        values: &[],
        probe: None,
        saw_null: false,
        witness: Datum::Null,
        column_types: &[],
        collations: &[],
    }
}

#[derive(Clone, Copy)]
struct ExternalSubqueryList {
    access: crate::storage::ExternalRunAccess,
    run: crate::sql::external::ExternalRun,
}

impl SubqueryListProbe for ExternalSubqueryList {
    fn is_empty(&self) -> bool {
        self.run.rows() == 0
    }

    fn probe<'a>(
        &self,
        value: Datum<'a>,
        columns: crate::sql::eval::QuantifiedColumns<'_>,
        catalog: Option<&dyn crate::sql::eval::CatalogAccess>,
        arena: &'a Arena,
    ) -> Result<(bool, bool), SqlError> {
        let _rereads = self.access.rereads();
        let mut reader = self.access.reader()?;
        self.access
            .with_blocks(|blocks| reader.start(blocks, self.run))?;
        let mut saw_unknown = false;
        while let Some(row) = reader.row() {
            crate::sql::query::check_timeout()?;
            let mark = arena.mark();
            let member = crate::sql::exec::decode_projected_col_record(row, 0, arena)?;
            if member.is_null() {
                saw_unknown = true;
            } else {
                match crate::sql::eval::quantified_comparison(
                    BinaryOp::Eq,
                    value,
                    member,
                    columns.row_constructor,
                    columns.collations,
                    catalog,
                    arena,
                )? {
                    Datum::Bool(true) => {
                        // SAFETY: `member` is dead after this branch; `value`
                        // was allocated below the mark by the caller.
                        unsafe { arena.rewind_to(mark) };
                        return Ok((true, saw_unknown));
                    }
                    Datum::Bool(false) => {}
                    Datum::Null => saw_unknown = true,
                    _ => unreachable!("equality returns boolean or NULL"),
                }
            }
            // SAFETY: the decoded member is consumed by the comparison above.
            unsafe { arena.rewind_to(mark) };
            self.access.with_blocks(|blocks| reader.advance(blocks))?;
        }
        Ok((false, saw_unknown))
    }

    fn quantify<'a>(
        &self,
        value: Datum<'a>,
        operator: BinaryOp,
        all: bool,
        columns: crate::sql::eval::QuantifiedColumns<'_>,
        catalog: Option<&dyn crate::sql::eval::CatalogAccess>,
        arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        let _rereads = self.access.rereads();
        let mut reader = self.access.reader()?;
        self.access
            .with_blocks(|blocks| reader.start(blocks, self.run))?;
        let mut saw_unknown = false;
        while let Some(row) = reader.row() {
            crate::sql::query::check_timeout()?;
            let mark = arena.mark();
            let member = crate::sql::exec::decode_projected_col_record(row, 0, arena)?;
            let left = crate::sql::eval::coerce_unknown(value, &member)?;
            let right = crate::sql::eval::coerce_unknown(member, &left)?;
            let result = crate::sql::eval::quantified_comparison(
                operator,
                left,
                right,
                columns.row_constructor,
                columns.collations,
                catalog,
                arena,
            )?;
            match result {
                Datum::Bool(true) if !all => {
                    // SAFETY: decoded values are dead after the comparison.
                    unsafe { arena.rewind_to(mark) };
                    return Ok(Datum::Bool(true));
                }
                Datum::Bool(false) if all => {
                    // SAFETY: decoded values are dead after the comparison.
                    unsafe { arena.rewind_to(mark) };
                    return Ok(Datum::Bool(false));
                }
                Datum::Null => saw_unknown = true,
                Datum::Bool(_) => {}
                _ => unreachable!("comparison operators return boolean or NULL"),
            }
            // SAFETY: decoded values are dead after the comparison.
            unsafe { arena.rewind_to(mark) };
            self.access.with_blocks(|blocks| reader.advance(blocks))?;
        }
        Ok(if saw_unknown {
            Datum::Null
        } else {
            Datum::Bool(all)
        })
    }

    fn persist(
        &self,
        owner: &Arena,
    ) -> Result<core::ptr::NonNull<dyn SubqueryListProbe>, SqlError> {
        let kept = owner
            .alloc_persistent_slice_with(1, |_| *self)
            .map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "an uncorrelated subquery's value exceeds the statement's memory"
                )
            })?;
        let kept: &mut dyn SubqueryListProbe = &mut kept[0];
        Ok(core::ptr::NonNull::from(kept))
    }
}

/// The type witness for a spooled subquery run's single result column. A
/// wildcard select item carries no expression to infer from, so its single
/// expanded column resolves through the scope — mirroring `run_subquery`'s
/// wildcard expansion, and giving the IN-operand coercion the true column
/// type even over an empty set. A set-operation body has no projection
/// expression at all, so its first column's type is described from the set
/// tree. The witness is part of coercion semantics, so every accepted result
/// type must resolve through the catalog before execution begins.
fn spooled_column_witness<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    scope: Option<&QueryScope<'a>>,
    arena: &'a Arena,
    item: &'a Expr<'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<Datum<'a>, SqlError> {
    if let Some(tree) = select.set_body {
        let mut columns = [crate::sql::types::ColDesc::new("", 0, 0); MAX_PROJ];
        // The description reads only the enclosing row's types.
        let outer_types = outer.map(super::scope::OuterColumnTypes);
        super::setops::describe_set_body(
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
        if let Some((ColType::Composite(slot), _)) =
            crate::sql::exec::catalog_column_type(storage, txid, columns[0].type_oid)
        {
            return composite_slot_witness(
                storage,
                txid,
                crate::storage::TypeCreation::require(slot)?,
                arena,
            )
            .map(|(witness, _)| witness);
        }
        return catalog_type_witness(storage, txid, columns[0].type_oid);
    }
    match select.items.first() {
        Some(SelectItem::Wildcard(_)) => {
            let scope = scope.ok_or_else(|| {
                sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "SELECT * with no tables specified is not valid"
                )
            })?;
            if scope.star_columns() != 1 {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "subquery must return only one column"
                ));
            }
            type_witness(scope.output_type(scope.star_entry(0)))
        }
        Some(SelectItem::TableWildcard(qualifier)) => {
            let scope = scope.ok_or_else(|| {
                sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "SELECT * with no tables specified is not valid"
                )
            })?;
            if scope.qualified_star_columns(qualifier)? != 1 {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "subquery must return only one column"
                ));
            }
            type_witness(scope.output_type(scope.qualified_star_entry(qualifier, 0)?))
        }
        _ => {
            if let Some((witness, _)) = scope_record_witness(item, scope, storage, txid, arena)? {
                Ok(witness)
            } else {
                subquery_witness_with_outer(storage, txid, item, scope, outer, arena)
            }
        }
    }
}

fn composite_slot_witness<'a>(
    storage: &Storage,
    txid: u32,
    slot: crate::storage::TypeCreation,
    arena: &'a Arena,
) -> Result<(Datum<'a>, &'a [Collation]), SqlError> {
    let definition = storage.row_type_definition(slot, txid)?.ok_or_else(|| {
        sql_err!(
            sqlstate::UNDEFINED_OBJECT,
            "composite type no longer exists"
        )
    })?;
    let mut fields = [RecordField {
        name: "",
        type_oid: 0,
        type_mod: -1,
        value: Datum::Null,
    }; MAX_PROJ];
    let mut collations = [Collation::None; MAX_PROJ];
    let mut count = 0;
    for field in definition.active_fields() {
        fields[count] = RecordField {
            name: arena
                .alloc_str(field.name.as_str())
                .map_err(|_| arena_full())?,
            type_oid: storage
                .routine_type_oid(field.ctype, field.user_type, txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "composite field type is absent from the catalog"
                    )
                })?,
            type_mod: -1,
            value: type_witness(field.ctype)?,
        };
        collations[count] = if field.ctype.is_collatable() {
            Collation::Default
        } else {
            Collation::None
        };
        count += 1;
    }
    let fields = arena
        .alloc_slice_copy(&fields[..count])
        .map_err(|_| arena_full())?;
    let collations = arena
        .alloc_slice_copy(&collations[..count])
        .map_err(|_| arena_full())?;
    Ok((
        Datum::Composite {
            slot,
            fields: &*fields,
        },
        &*collations,
    ))
}

fn scope_record_witness<'a>(
    expression: &'a Expr<'a>,
    scope: Option<&QueryScope<'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<(Datum<'a>, &'a [Collation])>, SqlError> {
    if let Expr::Cast { type_name, .. } = expression
        && let Some(slot) = storage.resolve_composite_slot(type_name, txid)
    {
        return composite_slot_witness(
            storage,
            txid,
            storage.composite_for(slot, txid).creation(),
            arena,
        )
        .map(Some);
    }
    let Some(scope) = scope else {
        return Ok(None);
    };
    let table_name = match expression {
        Expr::WholeRow(name) => Some(*name),
        Expr::Column {
            qualifier: None,
            name,
        } if scope.source(name).is_ok() => Some(*name),
        _ => None,
    };
    if let Some(table_name) = table_name {
        if scope.func_scalar_column(table_name).is_some() {
            return Ok(None);
        }
        let source = scope.source(table_name)?;
        let columns = scope.source_columns(source);
        let mut fields = [RecordField {
            name: "",
            type_oid: 0,
            type_mod: -1,
            value: Datum::Null,
        }; MAX_PROJ];
        let mut collations = [Collation::None; MAX_PROJ];
        for (index, column) in columns.iter().enumerate() {
            fields[index] = RecordField {
                name: scope.defs.column_name(source.table, source.first + index),
                type_oid: storage
                    .routine_type_oid(column.ctype, column.user_type, txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "whole-row field type is absent from the catalog"
                        )
                    })?,
                type_mod: -1,
                value: type_witness(column.ctype)?,
            };
            collations[index] = column.collation;
        }
        let fields = arena
            .alloc_slice_copy(&fields[..columns.len()])
            .map_err(|_| arena_full())?;
        let collations = arena
            .alloc_slice_copy(&collations[..columns.len()])
            .map_err(|_| arena_full())?;
        return Ok(Some((Datum::Record(&*fields), &*collations)));
    }
    Ok(None)
}

/// Spools a quantified subquery result into the provider-neutral run stack.
/// Probes stream it with bounded reader scratch.
#[allow(clippy::too_many_arguments)]
fn external_list_subquery<'a>(
    node: &Expr<'a>,
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    depth: u32,
    row_arity: usize,
    row_witness: Option<Datum<'a>>,
    column_types: &'a [i32],
    collations: &'a [Collation],
    outer: Option<&dyn ColumnLookup<'a>>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<SubqueryList<'a>, SqlError> {
    let mut sorter = storage.external_sorter()?;
    sorter.reset();
    let mut compare = |_left: &[u8], _right: &[u8]| Ok(core::cmp::Ordering::Equal);
    let witness = list_subquery_rows(
        select,
        storage,
        txid,
        arena,
        params,
        depth,
        row_arity,
        row_witness,
        outer,
        sequences,
        &mut |value, _| {
            storage
                .with_block_store(|blocks| {
                    sorter.push_projected_by(storage, blocks, 1, |_| Ok(value), &mut compare)
                })
                .expect("external subquery run has a block store")?;
            Ok(true)
        },
    )?;
    let run = storage
        .with_block_store(|blocks| sorter.finish(blocks, &mut compare))
        .expect("external subquery run has a block store")?;
    drop(sorter);
    let probe = match run {
        Some(run) => {
            let probe: &mut dyn SubqueryListProbe = arena
                .alloc(ExternalSubqueryList {
                    access: storage.external_run_access()?,
                    run,
                })
                .map_err(|_| arena_full())?;
            Some(core::ptr::NonNull::from(probe))
        }
        None => None,
    };
    Ok(SubqueryList {
        node: (node as *const Expr).cast(),
        values: &[],
        probe,
        saw_null: false,
        witness,
        column_types,
        collations,
    })
}

/// Reads an `IN`, `ANY` or `ALL` subquery's rows, each as the value it
/// compares (a record of a row's fields when `row_arity` is above one),
/// handing it with the column's type witness to `each` until `each`
/// returns `false`. Returns the witness, which a correlated column that
/// cannot be typed before a row arrives takes from the first non-null
/// value.
#[allow(clippy::too_many_arguments)]
fn list_subquery_rows<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    depth: u32,
    row_arity: usize,
    row_witness: Option<Datum<'a>>,
    outer: Option<&dyn ColumnLookup<'a>>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    each: &mut dyn FnMut(Datum<'_>, Datum<'a>) -> Result<bool, SqlError>,
) -> Result<Datum<'a>, SqlError> {
    let select = super::pullup::pull_up_subqueries(select, storage, txid, arena, outer)?;
    if depth == 0 {
        return Err(sql_err!(
            sqlstate::STATEMENT_TOO_COMPLEX,
            "subqueries nested too deeply"
        ));
    }
    let item = match select.items.first() {
        Some(SelectItem::Expr { expression, .. }) => *expression,
        _ => &Expr::Null,
    };
    let own_scope = select
        .from
        .as_ref()
        .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, outer))
        .transpose()?;
    let mut witness = if let Some(witness) = row_witness {
        witness
    } else {
        match spooled_column_witness(
            select,
            storage,
            txid,
            own_scope.as_ref(),
            arena,
            item,
            outer,
        ) {
            Ok(witness) => witness,
            // An outer row can make an otherwise valid correlated projection
            // impossible to infer before that row is available. `Null` is a
            // deferred witness, never a replacement type: its eventual value
            // is compared without coercion and a non-correlated failure stays
            // an error.
            Err(_) if outer.is_some() => Datum::Null,
            Err(error) => return Err(error),
        }
    };
    let assemble_record = row_arity > 1;
    let row_witness_fields = match row_witness {
        Some(Datum::Record(fields)) => Some(fields),
        _ => None,
    };
    if let Some(fields) = row_witness_fields {
        if fields.len() < row_arity {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "subquery has too few columns"
            ));
        }
        if fields.len() > row_arity {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "subquery has too many columns"
            ));
        }
    }
    let projected_columns = if assemble_record { row_arity } else { 1 };
    let mut stopped = false;
    let read = select_into_rows_recycling(
        storage,
        txid,
        select,
        arena,
        params,
        outer,
        sequences,
        &mut |values| {
            if values.len() != projected_columns {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "subquery must return only one column"
                ));
            }
            let value = if !assemble_record {
                values[0]
            } else {
                let mut fields = [RecordField {
                    name: "",
                    type_oid: 0,
                    type_mod: -1,
                    value: Datum::Null,
                }; MAX_PROJ];
                for (column, field) in fields.iter_mut().enumerate().take(row_arity) {
                    *field = RecordField {
                        name: "",
                        type_oid: row_witness_fields
                            .and_then(|fields| fields.get(column))
                            .map_or_else(|| values[column].type_oid(), |field| field.type_oid),
                        type_mod: -1,
                        value: values[column],
                    };
                }
                let fields = arena
                    .alloc_slice_copy(&fields[..row_arity])
                    .map_err(|_| arena_full())?;
                Datum::Record(&*fields)
            };
            if row_arity == 1 && witness.is_null() && !value.is_null() {
                witness = catalog_type_witness(storage, txid, value.type_oid())?;
            }
            if each(value, witness)? {
                return Ok(());
            }
            stopped = true;
            Err(sql_err!(
                sqlstate::INTERNAL_QUERY_CONSUMER_COMPLETE,
                "list subquery reader completed"
            ))
        },
    );
    match read {
        Err(error) if stopped && error.sqlstate == sqlstate::INTERNAL_QUERY_CONSUMER_COMPLETE => {}
        read => read?,
    }
    Ok(witness)
}

/// The declared types of the columns an `IN` or quantified subquery compares
/// against, one per row field, independent of the rows it yields.
fn list_column_types<'a>(
    select: &'a Select<'a>,
    row_witness: Option<Datum<'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<&'a [i32], SqlError> {
    if let Some(row_witness) = row_witness {
        let Datum::Record(fields) = row_witness else {
            unreachable!("row subquery witness is a record")
        };
        let types = arena
            .alloc_slice_with(fields.len(), |index| fields[index].type_oid)
            .map_err(|_| arena_full())?;
        return Ok(&*types);
    }
    // Only the type survives; the inference's scratch allocations do not.
    let mark = arena.mark();
    let expression = Expr::Subquery(select);
    let type_oid = subquery_expression_type(
        &expression,
        storage,
        txid,
        arena,
        outer.unwrap_or(&crate::sql::eval::NoColumns),
    );
    // SAFETY: nothing allocated after `mark` is referenced past this point;
    // the inferred type is a plain OID.
    unsafe {
        arena.rewind_to(mark);
    }
    let type_oid = type_oid?.ok_or_else(|| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "subquery column has no declared type"
        )
    })?;
    Ok(&*arena
        .alloc_slice_copy(&[type_oid])
        .map_err(|_| arena_full())?)
}

/// Evaluates a scalar subquery through the row callback seam. Only the first
/// row is retained and it is detached immediately; a second row raises the
/// cardinality error without first materializing the entire result set.
#[allow(clippy::too_many_arguments)]
fn streaming_scalar_subquery<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    depth: u32,
    outer: Option<&dyn ColumnLookup<'a>>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    binding: Option<&SubqueryBinding<'a>>,
) -> Result<(Datum<'a>, Datum<'a>), SqlError> {
    let select = super::pullup::pull_up_subqueries(select, storage, txid, arena, outer)?;
    // A binding describes the query as written; one rewritten for this row
    // is analysed again.
    let binding = binding.filter(|binding| core::ptr::eq(binding.select, select));
    if depth == 0 {
        return Err(sql_err!(
            sqlstate::STATEMENT_TOO_COMPLEX,
            "subqueries nested too deeply"
        ));
    }
    let item = match select.items.first() {
        Some(SelectItem::Expr { expression, .. }) => *expression,
        _ => &Expr::Null,
    };
    let witness = bound_witness(binding, || {
        let own_scope = select
            .from
            .as_ref()
            .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, outer))
            .transpose()?;
        spooled_column_witness(
            select,
            storage,
            txid,
            own_scope.as_ref(),
            arena,
            item,
            outer,
        )
    })?;
    let mut sorter = storage.external_sorter()?;
    sorter.reset();
    let mut compare = |_left: &[u8], _right: &[u8]| Ok(core::cmp::Ordering::Equal);
    let mut count = 0usize;
    select_into_rows_recycling(
        storage,
        txid,
        select,
        arena,
        params,
        outer,
        sequences,
        &mut |values| {
            if values.len() != 1 {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "subquery must return only one column"
                ));
            }
            if count > 0 {
                return Err(second_scalar_row(select));
            }
            count += 1;
            // Scalar subqueries preserve the datum produced by their select.
            // Array constructors have a target element type and normalize each
            // member separately; applying that rule here can turn a runtime
            // aggregate result (for example numeric) into its static text
            // witness before an enclosing comparison sees it.
            let value = values[0];
            storage
                .with_block_store(|blocks| {
                    sorter.push_projected_by(storage, blocks, 1, |_| Ok(value), &mut compare)
                })
                .expect("external scalar-subquery run has a block store")
        },
    )?;
    // Cardinality is checked before each push, so the only retained row always
    // fits the startup-sized chunk and never needs a temporary object.
    let value = match sorter.in_memory_rows(&mut compare)? {
        Some(0) => Datum::Null,
        Some(1) => {
            let encoded = arena
                .alloc_slice_copy(sorter.in_memory_row(0))
                .map_err(|_| arena_full())?;
            crate::sql::exec::decode_projected_col_record(encoded, 0, arena)?
        }
        Some(_) => unreachable!("scalar subquery cardinality was checked while streaming"),
        None => unreachable!("one scalar-subquery row cannot spill its startup-sized chunk"),
    };
    Ok((value, witness))
}

/// Spools an `ARRAY(subquery)` result into a provider-neutral run, then builds
/// the array datum from the streamed values. The intermediate collection (per-
/// row Datums, ORDER BY keys, sort indices) never touches the statement arena;
/// only the final array blob does.
#[allow(clippy::too_many_arguments)]
fn streaming_array_subquery<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    depth: u32,
    outer: Option<&dyn ColumnLookup<'a>>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<(Datum<'a>, Datum<'a>), SqlError> {
    let select = super::pullup::pull_up_subqueries(select, storage, txid, arena, outer)?;
    if depth == 0 {
        return Err(sql_err!(
            sqlstate::STATEMENT_TOO_COMPLEX,
            "subqueries nested too deeply"
        ));
    }
    let plan = array_subquery_plan(select, storage, txid, arena, outer)?;
    let mut sorter = storage.external_sorter()?;
    sorter.reset();
    let mut compare = |_left: &[u8], _right: &[u8]| Ok(core::cmp::Ordering::Equal);
    let mut count = 0usize;
    select_into_rows_recycling(
        storage,
        txid,
        select,
        arena,
        params,
        outer,
        sequences,
        &mut |values| {
            if values.len() != 1 {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "subquery must return only one column"
                ));
            }
            count += 1;
            storage
                .with_block_store(|blocks| {
                    sorter.push_projected_by(storage, blocks, 1, |_| Ok(values[0]), &mut compare)
                })
                .expect("external array-subquery run has a block store")
        },
    )?;
    let run = storage
        .with_block_store(|blocks| sorter.finish(blocks, &mut compare))
        .expect("external array-subquery run has a block store")?;
    drop(sorter);
    let values: &'a [Datum<'a>] = match run {
        Some(run) => {
            let mut reader = storage.external_run_reader()?;
            storage
                .with_block_store(|blocks| reader.start(blocks, run))
                .expect("external array-subquery run has a block store")?;
            let buf = arena
                .alloc_slice_with(count, |_| Datum::Null)
                .map_err(|_| arena_full())?;
            for slot in buf.iter_mut() {
                let row = reader
                    .row()
                    .expect("external array-subquery row count is stable");
                let encoded = arena.alloc_slice_copy(row).map_err(|_| arena_full())?;
                *slot = crate::sql::exec::decode_projected_col_record(encoded, 0, arena)?;
                storage
                    .with_block_store(|blocks| reader.advance(blocks))
                    .expect("external array-subquery run has a block store")?;
            }
            buf
        }
        None => &[],
    };
    let v = build_array_scalar(values, plan, storage, txid, arena)?;
    Ok((v, v))
}

/// Walks an expression tree collecting subquery nodes, in discovery order and
/// deduplicated by node identity so each subquery keeps one stable position.
pub(super) fn collect_subqueries<'a>(
    expression: &'a Expr<'a>,
    out: &mut ArenaList<'a, &'a Expr<'a>>,
) -> Result<(), SqlError> {
    if matches!(
        expression,
        Expr::Subquery(_)
            | Expr::RowSubquery { .. }
            | Expr::InSubquery { .. }
            | Expr::QuantifiedSubquery { .. }
            | Expr::Exists(_)
            | Expr::ArraySubquery(_)
    ) {
        if out.as_slice().iter().any(|&e| core::ptr::eq(e, expression)) {
            return Ok(());
        }
        out.push(expression).map_err(|_| arena_full())?;
        // The operand of IN (SELECT ..) may itself contain subqueries.
        if let Expr::InSubquery { operand, .. } | Expr::QuantifiedSubquery { operand, .. } =
            expression
        {
            collect_subqueries(operand, out)?;
        }
        return Ok(());
    }
    walk_children(expression, &mut |child| collect_subqueries(child, out))
}

/// PostgreSQL analyses each subquery level against its own FROM schema, so a
/// constant compared with a subquery's column converts to the column's type
/// before any row is read (`SELECT (SELECT a FROM t WHERE a = 'q')` fails on
/// an empty `t`).
pub(super) fn check_subquery_literals<'a>(
    expression: &'a Expr<'a>,
    outer: Option<&QueryScope<'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let mut nodes = ArenaList::new(arena);
    collect_subqueries(expression, &mut nodes)?;
    for node in nodes.as_slice() {
        let select = match node {
            Expr::Subquery(select) | Expr::ArraySubquery(select) | Expr::Exists(select) => select,
            Expr::RowSubquery { select, .. }
            | Expr::InSubquery { select, .. }
            | Expr::QuantifiedSubquery { select, .. } => select,
            _ => continue,
        };
        check_select_literals(select, outer, storage, txid, arena)?;
    }
    check_compared_literals(expression, outer, storage, txid, arena)
}

/// A string constant compared with a subquery's column converts to that
/// column's type while PostgreSQL analyses the query, so `'zz' IN (SELECT
/// int_column ...)` and `'zz' = (SELECT int_column ...)` fail before the
/// subquery runs, even when no row reaches the comparison.
fn check_compared_literals<'a>(
    expression: &'a Expr<'a>,
    outer: Option<&QueryScope<'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let check = |operand: &'a Expr<'a>, select: &'a Select<'a>| -> Result<(), SqlError> {
        let literals: &[&Expr<'_>] = match operand {
            Expr::Str(_) => core::slice::from_ref(&operand),
            Expr::Call { args, .. } if operand.is_row_constructor() => args,
            _ => return Ok(()),
        };
        if !literals
            .iter()
            .any(|literal| matches!(literal, Expr::Str(_)))
        {
            return Ok(());
        }
        let outer_columns = outer.map(super::ScopeSchema);
        let mut column = 0usize;
        let mut failure = None;
        // A subquery whose output does not resolve reports that itself.
        let _ = crate::sql::error_position::preserving_pending(|| {
            super::visit_projection_types(
                select,
                storage,
                txid,
                arena,
                outer_columns
                    .as_ref()
                    .map(|columns| columns as &dyn ColumnLookup<'_>),
                &mut |type_oid, _| {
                    if failure.is_none()
                        && let Some(Expr::Str(literal)) = literals.get(column)
                        && let Some(ctype) = ColType::from_oid(type_oid)
                        && compared_literal_converts(ctype)
                        && let Err(error) =
                            crate::sql::eval::cast_to(Datum::Text(literal), ctype, arena)
                    {
                        failure = Some((error, *literal));
                    }
                    column += 1;
                    Ok(())
                },
            )
        });
        // The probe keeps no position of its own; the failure is reported
        // at its literal once the probe is over.
        failure.map_or(Ok(()), |(error, literal)| {
            Err(crate::sql::error_position::at_subject(error, literal))
        })
    };
    match expression {
        Expr::InSubquery {
            operand, select, ..
        }
        | Expr::QuantifiedSubquery {
            operand,
            select,
            operator:
                BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq,
            ..
        } => {
            check(operand, select)?;
            check_compared_literals(operand, outer, storage, txid, arena)
        }
        // A pattern operator takes no conversion of its literal operand.
        Expr::QuantifiedSubquery { operand, .. } => {
            check_compared_literals(operand, outer, storage, txid, arena)
        }
        Expr::Binary {
            operator:
                BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq,
            left,
            right,
            ..
        } => {
            match (left, right) {
                (Expr::Str(_), Expr::Subquery(select)) => check(left, select)?,
                (Expr::Subquery(select), Expr::Str(_)) => check(right, select)?,
                _ => {}
            }
            check_compared_literals(left, outer, storage, txid, arena)?;
            check_compared_literals(right, outer, storage, txid, arena)
        }
        // A subquery's own expressions are checked against its own scope.
        Expr::Subquery(_) | Expr::RowSubquery { .. } | Expr::Exists(_) | Expr::ArraySubquery(_) => {
            Ok(())
        }
        _ => walk_children(expression, &mut |child| {
            check_compared_literals(child, outer, storage, txid, arena)
        }),
    }
}

/// The column types whose input functions a compared string constant runs
/// through during analysis here; others keep their comparison-time checks.
fn compared_literal_converts(ctype: ColType) -> bool {
    matches!(
        ctype,
        ColType::Int2
            | ColType::Int4
            | ColType::Int8
            | ColType::Float4
            | ColType::Float8
            | ColType::Numeric
            | ColType::Bool
            | ColType::Date
            | ColType::Timestamp
            | ColType::Timestamptz
            | ColType::Uuid
    )
}

pub(super) fn check_select_literals<'a>(
    select: &'a Select<'a>,
    outer: Option<&QueryScope<'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    if let Some(tree) = select.set_body {
        fn leaves<'t>(
            tree: &'t SetTree<'t>,
            visit: &mut dyn FnMut(&'t Select<'t>) -> Result<(), SqlError>,
        ) -> Result<(), SqlError> {
            match tree {
                SetTree::Select(select) => visit(select),
                SetTree::Op { left, right, .. } => {
                    leaves(left, visit)?;
                    leaves(right, visit)
                }
            }
        }
        return leaves(tree, &mut |leaf| {
            check_select_literals(leaf, outer, storage, txid, arena)
        });
    }
    let Some(from) = select.from.as_ref() else {
        for expression in select
            .items
            .iter()
            .filter_map(|item| match item {
                SelectItem::Expr { expression, .. } => Some(*expression),
                _ => None,
            })
            .chain(select.where_clause)
        {
            check_subquery_literals(expression, outer, storage, txid, arena)?;
        }
        return Ok(());
    };
    // A FROM clause that does not resolve is reported by the query's own
    // analysis when it runs, in PostgreSQL's order.
    let outer_columns = outer.map(super::ScopeSchema);
    let Ok(scope) = crate::sql::error_position::preserving_pending(|| {
        QueryScope::resolve_schema(
            storage,
            from,
            txid,
            arena,
            outer_columns
                .as_ref()
                .map(|columns| columns as &dyn ColumnLookup<'_>),
        )
    }) else {
        return Ok(());
    };
    let expressions = select
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } => Some(*expression),
            _ => None,
        })
        .chain(select.where_clause)
        .chain(select.having)
        .chain(from.joins.iter().filter_map(|join| join.on));
    for expression in expressions {
        super::check_literal_operands(expression, &scope, storage, txid, arena)?;
        check_subquery_literals(expression, Some(&scope), storage, txid, arena)?;
    }
    Ok(())
}

/// Selects the already-classified correlated nodes that occur inside one
/// expression. Executors use this to evaluate WHERE's correlated subqueries
/// before the select-list ones, so rows rejected by ordinary join predicates
/// never materialize unused subquery results.
pub(super) fn correlated_in_expression<'a>(
    expression: Option<&'a Expr<'a>>,
    correlated: &[&'a Expr<'a>],
    arena: &'a Arena,
) -> Result<&'a [&'a Expr<'a>], SqlError> {
    let Some(expression) = expression else {
        return Ok(&[]);
    };
    let mut nodes = ArenaList::new(arena);
    collect_subqueries(expression, &mut nodes)?;
    let mut selected = ArenaList::new(arena);
    for &node in nodes.as_slice() {
        if correlated
            .iter()
            .any(|candidate| core::ptr::eq(*candidate, node))
        {
            selected.push(node).map_err(|_| arena_full())?;
        }
    }
    Ok(selected.as_slice())
}

/// The error-safe top-level WHERE conjuncts that do not depend on a correlated
/// subquery. They can run in the source scan; the caller still evaluates the
/// original predicate after it has supplied the correlated values.
pub(super) fn correlated_scan_conjuncts<'a>(
    predicate: Option<&'a Expr<'a>>,
    correlated: &[&'a Expr<'a>],
    arena: &'a Arena,
) -> Result<Option<&'a Expr<'a>>, SqlError> {
    let Some(predicate) = predicate else {
        return Ok(None);
    };
    if correlated.is_empty() {
        return Ok(Some(predicate));
    }
    fn contains(expression: &Expr, nodes: &[&Expr]) -> bool {
        if nodes.iter().any(|node| core::ptr::eq(*node, expression)) {
            return true;
        }
        let mut found = false;
        let _ = walk_children(expression, &mut |child| {
            if contains(child, nodes) {
                found = true;
            }
            Ok(())
        });
        found
    }

    let mut conjuncts = [predicate; super::plan::MAX_CONJUNCTS];
    let mut count = 0;
    if !super::plan::flatten_and(predicate, &mut conjuncts, &mut count) {
        return Ok(None);
    }
    let mut selected = None;
    for conjunct in &conjuncts[..count] {
        if contains(conjunct, correlated) || !super::plan::is_error_safe(conjunct) {
            continue;
        }
        selected = Some(match selected {
            None => *conjunct,
            Some(left) => arena
                .alloc(Expr::Binary {
                    source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                    operator: BinaryOp::And,
                    left,
                    right: conjunct,
                })
                .map_err(|_| arena_full())?,
        });
    }
    Ok(selected)
}

pub(crate) fn walk_children<'a>(
    expression: &Expr<'a>,
    f: &mut dyn FnMut(&'a Expr<'a>) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    match expression {
        Expr::Unary { operand, .. }
        | Expr::Cast { operand, .. }
        | Expr::BoundDefault {
            expression: operand,
            ..
        }
        | Expr::Collate { operand, .. }
        | Expr::IsNull { operand, .. } => f(operand),
        Expr::Binary { left, right, .. } => {
            f(left)?;
            f(right)
        }
        Expr::Call {
            args,
            order_by,
            over,
            filter,
            ..
        } => {
            for a in *args {
                f(a)?;
            }
            for order in *order_by {
                f(order.expression)?;
            }
            if let Some(filter) = filter {
                f(filter)?;
            }
            if let Some(window) = over {
                for expression in window.partition_by {
                    f(expression)?;
                }
                for order in window.order_by {
                    f(order.expression)?;
                }
                if let Some(frame) = window.frame {
                    for bound in [frame.start, frame.end] {
                        match bound {
                            crate::sql::ast::FrameBound::Preceding(expression)
                            | crate::sql::ast::FrameBound::Following(expression) => f(expression)?,
                            crate::sql::ast::FrameBound::UnboundedPreceding
                            | crate::sql::ast::FrameBound::CurrentRow
                            | crate::sql::ast::FrameBound::UnboundedFollowing => {}
                        }
                    }
                }
            }
            Ok(())
        }
        Expr::InList { operand, list, .. } => {
            f(operand)?;
            for e in *list {
                f(e)?;
            }
            Ok(())
        }
        Expr::Like {
            operand,
            pattern,
            escape,
            ..
        } => {
            f(operand)?;
            f(pattern)?;
            if let Some(escape) = escape {
                f(escape)?;
            }
            Ok(())
        }
        Expr::Match {
            operand, pattern, ..
        } => {
            f(operand)?;
            f(pattern)
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
            ..
        } => {
            if let Some(o) = operand {
                f(o)?;
            }
            for (c, r) in *whens {
                f(c)?;
                f(r)?;
            }
            if let Some(o) = otherwise {
                f(o)?;
            }
            Ok(())
        }
        Expr::InSubquery { operand, .. }
        | Expr::QuantifiedSubquery { operand, .. }
        | Expr::HashedExists { any: operand, .. } => f(operand),
        // A quantified comparison's array side may be a collected subquery.
        Expr::AnyAll { operand, array, .. } => {
            f(operand)?;
            f(array)
        }
        Expr::Array(elements) => {
            for element in *elements {
                f(element)?;
            }
            Ok(())
        }
        Expr::Subscript { base, index } => {
            f(base)?;
            f(index)
        }
        Expr::Slice { base, lower, upper } => {
            f(base)?;
            if let Some(lower) = lower {
                f(lower)?;
            }
            if let Some(upper) = upper {
                f(upper)?;
            }
            Ok(())
        }
        Expr::Field { base, .. } | Expr::RecordFieldIndex { base, .. } => f(base),
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::NumericLit(_)
        | Expr::Str(_)
        | Expr::BitLit(_)
        | Expr::Column { .. }
        | Expr::RoutineParam { .. }
        | Expr::Param(_)
        | Expr::OuterAggregate { .. }
        | Expr::BoundLiteral { .. }
        | Expr::DefaultMarker
        | Expr::Subquery(_)
        | Expr::RowSubquery { .. }
        | Expr::Exists(_)
        | Expr::ArraySubquery(_)
        | Expr::WholeRow(_)
        | Expr::SchemaColumn { .. }
        | Expr::RecursiveState { .. } => Ok(()),
    }
}

struct SubqueryCollationLookup<'scope, 'definition, 'outer, 'row> {
    scope: Option<&'scope QueryScope<'definition>>,
    outer: Option<&'outer dyn ColumnLookup<'row>>,
}

impl<'a> ColumnLookup<'a> for SubqueryCollationLookup<'_, 'a, '_, 'a> {
    fn whole_row_field_metadata(
        &self,
        table: &str,
        index: usize,
        catalog: Option<&dyn crate::sql::eval::CatalogAccess>,
    ) -> Option<(crate::util::StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        let schema = self.scope.map(ScopeSchema);
        let empty = crate::sql::eval::NoColumns;
        let inner: &dyn ColumnLookup<'_> = match &schema {
            Some(schema) => schema,
            None => &empty,
        };
        Chained {
            inner,
            outer: self.outer,
        }
        .whole_row_field_metadata(table, index, catalog)
    }

    fn column_type_oid(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        let schema = self.scope.map(ScopeSchema);
        let empty = crate::sql::eval::NoColumns;
        let inner: &dyn ColumnLookup<'_> = match &schema {
            Some(schema) => schema,
            None => &empty,
        };
        Chained {
            inner,
            outer: self.outer,
        }
        .column_type_oid(qualifier, name)
    }

    fn row_variable(&self, name: &str) -> Option<crate::sql::eval::RowVariable> {
        let schema = self.scope.map(ScopeSchema);
        let empty = crate::sql::eval::NoColumns;
        let inner: &dyn ColumnLookup<'_> = match &schema {
            Some(schema) => schema,
            None => &empty,
        };
        Chained {
            inner,
            outer: self.outer,
        }
        .row_variable(name)
    }

    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        let schema = self.scope.map(ScopeSchema);
        let empty = crate::sql::eval::NoColumns;
        let inner: &dyn ColumnLookup<'_> = match &schema {
            Some(schema) => schema,
            None => &empty,
        };
        Chained {
            inner,
            outer: self.outer,
        }
        .resolve_column_type(qualifier, name)
    }

    fn is_empty_scope(&self) -> bool {
        self.scope.is_none_or(|scope| scope.n == 0)
            && self.outer.is_none_or(|outer| outer.is_empty_scope())
    }

    fn whole_row_type(&self, table: &str) -> Option<ColType> {
        self.scope
            .and_then(|scope| scope.whole_row_type(table))
            .or_else(|| self.outer.and_then(|outer| outer.whole_row_type(table)))
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        if self
            .scope
            .is_some_and(|scope| scope.find_column(qualifier, name).is_ok())
        {
            return Ok(Datum::Null);
        }
        self.outer
            .ok_or_else(|| crate::sql::exec::could_not_identify(name))?
            .lookup(qualifier, name)
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        self.scope
            .and_then(|scope| {
                scope
                    .find_column(qualifier, name)
                    .ok()
                    .map(|c| scope.output_type(c))
            })
            .or_else(|| self.outer.and_then(|outer| outer.col_type(qualifier, name)))
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> Collation {
        self.scope
            .and_then(|scope| {
                scope
                    .find_column(qualifier, name)
                    .ok()
                    .map(|column| scope.output_collation(column))
            })
            .or_else(|| self.outer.map(|outer| outer.collation(qualifier, name)))
            .unwrap_or(Collation::None)
    }
}

fn subquery_collations<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<&'a [Collation], SqlError> {
    let mut output = [Collation::None; MAX_PROJ];
    if let Some(tree) = select.set_body {
        let mut columns = [crate::sql::types::ColDesc::new("", 0, 0); MAX_PROJ];
        // The description reads only the enclosing row's types.
        let outer_types = outer.map(super::scope::OuterColumnTypes);
        let count = super::setops::describe_set_body(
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
        if count == 1
            && let Some((ColType::Composite(slot), _)) =
                crate::sql::exec::catalog_column_type(storage, txid, columns[0].type_oid)
        {
            return composite_slot_witness(
                storage,
                txid,
                crate::storage::TypeCreation::require(slot)?,
                arena,
            )
            .map(|(_, collations)| collations);
        }
        for (slot, column) in output.iter_mut().zip(&columns[..count]) {
            *slot = column.collation;
        }
        return arena
            .alloc_slice_copy(&output[..count])
            .map(|slice| &*slice)
            .map_err(|_| arena_full());
    }
    if select
        .items
        .iter()
        .any(|item| !matches!(item, SelectItem::Expr { .. }))
    {
        let mut columns = [crate::sql::types::ColDesc::new("", 0, 0); MAX_PROJ];
        let count = super::describe_select(
            select,
            storage,
            txid,
            arena,
            &mut columns,
            crate::sql::exec::DescriptionTarget::Sql,
            None,
        )?;
        for (slot, column) in output.iter_mut().zip(&columns[..count]) {
            *slot = column.collation;
        }
        return arena
            .alloc_slice_copy(&output[..count])
            .map(|slice| &*slice)
            .map_err(|_| arena_full());
    }
    let scope = select
        .from
        .as_ref()
        .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, outer))
        .transpose()?;
    if let [SelectItem::Expr { expression, .. }] = select.items
        && let Some((_, collations)) =
            scope_record_witness(expression, scope.as_ref(), storage, txid, arena)?
    {
        return Ok(collations);
    }
    let lookup = SubqueryCollationLookup {
        scope: scope.as_ref(),
        outer,
    };
    let mut count = 0;
    for item in select.items {
        match item {
            SelectItem::Expr { expression, .. } => {
                let catalog = super::storage_catalog(storage, arena, txid);
                output[count] = crate::sql::eval::described_expression_collation(
                    expression,
                    &lookup,
                    Some(&catalog),
                )?
                .0;
                count += 1;
            }
            SelectItem::Wildcard(_) => {
                let scope = scope.as_ref().ok_or_else(|| {
                    sql_err!(
                        sqlstate::SYNTAX_ERROR,
                        "SELECT * with no tables specified is not valid"
                    )
                })?;
                for index in 0..scope.star_columns() {
                    output[count] = scope.output_collation(scope.star_entry(index));
                    count += 1;
                }
            }
            SelectItem::TableWildcard(qualifier) => {
                let scope = scope.as_ref().ok_or_else(|| {
                    sql_err!(
                        sqlstate::SYNTAX_ERROR,
                        "SELECT * with no tables specified is not valid"
                    )
                })?;
                for index in 0..scope.qualified_star_columns(qualifier)? {
                    output[count] =
                        scope.output_collation(scope.qualified_star_entry(qualifier, index)?);
                    count += 1;
                }
            }
            SelectItem::RecordStar(_) => unreachable!("expanded by catalog description above"),
        }
    }
    arena
        .alloc_slice_copy(&output[..count])
        .map(|slice| &*slice)
        .map_err(|_| arena_full())
}

fn row_subquery_witness<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<Datum<'a>, SqlError> {
    let mut fields = [RecordField {
        name: "",
        type_oid: 0,
        type_mod: -1,
        value: Datum::Null,
    }; MAX_PROJ];
    if let Some(tree) = select.set_body {
        let mut columns = [crate::sql::types::ColDesc::new("", 0, 0); MAX_PROJ];
        // Each branch may read the enclosing row, as a correlated subquery does.
        // The description reads only the enclosing row's types.
        let outer_types = outer.map(super::scope::OuterColumnTypes);
        let count = super::setops::describe_set_body(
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
        for (index, column) in columns[..count].iter().enumerate() {
            let value = catalog_type_witness(storage, txid, column.type_oid)?;
            fields[index] = RecordField {
                name: arena.alloc_str(column.name).map_err(|_| arena_full())?,
                type_oid: column.type_oid,
                type_mod: column.type_mod,
                value,
            };
        }
        let fields = arena
            .alloc_slice_copy(&fields[..count])
            .map_err(|_| arena_full())?;
        return Ok(Datum::Record(&*fields));
    }
    if select
        .items
        .iter()
        .any(|item| !matches!(item, SelectItem::Expr { .. }))
    {
        let mut columns = [crate::sql::types::ColDesc::new("", 0, 0); MAX_PROJ];
        let count = super::describe_select(
            select,
            storage,
            txid,
            arena,
            &mut columns,
            crate::sql::exec::DescriptionTarget::Sql,
            None,
        )?;
        for (index, column) in columns[..count].iter().enumerate() {
            fields[index] = RecordField {
                name: arena.alloc_str(column.name).map_err(|_| arena_full())?,
                type_oid: column.type_oid,
                type_mod: column.type_mod,
                value: catalog_type_witness(storage, txid, column.type_oid)?,
            };
        }
        let fields = arena
            .alloc_slice_copy(&fields[..count])
            .map_err(|_| arena_full())?;
        return Ok(Datum::Record(&*fields));
    }
    let scope = select
        .from
        .as_ref()
        .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, outer))
        .transpose()?;
    for (index, item) in select.items.iter().enumerate() {
        let SelectItem::Expr { expression, alias } = item else {
            unreachable!("non-expression projections were described above")
        };
        let (type_oid, value) =
            subquery_item_type(storage, txid, expression, scope.as_ref(), outer, arena)?;
        let generated = stack_format!(12, "f{}", index + 1);
        fields[index] = RecordField {
            name: match alias {
                Some(alias) => alias,
                None => arena
                    .alloc_str(generated.as_str())
                    .map_err(|_| arena_full())?,
            },
            type_oid,
            type_mod: -1,
            value,
        };
    }
    let fields = arena
        .alloc_slice_copy(&fields[..select.items.len()])
        .map_err(|_| arena_full())?;
    Ok(Datum::Record(&*fields))
}

/// Checks that an `IN`, `ANY` or `ALL` subquery returns as many columns as
/// its operand compares, as PostgreSQL does while analysing the sublink.
pub(crate) fn check_sublink_columns(
    node: &Expr<'_>,
    operand: &Expr<'_>,
    select: &Select<'_>,
) -> Result<(), SqlError> {
    sublink_arity(operand, select)
        .map(|_| ())
        .map_err(|error| subquery_shape_position(error, node))
}

/// Resolves a comparison subquery's row arity before execution.
fn row_projected<'a>(
    operand: &'a Expr<'a>,
    select: &'a Select<'a>,
    _arena: &'a Arena,
) -> Result<(&'a Select<'a>, usize), SqlError> {
    Ok((select, sublink_arity(operand, select)?))
}

/// The number of columns an `IN`, `ANY` or `ALL` subquery must return.
fn sublink_arity(operand: &Expr<'_>, select: &Select<'_>) -> Result<usize, SqlError> {
    fn arity(operand: &Expr) -> usize {
        match operand {
            Expr::Call {
                kind: crate::sql::ast::CallKind::SqlSyntax,
                name,
                args,
                ..
            } if name.eq_ignore_ascii_case("row") => args.len(),
            // PostgreSQL retains RowExpr arity through an explicit cast when
            // checking the sublink's projected column count. A scalar cast
            // from text to a composite remains one value.
            Expr::Cast { operand, .. }
            | Expr::BoundDefault {
                expression: operand,
                ..
            } => arity(operand),
            _ => 1,
        }
    }
    let arity = arity(operand);
    if arity > 1 {
        return Ok(arity);
    }
    // A set-operation body carries its columns in the leaves, all of equal
    // arity (checked where the branches are combined), so the first one speaks
    // for the whole tree.
    let columns = match select.set_body {
        Some(tree) => set_leaf(tree).items.len(),
        None => select.items.len(),
    };
    if columns < arity {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "subquery has too few columns"
        ));
    }
    if columns > arity {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "subquery has too many columns"
        ));
    }
    Ok(arity)
}

/// The leftmost leaf of a set tree, which fixes the arity of the whole tree.
fn set_leaf<'a>(tree: &'a SetTree<'a>) -> &'a Select<'a> {
    match tree {
        SetTree::Select(select) => select,
        SetTree::Op { left, .. } => set_leaf(left),
    }
}

/// Pre-evaluates every (uncorrelated) subquery in the statement and stores
/// the results in the arena for hook-based lookup during evaluation.
#[allow(clippy::too_many_arguments)]
pub fn prepare_subqueries<'h, 'a: 'h>(
    exprs: &[Option<&'a Expr<'a>>],
    storage: &'h Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    depth: u32,
    outer: Option<&'h dyn ColumnLookup<'a>>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<SubqueryValues<'h, 'a>, SqlError> {
    let mut nodes = ArenaList::new(arena);
    for expression in exprs.iter().flatten() {
        collect_subqueries(expression, &mut nodes)?;
    }
    eval_subquery_nodes(
        nodes.as_slice(),
        storage,
        txid,
        arena,
        params,
        depth,
        outer,
        outer
            .map(|outer| outer.statement_subqueries())
            .unwrap_or_default(),
        sequences,
        SubqueryTiming::FirstRead {
            uncorrelated: false,
            runs: DeferredRuns::Query(storage),
        },
        &[],
        None,
    )
}

/// Evaluates a set of already-collected subquery nodes (scalar, IN, or
/// EXISTS) into arena-backed [`SubqueryValues`] keyed by node identity.
/// EXISTS results are stored as boolean scalars.
#[allow(clippy::too_many_arguments)]
fn eval_subquery_nodes<'h, 'a: 'h>(
    nodes: &[&Expr<'a>],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    depth: u32,
    outer: Option<&dyn ColumnLookup<'a>>,
    // The statement scope `outer` carries.
    statement: super::super::eval::StatementScope<'h, 'a>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    timing: SubqueryTiming<'h>,
    // Correlated subqueries the statement bound once, for a run `Now`.
    bindings: &[SubqueryBinding<'a>],
    // Receives an `IN`, `ANY` or `ALL` subquery's rows one at a time, whose
    // list then has no members.
    mut list_rows: Option<&mut crate::sql::eval::ListVisitor<'_, 'a>>,
) -> Result<SubqueryValues<'h, 'a>, SqlError> {
    // A run for a row of a query the statement runs again for each row
    // finds its correlated subqueries' bindings in the statement's scope.
    let nested;
    let bindings = match outer.and_then(|outer| Some((outer, statement.bindings?))) {
        Some((outer, statement))
            if bindings.is_empty() && matches!(timing, SubqueryTiming::Now) =>
        {
            nested = statement.bind_registered(nodes, storage, txid, outer, arena)?;
            nested
        }
        _ => bindings,
    };
    let defers = |_: &Expr<'_>| matches!(timing, SubqueryTiming::FirstRead { .. });
    let n_list_nodes = nodes
        .iter()
        .filter(|node| {
            matches!(
                node,
                Expr::InSubquery { .. } | Expr::QuantifiedSubquery { .. }
            ) && !defers(node)
        })
        .count();
    let n_deferred = nodes.iter().filter(|node| defers(node)).count();
    let scalars: &mut [(*const Expr<'a>, Datum<'a>, Datum<'a>)] = arena
        .alloc_slice_with(nodes.len() - n_list_nodes - n_deferred, |_| {
            (core::ptr::null(), Datum::Null, Datum::Null)
        })
        .map_err(|_| arena_full())?;
    let lists: &mut [SubqueryList<'a>] = arena
        .alloc_slice_with(n_list_nodes, |_| empty_subquery_list())
        .map_err(|_| arena_full())?;
    let deferred = match timing {
        SubqueryTiming::FirstRead { runs, .. } if n_deferred > 0 => {
            // The executor may read through a storage borrow, so it lives no
            // longer than that borrow.
            let executors: &'h Arena = arena;
            let executor = match runs {
                DeferredRuns::DataChange { command } => {
                    super::super::eval::DeferredRunner::AsOf { txid, command }
                }
                DeferredRuns::Query(storage) => super::super::eval::DeferredRunner::Executor(
                    executors
                        .alloc(ProceduralSubqueries { storage, txid })
                        .map_err(|_| arena_full())?,
                ),
            };
            let mut entries = nodes.iter().filter(|node| defers(node));
            let mut failed = false;
            let deferred = executors
                .alloc_slice_with(n_deferred, |_| {
                    let node = entries.next().copied();
                    // An uncorrelated subquery runs once and keeps its result for
                    // the rest of these expressions' evaluations; one that reads
                    // a row runs each time it is reached. A correlation that
                    // cannot be read here counts as one.
                    let once = match timing {
                        SubqueryTiming::FirstRead {
                            uncorrelated: true, ..
                        } => true,
                        _ => node.is_some_and(|node| {
                            matches!(
                                subquery_node_correlated(node, storage, txid, arena),
                                Ok(false)
                            )
                        }),
                    };
                    // The statement keeps a slot for an uncorrelated subquery
                    // nested in a query it runs for each row.
                    if once
                        && let Some(node) = node
                        && let Some(slot) =
                            super::super::eval::DeferredSubquery::find(statement.slots, node)
                    {
                        return slot;
                    }
                    let cache = if !once {
                        None
                    } else {
                        match arena.alloc(super::super::eval::DeferredSubqueryCache::default()) {
                            Ok(cache) => {
                                let cache: &core::cell::Cell<_> = core::cell::Cell::from_mut(cache);
                                Some(cache)
                            }
                            Err(_) => {
                                failed = true;
                                None
                            }
                        }
                    };
                    let node = node.map_or(core::ptr::null(), |node| (node as *const Expr).cast());
                    super::super::eval::DeferredSubquery {
                        node,
                        origin: node,
                        executor,
                        owner: arena,
                        cache,
                    }
                })
                .map_err(|_| arena_full())?;
            if failed {
                return Err(arena_full());
            }
            deferred
        }
        _ => &mut [],
    };
    let (mut n_scalars, mut n_lists) = (0, 0);
    for node in nodes {
        if defers(node) {
            continue;
        }
        // Each subquery's operators count in its own block.
        let _sublink = sublink_select(node).map(|select| super::instrument::enter_sublink(select));
        let mut evaluate = || -> Result<(), SqlError> {
            match node {
                Expr::RowSubquery { select, arity } => {
                    let (values, _, witness) = run_row_subquery(
                        select,
                        storage,
                        txid,
                        arena,
                        params,
                        depth,
                        outer,
                        *arity as usize,
                        sequences,
                        SubqueryBinding::of(bindings, select),
                    )?;
                    if values.len() > 1 {
                        return Err(second_scalar_row(select));
                    }
                    scalars[n_scalars] = (
                        *node as *const _,
                        values.first().copied().unwrap_or(Datum::Null),
                        witness,
                    );
                    n_scalars += 1;
                }
                Expr::Subquery(select) => {
                    if storage.spill_attached() {
                        let (value, witness) = streaming_scalar_subquery(
                            select,
                            storage,
                            txid,
                            arena,
                            params,
                            depth,
                            outer,
                            sequences,
                            SubqueryBinding::of(bindings, select),
                        )?;
                        scalars[n_scalars] = (*node as *const _, value, witness);
                        n_scalars += 1;
                        return Ok(());
                    }
                    let (values, _, witness) = run_subquery(
                        select,
                        storage,
                        txid,
                        arena,
                        params,
                        depth,
                        outer,
                        1,
                        sequences,
                        SubqueryBinding::of(bindings, select),
                        Some(2),
                    )?;
                    if values.len() > 1 {
                        return Err(second_scalar_row(select));
                    }
                    let v = values.first().copied().unwrap_or(Datum::Null);
                    scalars[n_scalars] = (*node as *const _, v, witness);
                    n_scalars += 1;
                }
                Expr::Exists(select) => {
                    let found = subquery_exists(
                        select,
                        storage,
                        txid,
                        arena,
                        params,
                        depth,
                        outer,
                        sequences,
                        SubqueryBinding::of(bindings, select),
                    )?;
                    scalars[n_scalars] =
                        (*node as *const _, Datum::Bool(found), Datum::Bool(false));
                    n_scalars += 1;
                }
                Expr::ArraySubquery(select) => {
                    if storage.spill_attached() {
                        let (v, witness) = streaming_array_subquery(
                            select, storage, txid, arena, params, depth, outer, sequences,
                        )?;
                        scalars[n_scalars] = (*node as *const _, v, witness);
                        n_scalars += 1;
                        return Ok(());
                    }
                    let plan = array_subquery_plan(select, storage, txid, arena, outer)?;
                    let (values, _, _) = run_subquery(
                        select,
                        storage,
                        txid,
                        arena,
                        params,
                        depth,
                        outer,
                        1,
                        sequences,
                        SubqueryBinding::of(bindings, select),
                        None,
                    )?;
                    let v = build_array_scalar(values, plan, storage, txid, arena)?;
                    scalars[n_scalars] = (*node as *const _, v, v);
                    n_scalars += 1;
                }
                Expr::InSubquery {
                    operand, select, ..
                }
                | Expr::QuantifiedSubquery {
                    operand, select, ..
                } => {
                    let original_select = *select;
                    let (select, arity) = row_projected(operand, original_select, arena)?;
                    // A list the statement bound keeps its analysis.
                    let binding =
                        SubqueryBinding::of(bindings, original_select).filter(|binding| {
                            core::ptr::eq(
                                binding.select,
                                super::pullup::pull_up_subqueries(
                                    original_select,
                                    storage,
                                    txid,
                                    arena,
                                    outer,
                                )
                                .unwrap_or(original_select),
                            )
                        });
                    let (collations, row_witness, column_types) = match binding {
                        Some(binding) => (
                            binding.collations,
                            binding.row_witness,
                            binding.column_types,
                        ),
                        None => {
                            count_subquery_analysis();
                            let collations =
                                subquery_collations(original_select, storage, txid, arena, outer)?;
                            let row_witness = (arity > 1)
                                .then(|| {
                                    row_subquery_witness(
                                        original_select,
                                        storage,
                                        txid,
                                        arena,
                                        outer,
                                    )
                                })
                                .transpose()?;
                            let column_types = list_column_types(
                                original_select,
                                row_witness,
                                storage,
                                txid,
                                arena,
                                outer,
                            )?;
                            (collations, row_witness, column_types)
                        }
                    };
                    if let Some(visit) = list_rows.as_deref_mut() {
                        // Each row is compared before the next is read.
                        let node = (*node as *const Expr).cast();
                        let witness = super::group::with_unobserved_order(select, || {
                            list_subquery_rows(
                                select,
                                storage,
                                txid,
                                arena,
                                params,
                                depth,
                                arity,
                                row_witness,
                                outer,
                                sequences,
                                &mut |value, witness| {
                                    let encoded =
                                        crate::sql::exec::encode_projected_pub(&[value], arena)?;
                                    let value = crate::sql::exec::decode_projected_col_record(
                                        encoded, 0, arena,
                                    )?;
                                    let values = arena
                                        .alloc_slice_copy(&[value])
                                        .map_err(|_| arena_full())?;
                                    visit(SubqueryList {
                                        node,
                                        values,
                                        probe: None,
                                        saw_null: value.is_null(),
                                        witness,
                                        column_types,
                                        collations,
                                    })
                                },
                            )
                        })?;
                        lists[n_lists] = SubqueryList {
                            node,
                            values: &[],
                            probe: None,
                            saw_null: false,
                            witness,
                            column_types,
                            collations,
                        };
                        n_lists += 1;
                        return Ok(());
                    }
                    if storage.spill_attached() {
                        // `IN`, `ANY` and `ALL` read the rows as a set.
                        lists[n_lists] = super::group::with_unobserved_order(select, || {
                            external_list_subquery(
                                node,
                                select,
                                storage,
                                txid,
                                arena,
                                params,
                                depth,
                                arity,
                                row_witness,
                                column_types,
                                collations,
                                outer,
                                sequences,
                            )
                        })?;
                        n_lists += 1;
                        return Ok(());
                    }
                    // `IN`, `ANY` and `ALL` read the rows as a set.
                    let (values, saw_null, witness) =
                        super::group::with_unobserved_order(select, || {
                            run_subquery(
                                select,
                                storage,
                                txid,
                                arena,
                                params,
                                depth,
                                outer,
                                arity,
                                sequences,
                                binding.filter(|_| arity == 1),
                                None,
                            )
                        })?;
                    lists[n_lists] = SubqueryList {
                        node: (*node as *const Expr).cast(),
                        values,
                        probe: None,
                        saw_null,
                        witness: row_witness.unwrap_or(witness),
                        column_types,
                        collations,
                    };
                    n_lists += 1;
                }
                _ => unreachable!("collector only stores subquery nodes"),
            }
            Ok(())
        };
        evaluate().map_err(|error| subquery_shape_position(error, node))?;
    }
    debug_assert_eq!(n_scalars, scalars.len());
    debug_assert_eq!(n_lists, lists.len());
    Ok(SubqueryValues {
        scalars,
        lists,
        deferred,
        statement,
        bindings: &[],
        correlated: None,
    })
}

/// PostgreSQL reports a subquery's column count at the subquery.
pub(super) fn subquery_shape_position(error: SqlError, node: &Expr<'_>) -> SqlError {
    if matches!(
        error.message.as_str(),
        "subquery must return only one column"
            | "subquery has too many columns"
            | "subquery has too few columns"
    ) {
        crate::sql::error_position::at_node(error, node)
    } else {
        error
    }
}

/// When prepared subqueries run.
#[derive(Clone, Copy)]
enum SubqueryTiming<'h> {
    /// Before the expressions that contain them.
    Now,
    /// Each subquery runs where evaluation reaches it, as PostgreSQL's
    /// initPlans and subplans do: an expression no row reaches never runs its
    /// subquery. An uncorrelated one runs once and keeps its result;
    /// `uncorrelated` says every node is known to be one. `runs` runs them.
    FirstRead {
        uncorrelated: bool,
        runs: DeferredRuns<'h>,
    },
}

/// What runs the subqueries evaluation reaches after they are prepared.
#[derive(Clone, Copy)]
pub(crate) enum DeferredRuns<'h> {
    /// A query's, reading through its storage borrow.
    Query(&'h Storage),
    /// A data change's, reading as of its command, so a subquery first run
    /// after the statement wrote rows does not see them. The statement
    /// writes between evaluations, so each run reads through the storage
    /// of the catalog that evaluates it ([`DmlSubqueries`]).
    DataChange { command: u32 },
}

/// Runs a subquery only to determine whether it yields any row (EXISTS).
/// Stops at the first matching row. `outer` supplies correlated columns.
#[allow(clippy::too_many_arguments)]
fn subquery_exists<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    depth: u32,
    outer: Option<&dyn ColumnLookup<'a>>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    binding: Option<&SubqueryBinding<'a>>,
) -> Result<bool, SqlError> {
    let select = super::pullup::pull_up_subqueries(select, storage, txid, arena, outer)?;
    // `simplify_EXISTS_query`: grouping without aggregates, `DISTINCT`,
    // ordering and a positive constant `LIMIT` cannot change whether a row
    // comes back, so the plan drops them and stops at the first row.
    let select = if select.groups_rows()
        || select.distinct
        || !select.distinct_on.is_empty()
        || !select.order_by.is_empty()
        || select.limit.is_some()
    {
        super::simplified_exists(select, storage, txid, arena)?.unwrap_or(select)
    } else {
        select
    };
    // A binding describes the query as written; one rewritten for this row
    // is analysed again.
    let binding = binding.filter(|binding| core::ptr::eq(binding.select, select));
    if depth == 0 {
        return Err(sql_err!(
            sqlstate::STATEMENT_TOO_COMPLEX,
            "subqueries nested too deeply"
        ));
    }
    if select.set_body.is_some() {
        // The branches stream and stop at the first row, as PostgreSQL's
        // `Append` under the subplan does.
        let _sublink = super::instrument::enter_sublink(select);
        let mut found = false;
        super::consume_query_rows(
            core::num::NonZeroU64::MIN,
            |rows| select_into_rows(storage, txid, select, arena, params, outer, sequences, rows),
            &mut |_| {
                found = true;
                Ok(())
            },
        )?;
        return Ok(found);
    }
    let row_source = match binding {
        Some(binding) => binding.row_source,
        None => {
            count_subquery_analysis();
            needs_row_source(select, storage, txid, arena)?
        }
    };
    // Constant bounds are counted while scanning; other bounds run in the
    // general executor, as does an aggregate, which reads all its input
    // before its one row.
    let constant_bound = |bound: Option<&Expr<'_>>| match bound {
        None | Some(Expr::Null) => Some(None),
        Some(Expr::Int(count)) if *count >= 0 => Some(Some(*count)),
        Some(_) => None,
    };
    let bounds = constant_bound(select.limit).zip(constant_bound(select.offset));
    let row_source = row_source
        || bounds.is_none()
        || (select.from.is_none() && (select.limit.is_some() || select.offset.is_some()))
        || select_aggregates(select, storage, txid, arena);
    if row_source {
        // Grouped/DISTINCT EXISTS: the row-source executor already handles
        // grouping, HAVING, and DISTINCT — existence is whether it emits. It
        // also evaluates a nested subquery that reads this query's rows once
        // per row.
        let mut found = false;
        select_into_rows(
            storage,
            txid,
            select,
            arena,
            params,
            outer,
            sequences,
            &mut |_| {
                found = true;
                Ok(())
            },
        )?;
        return Ok(found);
    }
    // EXISTS consumes row presence. Preparing its discarded projection would
    // issue effects from scalar subqueries whose values are never requested.
    let sample_capacity = select
        .from
        .as_ref()
        .map_or(0, |from| 2 * (from.joins.len() + 1));
    let item_exprs = arena
        .alloc_slice_with(1 + sample_capacity, |_| Option::<&'a Expr<'a>>::None)
        .map_err(|_| arena_full())?;
    item_exprs[0] = select.where_clause;
    if let Some(from) = &select.from {
        collect_table_sample_expressions(from, &mut item_exprs[1..]);
    }
    let inner_subs = prepare_subqueries(
        item_exprs,
        storage,
        txid,
        arena,
        params,
        depth - 1,
        outer,
        sequences,
    )?;
    let catalog = super::storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        group: None,
        aggs: None,
        subs: Some(&inner_subs),
        subquery_executor: None,
        windows: None,
        catalog: Some(&catalog),
        srf_index: None,
        project_sets: None,
        sequences,
        merge_action: None,
    };

    let Some(from) = &select.from else {
        // FROM-less: an aggregate query yields its one output row even over
        // zero input rows (WHERE false), so EXISTS is true unless HAVING
        // filters it. A plain query yields one row when WHERE holds.
        let aggregate_columns = SubqueryColumns {
            scope: None,
            outer,
            catalog: crate::sql::exec::CatalogCols {
                remote_ctid: false,
                definition: None,
                alias: None,
                output_aliases: &[],
                storage,
                txid,
                arena,
            },
        };
        let mut agg_nodes = ArenaList::new(arena);
        for item in select.items {
            if let SelectItem::Expr { expression, .. } = item {
                collect_aggs(
                    expression,
                    &mut agg_nodes,
                    storage,
                    txid,
                    &aggregate_columns,
                )?;
            }
        }
        if let Some(h) = select.having {
            collect_aggs(h, &mut agg_nodes, storage, txid, &aggregate_columns)?;
        }
        if !agg_nodes.is_empty() || select.having.is_some() {
            let base = Chained {
                inner: &crate::sql::eval::NoColumns,
                outer,
            };
            let hook_data = fromless_aggregate_hooks(
                select,
                agg_nodes.as_slice(),
                storage,
                txid,
                arena,
                params,
                &base,
                &hooks,
            )?;
            return Ok(hook_data.is_some());
        }
        if let Some(w) = select.where_clause {
            let base = Chained {
                inner: &crate::sql::eval::NoColumns,
                outer,
            };
            return Ok(matches!(
                eval_full(w, arena, params, &base, &hooks)?,
                Datum::Bool(true)
            ));
        }
        return Ok(true);
    };
    let (limit, offset) = bounds.expect("other bounds run in the general executor");
    if limit == Some(0) {
        return Ok(false);
    }
    let scope = QueryScope::resolve_exec_level(
        storage,
        from,
        select.where_clause,
        txid,
        arena,
        params,
        hooks.sequences,
        outer,
        Some(select),
    )?;
    let mut found = false;
    let mut skipped = offset.unwrap_or(0);
    let predicate = scope.scan_predicate(select.where_clause);
    let pax_columns = match predicate {
        Some(predicate) => pax_column_demand(&scope, from, &[predicate]),
        None => pax_column_demand(&scope, from, &[]),
    };
    scan_source_with_pax_columns(
        storage,
        &scope,
        from,
        txid,
        predicate,
        arena,
        params,
        &hooks,
        outer,
        pax_columns,
        &mut |_| {
            // `OFFSET` rows are read and passed over.
            if skipped > 0 {
                skipped -= 1;
                return Ok(true);
            }
            found = true;
            Ok(false) // stop at the first row
        },
    )?;
    Ok(found)
}

/// Whether a subquery needs the general row-source executor rather than the
/// single-scan paths here: grouping, `DISTINCT`, an ordered `LIMIT` (which
/// stops an index scan returning rows in its order at the limit, where the
/// single-scan paths read and sort every row), or a nested subquery that
/// must run per row or per group of this one (the single-scan paths run
/// nested subqueries once, against the enclosing row only).
fn needs_row_source<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<bool, SqlError> {
    if select.groups_rows()
        || select.distinct
        || (!select.order_by.is_empty() && select.limit.is_some())
        || super::aggregate_levels::select_owns_nested_aggregates(select)
    {
        return Ok(true);
    }
    let items = select.items.iter().filter_map(|item| match item {
        SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
            Some(*expression)
        }
        _ => None,
    });
    for expression in items
        .chain(select.where_clause)
        .chain(select.order_by.iter().map(|order| order.expression))
        .chain(select.limit)
        .chain(select.offset)
    {
        if expression_has_correlated_subquery(expression, storage, txid, arena)? {
            return Ok(true);
        }
    }
    // `min` and `max` the planner reads from index scans' InitPlans run as
    // that rewritten query.
    Ok(!select_correlated(select, storage, txid, arena)?
        && super::local_minmax_subquery(storage, txid, select, arena)?.is_some())
}

/// Whether the select list or ordering of `select` calls an aggregate of
/// its own level; one whose calls do not resolve counts.
pub(super) fn select_aggregates(
    select: &Select<'_>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> bool {
    let columns = crate::sql::exec::CatalogCols {
        remote_ctid: false,
        definition: None,
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    select
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                Some(*expression)
            }
            _ => None,
        })
        .chain(select.order_by.iter().map(|order| order.expression))
        .any(|expression| {
            super::expr_has_aggregate(expression, storage, txid, &columns).unwrap_or(true)
        })
}

/// A chain of query scopes from innermost outward, used to decide whether a
/// subquery references a column belonging to an enclosing query.
struct ScopeChain<'s, 'd> {
    scope: Option<&'s QueryScope<'d>>,
    parent: Option<&'s ScopeChain<'s, 'd>>,
    /// For a correlated `WITH` query's scope, the names its reader resolves
    /// past enclosing scopes that answer them too.
    shadowed: &'d [crate::sql::ast::ShadowedReference<'d>],
}

impl ScopeChain<'_, '_> {
    /// True if the name resolves at this scope or any enclosing scope.
    fn resolves(&self, qualifier: Option<&str>, name: &str) -> bool {
        if self.answers(qualifier, name) {
            return true;
        }
        let Some(parent) = self.parent else {
            return false;
        };
        match self
            .shadowed
            .iter()
            .find(|reference| reference.qualifier == qualifier && reference.name == name)
        {
            Some(reference) => parent.resolves_past(qualifier, name, reference.levels),
            None => parent.resolves(qualifier, name),
        }
    }

    fn answers(&self, qualifier: Option<&str>, name: &str) -> bool {
        self.scope
            .is_some_and(|scope| scope.find_column(qualifier, name).is_ok())
    }

    /// [`Self::resolves`] past the `levels` innermost scopes answering the
    /// name.
    fn resolves_past(&self, qualifier: Option<&str>, name: &str, levels: u32) -> bool {
        let levels = levels - u32::from(self.answers(qualifier, name));
        self.parent.is_some_and(|parent| {
            if levels == 0 {
                parent.resolves(qualifier, name)
            } else {
                parent.resolves_past(qualifier, name, levels)
            }
        })
    }
}

/// Whether a top-level subquery node references any column from the enclosing
/// query — i.e. is correlated and must be re-evaluated per outer row.
pub(crate) fn subquery_node_correlated<'a>(
    node: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<bool, SqlError> {
    let select = match node {
        Expr::Subquery(s)
        | Expr::RowSubquery { select: s, .. }
        | Expr::InSubquery { select: s, .. }
        | Expr::QuantifiedSubquery { select: s, .. }
        | Expr::Exists(s)
        | Expr::ArraySubquery(s) => s,
        _ => return Ok(false),
    };
    select_correlated(select, storage, txid, arena)
}

/// Whether `select` references a column of a query level around it.
pub(crate) fn select_correlated<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<bool, SqlError> {
    nested_select_has_outer_ref(select, None, &[], storage, txid, arena, &mut |_| true)
}

/// Whether `select`, a query inside the levels `parent` holds, reads a name
/// none of them answers.
///
/// Its own `WITH` queries are FROM items of the query: read through their
/// queries, which may name the levels around it themselves. Each is analysed
/// before the query's FROM items, so a name its query reads around it is an
/// outer reference even where a reader's level has a column of that name.
fn nested_select_has_outer_ref<'a>(
    select: &'a Select<'a>,
    parent: Option<&ScopeChain<'_, 'a>>,
    shadowed: &'a [crate::sql::ast::ShadowedReference<'a>],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &mut dyn FnMut(&'a Expr<'a>) -> bool,
) -> Result<bool, SqlError> {
    if select.with.is_empty() {
        return scoped_select_has_outer_ref(select, parent, shadowed, storage, txid, arena, outer);
    }
    for cte in select.with {
        if cte.dml.is_some() {
            continue;
        }
        let body = arena
            .alloc(SetTree::Select(cte.query))
            .map_err(|_| arena_full())?;
        let alone = super::wrap_set_tree_with(select.with, body, arena)?;
        let found = match expand_ctes_around(alone, parent, storage, txid, arena)? {
            Some(alone) => {
                scoped_select_has_outer_ref(alone, parent, &[], storage, txid, arena, outer)?
            }
            // Its query reads a name the levels do not answer by type: the
            // names it reads are found as written.
            None => {
                nested_select_has_outer_ref(cte.query, parent, &[], storage, txid, arena, outer)?
            }
        };
        if found {
            return Ok(true);
        }
    }
    let select = expand_ctes_around(select, parent, storage, txid, arena)?.unwrap_or(select);
    scoped_select_has_outer_ref(select, parent, shadowed, storage, txid, arena, outer)
}

/// [`select_has_outer_ref`] for `select` read as its own query level inside
/// `parent`; its `WITH` queries, if any, are analysed apart.
fn scoped_select_has_outer_ref<'a>(
    select: &'a Select<'a>,
    parent: Option<&ScopeChain<'_, 'a>>,
    shadowed: &'a [crate::sql::ast::ShadowedReference<'a>],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &mut dyn FnMut(&'a Expr<'a>) -> bool,
) -> Result<bool, SqlError> {
    let scope = select
        .from
        .as_ref()
        .map(|from| correlation_schema(storage, txid, from, parent, arena))
        .transpose()?
        .flatten();
    let chain = ScopeChain {
        scope: scope.as_ref(),
        parent,
        shadowed,
    };
    select_has_outer_ref(select, &chain, storage, txid, arena, outer)
}

/// `select` with its `WITH` queries expanded inside the levels `parent`
/// holds, which a recursive query, or one with a column list, is described
/// with. `None` when one of them reads a name those levels do not answer by
/// type: one around them, or one nothing answers, which the query's own
/// analysis reports.
fn expand_ctes_around<'a>(
    select: &'a Select<'a>,
    parent: Option<&ScopeChain<'_, 'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<&'a Select<'a>>, SqlError> {
    let expanded = with_chain_lookup(parent, &mut |lookup| {
        crate::sql::error_position::preserving_pending(|| {
            super::cte::expand_ctes_in(select, storage, txid, lookup, arena)
        })
    });
    match expanded {
        Ok(select) => Ok(Some(select)),
        Err(error)
            if matches!(
                error.sqlstate.as_str(),
                sqlstate::UNDEFINED_COLUMN | sqlstate::UNDEFINED_TABLE
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// A reader of the lookup [`with_chain_lookup`] builds.
type ChainRun<'r, 'a, R> = dyn FnMut(Option<&dyn ColumnLookup<'a>>) -> Result<R, SqlError> + 'r;

/// Runs `run` with the columns of `chain`'s levels, innermost first, by
/// type. A level whose FROM items do not resolve on their own answers none.
fn with_chain_lookup<'a, R>(
    chain: Option<&ScopeChain<'_, 'a>>,
    run: &mut ChainRun<'_, 'a, R>,
) -> Result<R, SqlError> {
    let Some(level) = chain else {
        return run(None);
    };
    with_chain_lookup(level.parent, &mut |outer| match level.scope {
        Some(scope) => {
            let schema = super::materialize::ScopeSchema(scope);
            run(Some(&super::scan::Chained {
                inner: &schema,
                outer,
            }))
        }
        None => run(outer),
    })
}

/// Visits each column `select` reads from the query levels around it, as
/// its qualifier and name: what PostgreSQL's analysis binds beyond the
/// query's own FROM items.
pub(crate) fn select_outer_columns<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    visit: &mut dyn FnMut(Option<&'a str>, &'a str),
) -> Result<(), SqlError> {
    nested_select_has_outer_ref(select, None, &[], storage, txid, arena, &mut |reference| {
        if let Expr::Column { qualifier, name } = *reference {
            visit(qualifier, name);
        }
        false
    })?;
    Ok(())
}

/// Visits each reference of subquery `node` to a column of the query level
/// around it, its operand's included: a column, a schema-qualified column or
/// an enclosing query's aggregate. `None` for a node that is not a subquery.
pub(crate) fn subquery_outer_references<'a>(
    node: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    visit: &mut dyn FnMut(&'a Expr<'a>),
) -> Result<Option<()>, SqlError> {
    let mut outer = |reference: &'a Expr<'a>| {
        visit(reference);
        false
    };
    let chain = ScopeChain {
        scope: None,
        parent: None,
        shadowed: &[],
    };
    match node {
        Expr::Subquery(_)
        | Expr::RowSubquery { .. }
        | Expr::Exists(_)
        | Expr::ArraySubquery(_)
        | Expr::InSubquery { .. }
        | Expr::QuantifiedSubquery { .. } => {
            expr_has_outer_ref(node, &chain, storage, txid, arena, &mut outer)?;
            Ok(Some(()))
        }
        _ => Ok(None),
    }
}

/// Whether `select`'s FROM items resolve on their own as written: a view,
/// which the general executor expands as it runs the query, does not.
pub(crate) fn select_from_resolves<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<bool, SqlError> {
    match select.from.as_ref() {
        Some(from) => Ok(correlation_schema(storage, txid, from, None, arena)?.is_some()),
        None => Ok(true),
    }
}

pub(crate) fn expression_has_correlated_subquery<'a>(
    expression: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<bool, SqlError> {
    let mut nodes = ArenaList::new(arena);
    collect_subqueries(expression, &mut nodes)?;
    for &node in nodes.as_slice() {
        if subquery_node_correlated(node, storage, txid, arena)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A scope that needs an enclosing row cannot be described as a stand-alone
/// schema. Preserve that state explicitly so correlation analysis can inspect
/// its outer references in the statement's catalog snapshot. `parent` holds
/// the query levels around `from`'s query.
fn correlation_schema<'a>(
    storage: &Storage,
    txid: u32,
    from: &'a crate::sql::ast::FromClause<'a>,
    parent: Option<&ScopeChain<'_, 'a>>,
    arena: &'a Arena,
) -> Result<Option<QueryScope<'a>>, SqlError> {
    // A function source can name an outer column only through its
    // arguments; one whose arguments read no column resolves on its own.
    fn reads_columns(expression: &Expr<'_>) -> bool {
        if matches!(
            expression,
            Expr::Column { .. }
                | Expr::WholeRow(_)
                | Expr::SchemaColumn { .. }
                | Expr::Subquery(_)
                | Expr::RowSubquery { .. }
                | Expr::InSubquery { .. }
                | Expr::QuantifiedSubquery { .. }
                | Expr::Exists(_)
                | Expr::ArraySubquery(_)
        ) {
            return true;
        }
        let mut found = false;
        let _ = walk_children(expression, &mut |child| {
            found |= reads_columns(child);
            Ok(())
        });
        found
    }
    let function_reads_columns = |table: &crate::sql::ast::TableRef<'_>| {
        table
            .func_args
            .is_some_and(|arguments| arguments.iter().any(|argument| reads_columns(argument)))
            || table.rows_from.is_some_and(|functions| {
                functions.iter().any(|function| {
                    function.func_args.is_some_and(|arguments| {
                        arguments.iter().any(|argument| reads_columns(argument))
                    })
                })
            })
    };
    // A derived table may read the levels around its query, though not the
    // tables beside it; its columns then exist only per outer row.
    let references_outer = |table: &'a crate::sql::ast::TableRef<'a>| {
        if table.lateral || (table.is_function_source() && function_reads_columns(table)) {
            return Ok(true);
        }
        match table.subquery {
            Some(select) => select_correlated(select, storage, txid, arena),
            None => Ok(false),
        }
    };
    // Inside query levels whose FROM items resolve, it is described with
    // their columns by type.
    if parent.is_none() && references_outer(&from.base)? {
        return Ok(None);
    }
    // A derived table that reads an enclosing query does not resolve on its
    // own either; the query's own analysis reports a name nothing answers.
    match crate::sql::error_position::preserving_pending(|| {
        with_chain_lookup(parent, &mut |lookup| {
            QueryScope::resolve_schema(storage, from, txid, arena, lookup)
        })
    }) {
        Ok(scope) => Ok(Some(scope)),
        Err(error)
            if matches!(
                error.sqlstate.as_str(),
                sqlstate::UNDEFINED_COLUMN | sqlstate::UNDEFINED_TABLE
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Whether any column this query reads fails to resolve within `chain`,
/// which already includes this query's own scope.
fn select_has_outer_ref<'a>(
    select: &'a Select<'a>,
    chain: &ScopeChain<'_, 'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &mut dyn FnMut(&'a Expr<'a>) -> bool,
) -> Result<bool, SqlError> {
    if let Some(tree) = select.set_body {
        // Each branch of a set operation has its own FROM scope.
        let mut leaves = ArenaList::new(arena);
        super::setops::collect_set_leaves(tree, &mut leaves)?;
        for leaf in leaves.as_slice() {
            if nested_select_has_outer_ref(leaf, Some(chain), &[], storage, txid, arena, outer)? {
                return Ok(true);
            }
        }
    }
    if let Some(from) = select.from.as_ref() {
        if table_ref_has_outer_ref(&from.base, chain, storage, txid, arena, outer)? {
            return Ok(true);
        }
        for join in from.joins {
            if table_ref_has_outer_ref(&join.table, chain, storage, txid, arena, outer)?
                || join
                    .on
                    .map(|on| expr_has_outer_ref(on, chain, storage, txid, arena, outer))
                    .transpose()?
                    .unwrap_or(false)
            {
                return Ok(true);
            }
        }
    }
    if let Some(predicate) = select.where_clause
        && expr_has_outer_ref(predicate, chain, storage, txid, arena, outer)?
    {
        return Ok(true);
    }
    if let Some(predicate) = select.having
        && expr_has_outer_ref(predicate, chain, storage, txid, arena, outer)?
    {
        return Ok(true);
    }
    for expression in select.group_by {
        if expr_has_outer_ref(expression, chain, storage, txid, arena, outer)? {
            return Ok(true);
        }
    }
    // Ordering and DISTINCT ON resolve bare output names before input
    // columns. An ordering on a set operation refers only to its output.
    if select.set_body.is_none() {
        for (expression, clause) in select
            .order_by
            .iter()
            .map(|order| (order.expression, "ORDER BY"))
            .chain(
                select
                    .distinct_on
                    .iter()
                    .map(|&expression| (expression, "DISTINCT ON")),
            )
        {
            let expression =
                crate::sql::exec::resolve_output_name(expression, select.items, clause)?;
            if expr_has_outer_ref(expression, chain, storage, txid, arena, outer)? {
                return Ok(true);
            }
        }
    }
    for bound in select.limit.into_iter().chain(select.offset) {
        if expr_has_outer_ref(bound, chain, storage, txid, arena, outer)? {
            return Ok(true);
        }
    }
    for item in select.items {
        if match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                expr_has_outer_ref(expression, chain, storage, txid, arena, outer)?
            }
            _ => false,
        } {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a FROM item depends on a column beyond the select's own scope.
/// Function arguments participate because table functions are implicitly
/// lateral; a derived subquery pushes its own scope just like an expression
/// subquery does.
fn table_ref_has_outer_ref<'a>(
    table: &'a crate::sql::ast::TableRef<'a>,
    chain: &ScopeChain<'_, 'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &mut dyn FnMut(&'a Expr<'a>) -> bool,
) -> Result<bool, SqlError> {
    if let Some(sample) = table.sample {
        if expr_has_outer_ref(sample.percentage, chain, storage, txid, arena, outer)? {
            return Ok(true);
        }
        if let Some(repeatable) = sample.repeatable
            && expr_has_outer_ref(repeatable, chain, storage, txid, arena, outer)?
        {
            return Ok(true);
        }
    }
    if let Some(arguments) = table.func_args {
        for argument in arguments {
            if expr_has_outer_ref(argument, chain, storage, txid, arena, outer)? {
                return Ok(true);
            }
        }
    }
    if let Some(functions) = table.rows_from {
        for function in functions {
            if table_ref_has_outer_ref(function, chain, storage, txid, arena, outer)? {
                return Ok(true);
            }
        }
    }
    // A correlated `WITH` query reads the levels around its reader.
    let select = match (
        table.subquery,
        table.cte.and_then(|cte| cte.correlated_query()),
    ) {
        (Some(select), _) => select,
        (None, Some(SetTree::Select(select))) => *select,
        (None, Some(tree)) => super::wrap_set_tree_with(&[], tree, arena)?,
        (None, None) => return Ok(false),
    };
    // Only a `LATERAL` item reads the FROM items beside it; any other reads
    // the levels around its query.
    let around = ScopeChain {
        scope: None,
        parent: chain.parent,
        shadowed: chain.shadowed,
    };
    nested_select_has_outer_ref(
        select,
        Some(if table.lateral { chain } else { &around }),
        table.cte.map_or(&[], |cte| cte.shadowed()),
        storage,
        txid,
        arena,
        outer,
    )
}

/// Whether any column reference in `expression` resolves only in an enclosing scope
/// beyond `chain` and `outer` stops the search at it. Nested subqueries push their own scope onto the chain, so a
/// column they provide themselves does not count as an outer reference.
fn expr_has_outer_ref<'a>(
    expression: &'a Expr<'a>,
    chain: &ScopeChain<'_, 'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &mut dyn FnMut(&'a Expr<'a>) -> bool,
) -> Result<bool, SqlError> {
    match expression {
        Expr::Column { qualifier, name } => {
            Ok(!chain.resolves(*qualifier, name) && outer(expression))
        }
        // Reads the enclosing query's current group.
        Expr::OuterAggregate { .. } => Ok(outer(expression)),
        Expr::SchemaColumn {
            schema,
            table,
            name,
        } => {
            let qualifier = crate::stack_format!(130, "{}.{}", schema, table);
            Ok(!chain.resolves(Some(qualifier.as_str()), name) && outer(expression))
        }
        Expr::Subquery(s)
        | Expr::RowSubquery { select: s, .. }
        | Expr::Exists(s)
        | Expr::ArraySubquery(s) => {
            nested_select_has_outer_ref(s, Some(chain), &[], storage, txid, arena, outer)
        }
        Expr::InSubquery {
            operand, select, ..
        }
        | Expr::QuantifiedSubquery {
            operand, select, ..
        } => {
            Ok(
                nested_select_has_outer_ref(select, Some(chain), &[], storage, txid, arena, outer)?
                    || expr_has_outer_ref(operand, chain, storage, txid, arena, outer)?,
            )
        }
        _ => {
            let mut found = false;
            walk_children(expression, &mut |child| {
                if expr_has_outer_ref(child, chain, storage, txid, arena, outer)? {
                    found = true;
                }
                Ok(())
            })?;
            Ok(found)
        }
    }
}

/// Pre-evaluated uncorrelated subqueries plus the list of correlated subquery
/// nodes that must be re-evaluated per outer row.
pub(super) struct OuterSubs<'h, 'a> {
    pub(super) base: SubqueryValues<'h, 'a>,
    pub(super) correlated: &'a [&'a Expr<'a>],
}

/// Splits a query's subqueries into uncorrelated (evaluated once here) and
/// correlated (deferred to per-row evaluation during the scan).
#[expect(
    clippy::too_many_arguments,
    reason = "a query's subqueries are prepared against its FROM items and enclosing row"
)]
pub(super) fn prepare_outer_subqueries<'h, 'a: 'h>(
    exprs: &[Option<&'a Expr<'a>>],
    from: Option<&'a crate::sql::ast::FromClause<'a>>,
    storage: &'h Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    // The enclosing row of a query run for one; it carries the statement's
    // slots for the uncorrelated subqueries nested in such a query.
    outer: Option<&'h dyn ColumnLookup<'a>>,
    // The declared types of the rows correlated subqueries read.
    row_types: &dyn ColumnLookup<'a>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<OuterSubs<'h, 'a>, SqlError> {
    let mut nodes = ArenaList::new(arena);
    for expression in exprs.iter().flatten() {
        collect_subqueries(expression, &mut nodes)?;
    }
    let output_nodes = nodes.len();
    for on in from
        .into_iter()
        .flat_map(|from| from.joins.iter().filter_map(|join| join.on))
    {
        collect_subqueries(on, &mut nodes)?;
    }
    let mut uncorr = ArenaList::new(arena);
    let mut corr = ArenaList::new(arena);
    // A join condition's correlated subquery runs for each pair of rows it
    // compares, through the query's subquery executor; the others run once
    // for each row the query produces.
    let mut per_row = ArenaList::new(arena);
    // A query run again for each row of an enclosing one inherits the
    // statement's scope: its nested uncorrelated subqueries keep their
    // slots and its correlated ones their bindings, and the scope already
    // tells which of the two each of them is.
    let inherited = outer
        .map(|outer| outer.statement_subqueries())
        .unwrap_or_default();
    for (index, &node) in nodes.as_slice().iter().enumerate() {
        let correlated = if inherited
            .bindings
            .is_some_and(|bindings| bindings.entry(node).is_some())
        {
            true
        } else if super::super::eval::DeferredSubquery::find(inherited.slots, node).is_some() {
            false
        } else {
            subquery_node_correlated(node, storage, txid, arena)?
        };
        if correlated {
            if index < output_nodes {
                corr.push(node).map_err(|_| arena_full())?;
            }
            per_row.push(node).map_err(|_| arena_full())?;
        } else {
            uncorr.push(node).map_err(|_| arena_full())?;
        }
    }
    let statement = if inherited.is_empty() {
        nested_statement_scope(per_row.as_slice(), from, storage, txid, arena)?
    } else {
        inherited
    };
    let mut scope = None;
    let outer = outer.map(|outer| {
        super::super::eval::StatementSubqueryScope::wrap(outer, statement, &mut scope)
    });
    let mut base = eval_subquery_nodes(
        uncorr.as_slice(),
        storage,
        txid,
        arena,
        params,
        SUBQUERY_DEPTH,
        outer,
        // A query run for no enclosing row reads none of the statement's
        // slots: they belong to the queries it runs for each of its rows.
        outer.map_or_else(Default::default, |_| statement),
        sequences,
        SubqueryTiming::FirstRead {
            uncorrelated: true,
            runs: DeferredRuns::Query(storage),
        },
        &[],
        None,
    )?;
    base.statement = statement;
    base.bindings = match inherited.bindings {
        Some(nested) => nested.bind(corr.as_slice(), storage, txid, row_types, arena)?,
        None => bind_correlated_subqueries(corr.as_slice(), storage, txid, arena, row_types)?,
    };
    // The correlated subqueries run where evaluation reaches them, for the
    // row the query bound last, as PostgreSQL's subplans do.
    if !corr.is_empty() {
        let row =
            core::cell::Cell::from_mut(arena.alloc(None::<BoundRow>).map_err(|_| arena_full())?);
        // The runner reads `storage`, so it lives no longer than its borrow.
        let executors: &'h Arena = arena;
        let runner: &'h CorrelatedSubqueries<'h, 'a> = executors
            .alloc(CorrelatedSubqueries {
                storage,
                txid,
                bindings: base.bindings,
                statement,
                row,
            })
            .map_err(|_| arena_full())?;
        let uncorrelated = base.deferred;
        let correlated = corr.as_slice();
        base.deferred = executors
            .alloc_slice_with(uncorrelated.len() + correlated.len(), |index| {
                uncorrelated.get(index).copied().unwrap_or_else(|| {
                    super::super::eval::DeferredSubquery {
                        node: (correlated[index - uncorrelated.len()] as *const Expr).cast(),
                        origin: (correlated[index - uncorrelated.len()] as *const Expr).cast(),
                        executor: super::super::eval::DeferredRunner::Executor(runner),
                        owner: arena,
                        cache: None,
                    }
                })
            })
            .map_err(|_| arena_full())?;
        base.correlated = Some(runner);
    }
    Ok(OuterSubs {
        base,
        correlated: corr.as_slice(),
    })
}

/// Whether `node` is a subquery that reads no column of its query and calls
/// no volatile or user-defined function, so it has one result for the
/// statement, run when first read. Correlation is read from its FROM items
/// as written; one that cannot be resolved that way (a view, which the
/// general executor expands as it runs the subquery) is not stable here.
pub(super) fn stable_uncorrelated<'a>(
    node: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> bool {
    let (Expr::Subquery(select)
    | Expr::Exists(select)
    | Expr::ArraySubquery(select)
    | Expr::RowSubquery { select, .. }
    | Expr::InSubquery { select, .. }
    | Expr::QuantifiedSubquery { select, .. }) = node
    else {
        return false;
    };
    if super::cte::select_contains_function(select, &|name, arguments| {
        crate::sql::ast::is_volatile_function(name)
            || storage.has_callable_candidate(name, arguments, txid)
    }) {
        return false;
    }
    matches!(
        subquery_node_correlated(node, storage, txid, arena),
        Ok(false)
    )
}

/// The kept state of a reader's uncorrelated subqueries, which run when an
/// expression first reads them, as PostgreSQL's initPlans do: one cache per
/// subquery in `owner`'s persistent tail, which a reader's per-row rewinds
/// and resumed attempts do not reclaim. Nothing runs here, and nothing here
/// keeps a `Storage` borrow: each call runs them through its own
/// ([`Self::values`]).
#[derive(Clone, Copy)]
pub(crate) struct FirstReadSubqueries<'a> {
    nodes: &'a [&'a Expr<'a>],
    caches: &'a [core::cell::Cell<super::super::eval::DeferredSubqueryCache>],
    owner: &'a Arena,
}

pub(super) fn first_read_subqueries<'a>(
    nodes: &'a [&'a Expr<'a>],
    arena: &'a Arena,
) -> Result<FirstReadSubqueries<'a>, SqlError> {
    Ok(FirstReadSubqueries {
        nodes,
        caches: slot_caches(nodes.len(), arena)?,
        owner: arena,
    })
}

impl<'a> FirstReadSubqueries<'a> {
    /// The subqueries for one call reading through `storage`, their slots in
    /// the call's `work` memory.
    pub(super) fn values<'h>(
        &self,
        storage: &'h Storage,
        txid: u32,
        work: &'h Arena,
    ) -> Result<SubqueryValues<'h, 'a>, SqlError>
    where
        'a: 'h,
    {
        Ok(SubqueryValues {
            scalars: &[],
            lists: &[],
            deferred: statement_slots(
                self.nodes,
                self.caches,
                storage,
                txid,
                self.owner,
                SlotMemory::Call(work),
            )?,
            statement: super::super::eval::StatementScope::default(),
            bindings: &[],
            correlated: None,
        })
    }
}

/// One cache per statement slot, in `arena`'s persistent tail.
fn slot_caches(
    count: usize,
    arena: &Arena,
) -> Result<&[core::cell::Cell<super::super::eval::DeferredSubqueryCache>], SqlError> {
    let caches = arena
        .alloc_persistent_slice_with(count, |_| {
            super::super::eval::DeferredSubqueryCache::default()
        })
        .map_err(|_| arena_full())?;
    Ok(core::cell::Cell::from_mut(caches).as_slice_of_cells())
}

/// Where statement slots live: in an arena's persistent tail for the rest of
/// the statement, or in one call's memory.
#[derive(Clone, Copy)]
enum SlotMemory<'h> {
    Statement(&'h Arena),
    Call(&'h Arena),
}

/// A slot for each of `nodes`, uncorrelated subqueries run through `storage`
/// when first read and kept for the statement in `caches`, their results in
/// `owner`'s retained bytes.
fn statement_slots<'h>(
    nodes: &[&Expr<'_>],
    caches: &'h [core::cell::Cell<super::super::eval::DeferredSubqueryCache>],
    storage: &'h Storage,
    txid: u32,
    owner: &'h Arena,
    memory: SlotMemory<'h>,
) -> Result<&'h [super::super::eval::DeferredSubquery<'h>], SqlError> {
    if nodes.is_empty() {
        return Ok(&[]);
    }
    let executor = StatementSubqueries(ProceduralSubqueries { storage, txid });
    let slot = |executor: &'h dyn super::super::eval::SubqueryExecution| {
        move |index: usize| super::super::eval::DeferredSubquery {
            node: (nodes[index] as *const Expr).cast(),
            origin: (nodes[index] as *const Expr).cast(),
            executor: super::super::eval::DeferredRunner::Executor(executor),
            owner,
            cache: Some(&caches[index]),
        }
    };
    let slots = match memory {
        SlotMemory::Statement(arena) => {
            let executor = &arena
                .alloc_persistent_slice_with(1, |_| executor)
                .map_err(|_| arena_full())?[0];
            arena.alloc_persistent_slice_with(nodes.len(), slot(executor))
        }
        SlotMemory::Call(arena) => {
            let executor = arena.alloc(executor).map_err(|_| arena_full())?;
            arena.alloc_slice_with(nodes.len(), slot(executor))
        }
    };
    Ok(slots.map_err(|_| arena_full())?)
}

/// Slots for the uncorrelated subqueries nested, at any depth, in the
/// `correlated` subqueries of a query, its `LATERAL` FROM subqueries and
/// its FROM function arguments, which all run again for each row of the
/// query (or of the items to their left). Each one reads only its own FROM
/// items, so its value holds for the statement: PostgreSQL runs it once as
/// an initPlan however many times the query around it runs, and here every
/// run of that query finds the one slot.
///
/// The scope also holds a binding table with an entry for each correlated
/// subquery found there, filled as each is first prepared.
pub(super) fn nested_statement_scope<'h, 'a: 'h>(
    correlated: &[&'a Expr<'a>],
    from: Option<&'a crate::sql::ast::FromClause<'a>>,
    storage: &'h Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<super::super::eval::StatementScope<'h, 'a>, SqlError> {
    fn function_arguments<'a>(
        table: &'a crate::sql::ast::TableRef<'a>,
        found: &mut ArenaList<'a, &'a Expr<'a>>,
    ) -> Result<(), SqlError> {
        for argument in table.func_args.unwrap_or(&[]) {
            collect_subqueries(argument, found)?;
        }
        for function in table.rows_from.unwrap_or(&[]) {
            function_arguments(function, found)?;
        }
        Ok(())
    }
    let mut runs_per_row = ArenaList::new(arena);
    for &node in correlated {
        runs_per_row.push(node).map_err(|_| arena_full())?;
    }
    let mut lateral = ArenaList::new(arena);
    if let Some(from) = from {
        for table in core::iter::once(&from.base).chain(from.joins.iter().map(|join| &join.table)) {
            if let Some(select) = table.subquery.filter(|_| table.lateral) {
                lateral.push(select).map_err(|_| arena_full())?;
            }
            function_arguments(table, &mut runs_per_row)?;
        }
    }
    if runs_per_row.is_empty() && lateral.is_empty() {
        return Ok(super::super::eval::StatementScope::default());
    }
    let mut found = ArenaList::new(arena);
    let mut correlated = ArenaList::new(arena);
    let mut selects = ArenaList::new(arena);
    for &select in lateral.as_slice() {
        selects.push(select).map_err(|_| arena_full())?;
    }
    sort_nested_sublinks(
        runs_per_row.as_slice(),
        &mut found,
        &mut correlated,
        &mut selects,
        storage,
        txid,
        arena,
    )?;
    let mut next = 0;
    while let Some(&select) = selects.as_slice().get(next) {
        next += 1;
        let mut nodes = ArenaList::new(arena);
        collect_select_sublinks(select, &mut nodes, &mut selects)?;
        sort_nested_sublinks(
            nodes.as_slice(),
            &mut found,
            &mut correlated,
            &mut selects,
            storage,
            txid,
            arena,
        )?;
    }
    let slots: &'h Arena = arena;
    Ok(super::super::eval::StatementScope {
        slots: statement_slots(
            found.as_slice(),
            slot_caches(found.len(), arena)?,
            storage,
            txid,
            arena,
            SlotMemory::Statement(slots),
        )?,
        bindings: NestedBindings::new(correlated.as_slice(), arena)?,
    })
}

/// Adds each uncorrelated subquery of `nodes` to `found` and the query of
/// each correlated one to `selects`, whose subqueries run again with it.
fn sort_nested_sublinks<'a>(
    nodes: &[&'a Expr<'a>],
    found: &mut ArenaList<'a, &'a Expr<'a>>,
    correlated: &mut ArenaList<'a, &'a Expr<'a>>,
    selects: &mut ArenaList<'a, &'a Select<'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    for &node in nodes {
        // A correlation that cannot be read here counts as one.
        if matches!(
            subquery_node_correlated(node, storage, txid, arena),
            Ok(false)
        ) {
            if !found
                .as_slice()
                .iter()
                .any(|&seen| core::ptr::eq(seen, node))
            {
                found.push(node).map_err(|_| arena_full())?;
            }
        } else if let Some(select) = sublink_select(node) {
            correlated.push(node).map_err(|_| arena_full())?;
            selects.push(select).map_err(|_| arena_full())?;
        }
    }
    Ok(())
}

/// Runs the subquery `node` in its own instrumented block until the
/// returned scope ends.
pub(crate) fn enter_sublink_of(node: &Expr<'_>) -> Option<super::instrument::SublinkEntered> {
    sublink_select(node).map(|select| super::instrument::enter_sublink(select))
}

fn sublink_select<'a>(node: &'a Expr<'a>) -> Option<&'a Select<'a>> {
    match node {
        Expr::Subquery(select)
        | Expr::Exists(select)
        | Expr::ArraySubquery(select)
        | Expr::RowSubquery { select, .. }
        | Expr::InSubquery { select, .. }
        | Expr::QuantifiedSubquery { select, .. } => Some(select),
        _ => None,
    }
}

/// Collects the subqueries in `select`'s own expressions into `nodes`, and
/// into `selects` the queries it runs as part of itself: its derived tables,
/// `WITH` bodies and set-operation branches.
fn collect_select_sublinks<'a>(
    select: &'a Select<'a>,
    nodes: &mut ArenaList<'a, &'a Expr<'a>>,
    selects: &mut ArenaList<'a, &'a Select<'a>>,
) -> Result<(), SqlError> {
    fn from_item<'a>(
        table: &'a crate::sql::ast::TableRef<'a>,
        nodes: &mut ArenaList<'a, &'a Expr<'a>>,
        selects: &mut ArenaList<'a, &'a Select<'a>>,
    ) -> Result<(), SqlError> {
        if let Some(sample) = table.sample {
            collect_subqueries(sample.percentage, nodes)?;
            if let Some(repeatable) = sample.repeatable {
                collect_subqueries(repeatable, nodes)?;
            }
        }
        for argument in table.func_args.unwrap_or(&[]) {
            collect_subqueries(argument, nodes)?;
        }
        for function in table.rows_from.unwrap_or(&[]) {
            from_item(function, nodes, selects)?;
        }
        if let Some(select) = table.subquery {
            selects.push(select).map_err(|_| arena_full())?;
        }
        Ok(())
    }
    if let Some(from) = select.from.as_ref() {
        from_item(&from.base, nodes, selects)?;
        for join in from.joins {
            from_item(&join.table, nodes, selects)?;
            if let Some(on) = join.on {
                collect_subqueries(on, nodes)?;
            }
        }
    }
    let items = select.items.iter().filter_map(|item| match item {
        SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
            Some(*expression)
        }
        _ => None,
    });
    for expression in items
        .chain(select.where_clause)
        .chain(select.having)
        .chain(select.group_by.iter().copied())
        .chain(select.distinct_on.iter().copied())
        .chain(select.order_by.iter().map(|order| order.expression))
        .chain(select.limit)
        .chain(select.offset)
    {
        collect_subqueries(expression, nodes)?;
    }
    for cte in select.with {
        selects.push(cte.query).map_err(|_| arena_full())?;
    }
    if let Some(tree) = select.set_body {
        fn leaves<'a>(
            tree: &'a SetTree<'a>,
            selects: &mut ArenaList<'a, &'a Select<'a>>,
        ) -> Result<(), SqlError> {
            match tree {
                SetTree::Select(select) => selects.push(select).map_err(|_| arena_full()),
                SetTree::Op { left, right, .. } => {
                    leaves(left, selects)?;
                    leaves(right, selects)
                }
            }
        }
        leaves(tree, selects)?;
    }
    Ok(())
}

/// Runs a top-level statement's uncorrelated subqueries: they read no row
/// of the statement, so the row an expression is evaluated over is not
/// passed on.
#[derive(Clone, Copy)]
struct StatementSubqueries<'s>(ProceduralSubqueries<'s>);

impl super::super::eval::SubqueryExecution for StatementSubqueries<'_> {
    fn evaluate<'a>(
        &self,
        expression: &Expr<'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        _outer: &dyn ColumnLookup<'a>,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<super::super::eval::SubqueryResult<'a>, SqlError> {
        self.0.evaluate(
            expression,
            arena,
            params,
            &crate::sql::eval::NoColumns,
            sequences,
        )
    }

    fn evaluate_scanned_list<'a>(
        &self,
        expression: &Expr<'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        _outer: &dyn ColumnLookup<'a>,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
        scanned: crate::sql::eval::ScannedList<'_>,
        visit: &mut crate::sql::eval::ListVisitor<'_, 'a>,
    ) -> Result<Option<SubqueryList<'a>>, SqlError> {
        self.0.evaluate_scanned_list(
            expression,
            arena,
            params,
            &crate::sql::eval::NoColumns,
            sequences,
            scanned,
            visit,
        )
    }
}

/// Runs a query's correlated subqueries where evaluation reaches them, as
/// PostgreSQL's subplans run: a row that never reaches one (a `CASE` branch
/// it does not take, a `COALESCE` argument after a non-NULL one) never runs
/// it. Each row the query produces binds itself here before its expressions
/// are evaluated ([`Self::bind_row`]), so a subquery reads that row and the
/// rows enclosing it. The runner and its binding are fixed per statement;
/// a run's values live in the evaluation's arena like any expression's.
#[derive(Clone, Copy)]
pub(crate) struct CorrelatedSubqueries<'s, 'a> {
    storage: &'s Storage,
    txid: u32,
    bindings: &'a [SubqueryBinding<'a>],
    statement: super::super::eval::StatementScope<'s, 'a>,
    row: &'a core::cell::Cell<Option<BoundRow>>,
}

/// The row a query is evaluating, and the rows enclosing it, with their
/// lifetimes erased: valid while that row's expressions are evaluated.
#[derive(Clone, Copy)]
struct BoundRow {
    row: *const (dyn ColumnLookup<'static> + 'static),
    enclosing: Option<*const (dyn ColumnLookup<'static> + 'static)>,
}

impl<'a> CorrelatedSubqueries<'_, 'a> {
    /// Makes `row`, inside `enclosing`, the row the correlated subqueries
    /// read while the returned binding lives; dropping it restores the
    /// previous binding. Without a binding a subquery reads the row it is
    /// evaluated against.
    pub(crate) fn bind_row<'g>(
        &'g self,
        row: &'g dyn ColumnLookup<'a>,
        enclosing: Option<&'g dyn ColumnLookup<'a>>,
    ) -> RowBinding<'g> {
        // SAFETY: only the lifetimes are erased; the binding is dropped
        // before `row` and `enclosing` are, so `evaluate` never reads a row
        // that is gone.
        let erase = |lookup: &dyn ColumnLookup<'a>| unsafe {
            core::mem::transmute::<
                *const (dyn ColumnLookup<'a> + '_),
                *const (dyn ColumnLookup<'static> + 'static),
            >(lookup)
        };
        let previous = self.row.replace(Some(BoundRow {
            row: erase(row),
            enclosing: enclosing.map(erase),
        }));
        RowBinding {
            cell: self.row,
            previous,
        }
    }
}

/// The row a [`CorrelatedSubqueries`] reads while this lives.
pub(crate) struct RowBinding<'g> {
    cell: &'g core::cell::Cell<Option<BoundRow>>,
    previous: Option<BoundRow>,
}

impl Drop for RowBinding<'_> {
    fn drop(&mut self) {
        self.cell.set(self.previous);
    }
}

impl<'s> super::super::eval::SubqueryExecution for CorrelatedSubqueries<'s, '_> {
    fn evaluate<'x>(
        &self,
        expression: &Expr<'x>,
        arena: &'x Arena,
        params: &[Datum<'x>],
        row: &dyn ColumnLookup<'x>,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<super::super::eval::SubqueryResult<'x>, SqlError> {
        self.run(expression, arena, params, row, sequences, None)
    }

    /// A correlated subquery's rows come one at a time, as PostgreSQL's
    /// per-row subplan compares each before it reads the next.
    fn evaluate_list<'x>(
        &self,
        expression: &Expr<'x>,
        arena: &'x Arena,
        params: &[Datum<'x>],
        row: &dyn ColumnLookup<'x>,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
        visit: &mut crate::sql::eval::ListVisitor<'_, 'x>,
    ) -> Result<SubqueryList<'x>, SqlError> {
        match self.run(expression, arena, params, row, sequences, Some(visit))? {
            super::super::eval::SubqueryResult::List(list) => Ok(list),
            super::super::eval::SubqueryResult::Scalar { .. } => Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a list subquery produced a scalar"
            )),
        }
    }
}

impl<'s> CorrelatedSubqueries<'s, '_> {
    /// Runs `expression` for the bound row; an `IN`, `ANY` or `ALL`
    /// subquery hands its rows to `list_rows` when given.
    fn run<'x>(
        &self,
        expression: &Expr<'x>,
        arena: &'x Arena,
        params: &[Datum<'x>],
        row: &dyn ColumnLookup<'x>,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
        list_rows: Option<&mut crate::sql::eval::ListVisitor<'_, 'x>>,
    ) -> Result<super::super::eval::SubqueryResult<'x>, SqlError> {
        // SAFETY: a bound row outlives its binding (see `bind_row`), and the
        // statement's bindings outlive every row.
        let (row, enclosing, bindings, statement) = unsafe {
            let (row, enclosing) = match self.row.get() {
                Some(bound) => (
                    &*core::mem::transmute::<
                        *const (dyn ColumnLookup<'static> + 'static),
                        *const (dyn ColumnLookup<'x> + 'static),
                    >(bound.row),
                    bound.enclosing.map(|enclosing| {
                        &*core::mem::transmute::<
                            *const (dyn ColumnLookup<'static> + 'static),
                            *const (dyn ColumnLookup<'x> + 'static),
                        >(enclosing)
                    }),
                ),
                // The row being evaluated, which carries its enclosing rows.
                None => (row, None),
            };
            (
                row,
                enclosing,
                core::mem::transmute::<&[SubqueryBinding<'_>], &'x [SubqueryBinding<'x>]>(
                    self.bindings,
                ),
                core::mem::transmute::<
                    super::super::eval::StatementScope<'s, '_>,
                    super::super::eval::StatementScope<'s, 'x>,
                >(self.statement),
            )
        };
        let storage = self.storage;
        let chained = Chained {
            inner: row,
            outer: enclosing,
        };
        let mut scope = None;
        let outer =
            super::super::eval::StatementSubqueryScope::wrap(&chained, statement, &mut scope);
        let borrowed = eval_subquery_nodes(
            &[expression],
            storage,
            self.txid,
            arena,
            params,
            SUBQUERY_DEPTH,
            Some(outer),
            statement,
            sequences,
            SubqueryTiming::Now,
            bindings,
            list_rows,
        )?;
        let values = detach_subquery_values(borrowed, arena)?;
        match (values.scalars, values.lists) {
            ([(_, value, witness)], []) => Ok(super::super::eval::SubqueryResult::Scalar {
                value: *value,
                witness: *witness,
            }),
            ([], [list]) => Ok(super::super::eval::SubqueryResult::List(*list)),
            _ => Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "one subquery produced an invalid result shape"
            )),
        }
    }
}

/// Binds `row`, inside `enclosing`, as the row a query's correlated
/// subqueries read while the returned binding lives (see
/// [`CorrelatedSubqueries`]).
pub(super) fn bind_correlated_row<'g, 'a>(
    base: &SubqueryValues<'g, 'a>,
    row: &'g dyn ColumnLookup<'a>,
    enclosing: Option<&'g dyn ColumnLookup<'a>>,
) -> Option<RowBinding<'g>>
where
    'a: 'g,
{
    base.correlated
        .map(|correlated| correlated.bind_row(row, enclosing))
}

/// Evaluates a `WHERE` that reads correlated subqueries for one row: they
/// run as its evaluation reaches them. Keeping this at the subquery choke
/// point makes every scan path apply `WHERE` before it evaluates correlated
/// projection or ordering work.
pub(super) fn correlated_where_passes<'a>(
    base: &SubqueryValues<'_, 'a>,
    predicate: Option<&'a Expr<'a>>,
    row: &dyn ColumnLookup<'a>,
    enclosing: Option<&dyn ColumnLookup<'a>>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
) -> Result<bool, SqlError> {
    let Some(predicate) = predicate else {
        return Ok(true);
    };
    let _binding = bind_correlated_row(base, row, enclosing);
    let row = Chained {
        inner: row,
        outer: enclosing,
    };
    where_passes(predicate, arena, params, &row, hooks)
}

/// A representative zero value of a column type, used to coerce an IN operand
/// to the subquery's result type even over an empty or all-NULL set. Text /
/// bytea / numeric use a text witness, which `coerce_unknown` leaves untouched
/// (no spurious error), matching that these accept an unknown literal as-is.
pub(crate) fn type_witness(ct: ColType) -> Result<Datum<'static>, SqlError> {
    Ok(match ct {
        ColType::Void | ColType::Internal | ColType::Pseudo(_) => Datum::Null,
        ColType::PgDdlCommand => Datum::PgDdlCommand,
        ColType::AnyArray => Datum::Null,
        // An empty record: enough for coerce_unknown to leave values alone.
        ColType::Record => Datum::Record(&[]),
        // A named composite is not an anonymous record: even an empty
        // subquery must retain the catalog slot so ARRAY(subquery) chooses
        // the named composite array OID.
        ColType::Composite(slot) => Datum::Composite {
            slot: crate::storage::TypeCreation::require(slot)?,
            fields: &[],
        },
        ColType::Bool => Datum::Bool(false),
        ColType::Int2 | ColType::Int4 => Datum::Int4(0),
        ColType::PgNodeTree => Datum::PgNodeTree(crate::sql::catalog_node::CatalogNode::NULL),
        ColType::PgNdistinct
        | ColType::PgDependencies
        | ColType::PgMcvList
        | ColType::PgStatisticArray
        | ColType::AclItem => Datum::Text(""),
        ColType::Oid | ColType::Xid => Datum::Oid(0),
        ColType::Xid8 => Datum::Xid8(0),
        ColType::PgSnapshot | ColType::TxidSnapshot => Datum::Snapshot {
            value: crate::sql::snapshot::WITNESS,
            legacy: ct == ColType::TxidSnapshot,
        },
        ColType::PgLsn => Datum::PgLsn(0),
        ColType::Money => Datum::Money(0),
        ColType::Tid => Datum::Tid(crate::sql::types::Tid {
            block: 0,
            offset: 0,
        }),
        ColType::Cid => Datum::Cid(0),
        ColType::Regtype => Datum::Regtype {
            referenced_oid: 0,
            name: "-",
        },
        ColType::Regproc
        | ColType::Regprocedure
        | ColType::Regoper
        | ColType::Regoperator
        | ColType::Regclass
        | ColType::Regnamespace
        | ColType::Regrole
        | ColType::Regconfig
        | ColType::Regdictionary
        | ColType::Regcollation => Datum::RegObject {
            type_oid: ct.oid(),
            referenced_oid: 0,
            name: "-",
        },
        ColType::Int8 => Datum::Int8(0),
        ColType::Time => Datum::Time(0),
        ColType::Timetz => Datum::Timetz(0, 0),
        ColType::Interval => Datum::Interval(crate::sql::types::Interval {
            months: 0,
            days: 0,
            micros: 0,
        }),
        ColType::Json => Datum::Json {
            text: "null",
            jsonb: false,
        },
        ColType::Jsonb => Datum::Json {
            text: "null",
            jsonb: true,
        },
        ColType::Xml => Datum::Xml(""),
        ColType::Jsonpath => Datum::JsonPath("$"),
        ColType::TsVector => Datum::TsVector(crate::sql::full_text::restore_vector("")),
        ColType::TsQuery => Datum::TsQuery(crate::sql::full_text::restore_query("")),
        ColType::Array(element) => Datum::Array {
            element,
            raw: crate::sql::array::EMPTY,
        },
        ColType::Int2Vector => Datum::Int2Vector {
            lower_bound: 0,
            raw: &[],
        },
        ColType::OidVector => Datum::OidVector {
            lower_bound: 0,
            raw: &[],
        },
        ColType::Float4 => Datum::Float4(0.0),
        ColType::Float8 => Datum::Float8(0.0),
        ColType::Date => Datum::Date(0),
        ColType::Timestamp => Datum::Timestamp(0),
        ColType::Timestamptz => Datum::Timestamptz(0),
        ColType::Uuid => Datum::Uuid([0; 16]),
        ColType::Char
        | ColType::Text
        | ColType::Refcursor
        | ColType::Varchar
        | ColType::Bpchar
        | ColType::Name => Datum::Text(""),
        ColType::Bytea => Datum::Bytea(&[]),
        ColType::Numeric => Datum::Numeric(crate::sql::numeric::Numeric::ZERO),
        ColType::Range(kind) => Datum::Range {
            text: "empty",
            kind,
        },
        ColType::Bit { varying } => Datum::Bit { bits: "", varying },
        ColType::Multirange(kind) => Datum::Multirange { text: "{}", kind },
        ColType::Inet => Datum::Inet(crate::sql::net::NetAddr::zero_v4()),
        ColType::Cidr => Datum::Cidr(crate::sql::net::NetAddr::zero_v4()),
        ColType::Macaddr => Datum::Macaddr([0; 6]),
        ColType::Macaddr8 => Datum::Macaddr8([0; 8]),
        ColType::Geometry(kind) => Datum::Geometry {
            kind,
            text: match kind {
                crate::sql::types::GeometryKind::Point => "(0,0)",
                crate::sql::types::GeometryKind::Lseg => "[(0,0),(0,0)]",
                crate::sql::types::GeometryKind::Path => "[(0,0)]",
                crate::sql::types::GeometryKind::Box => "(0,0),(0,0)",
                crate::sql::types::GeometryKind::Polygon => "((0,0),(0,0),(0,0))",
                crate::sql::types::GeometryKind::Line => "{0,0,0}",
                crate::sql::types::GeometryKind::Circle => "<(0,0),0>",
            },
        },
        // A witness carries only the type; the empty label is never compared or
        // output (an empty/all-NULL set produces no rows).
        ColType::Enum(slot) => Datum::Enum {
            slot: crate::storage::TypeCreation::require(slot)?,
            member: None,
            sort: 0.0,
            label: "",
        },
    })
}

/// The type witness for a subquery's single result column, inferred from its
/// projection expression. It is resolved through the same catalog boundary as
/// a query descriptor, because it determines empty-subquery coercion.
pub(crate) fn subquery_witness(
    storage: &Storage,
    txid: u32,
    item: &Expr,
    scope: Option<&QueryScope>,
    arena: &Arena,
) -> Result<Datum<'static>, SqlError> {
    subquery_witness_with_outer(storage, txid, item, scope, None, arena)
}

fn subquery_witness_with_outer(
    storage: &Storage,
    txid: u32,
    item: &Expr,
    scope: Option<&QueryScope>,
    outer: Option<&dyn ColumnLookup<'_>>,
    arena: &Arena,
) -> Result<Datum<'static>, SqlError> {
    subquery_item_type(storage, txid, item, scope, outer, arena).map(|(_, witness)| witness)
}

/// A subquery item's declared type and its value witness. The type survives
/// where the witness cannot carry it: a pseudo-type such as `cstring` has
/// none.
fn subquery_item_type(
    storage: &Storage,
    txid: u32,
    item: &Expr,
    scope: Option<&QueryScope>,
    outer: Option<&dyn ColumnLookup<'_>>,
    arena: &Arena,
) -> Result<(i32, Datum<'static>), SqlError> {
    let inferred = crate::sql::exec::infer_type_res(
        item,
        &SubqueryColumns {
            scope,
            outer,
            catalog: crate::sql::exec::CatalogCols {
                remote_ctid: false,
                definition: None,
                alias: None,
                output_aliases: &[],
                storage,
                txid,
                arena,
            },
        },
    )?;
    if inferred.0 == crate::sql::types::oid::UNKNOWN {
        return Ok((ColType::Text.oid(), type_witness(ColType::Text)?));
    }
    Ok((inferred.0, catalog_type_witness(storage, txid, inferred.0)?))
}

/// Query and procedural subqueries resolve inner columns before outer values,
/// while retaining catalog identities for domains, routines and nested queries.
pub(super) struct SubqueryColumns<'scope, 'definition, 'outer, 'row, 'catalog> {
    pub(super) scope: Option<&'scope QueryScope<'definition>>,
    pub(super) outer: Option<&'outer dyn ColumnLookup<'row>>,
    pub(super) catalog: crate::sql::exec::CatalogCols<'catalog>,
}

impl<'scope, 'definition, 'outer, 'row, 'catalog>
    SubqueryColumns<'scope, 'definition, 'outer, 'row, 'catalog>
{
    /// Static types of `scope`'s columns, then of the enclosing queries'.
    pub(super) fn of_scope(
        scope: &'scope QueryScope<'definition>,
        outer: Option<&'outer dyn ColumnLookup<'row>>,
        storage: &'catalog Storage,
        txid: u32,
        arena: &'catalog Arena,
    ) -> Self {
        Self {
            scope: Some(scope),
            outer,
            catalog: crate::sql::exec::CatalogCols {
                remote_ctid: false,
                definition: None,
                alias: None,
                output_aliases: &[],
                storage,
                txid,
                arena,
            },
        }
    }
}

impl crate::sql::exec::ColTypeResolver for SubqueryColumns<'_, '_, '_, '_, '_> {
    /// A whole row of this level's tables, else of an enclosing level, such
    /// as a trigger's `NEW` around a statement's subquery.
    fn is_whole_row(&self, name: &str) -> bool {
        match self.scope {
            Some(scope) if scope.qualified_star_columns(name).is_ok() => true,
            None if self.catalog.is_whole_row(name) => true,
            _ => self
                .outer
                .is_some_and(|outer| outer.whole_row_type(name).is_some()),
        }
    }

    fn whole_row_field(
        &self,
        name: &str,
        index: usize,
    ) -> Option<(crate::util::StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        let own = match self.scope {
            Some(scope) => scope.qualified_star_columns(name).is_ok(),
            None => self.catalog.is_whole_row(name),
        };
        if own {
            return match self.scope {
                Some(scope) => CatalogScopeCols {
                    scope,
                    outer: None,
                    storage: self.catalog.storage,
                    txid: self.catalog.txid,
                    arena: self.catalog.arena,
                }
                .whole_row_field(name, index),
                None => self.catalog.whole_row_field(name, index),
            };
        }
        let catalog =
            super::storage_catalog(self.catalog.storage, self.catalog.arena, self.catalog.txid);
        crate::sql::exec::ColTypeResolver::whole_row_field(
            &crate::sql::eval::RuntimeColumnTypes {
                row: self.outer?,
                catalog: Some(&catalog),
            },
            name,
            index,
        )
    }

    fn validate_enum_input_literal(&self, text: &str, target_oid: i32) -> Result<(), SqlError> {
        self.catalog.validate_enum_input_literal(text, target_oid)
    }

    fn validate_literal_input(&self, text: &str, target_oid: i32) -> Result<(), SqlError> {
        self.catalog.validate_literal_input(text, target_oid)
    }

    fn validate_call_literal_inputs(
        &self,
        selection: crate::sql::eval::RoutineCallSelection,
        args: &[&crate::sql::ast::Expr<'_>],
        argument_names: &[Option<&str>],
        variadic: bool,
    ) -> Result<(), SqlError> {
        self.catalog
            .validate_call_literal_inputs(selection, args, argument_names, variadic)
    }

    fn is_empty_scope(&self) -> bool {
        self.scope.is_none_or(|scope| scope.n == 0)
            && self.outer.is_none_or(|outer| outer.is_empty_scope())
            && self.catalog.is_empty_scope()
    }

    fn type_name_fixed(&self, oid: i32) -> Result<Option<crate::util::StackStr<260>>, SqlError> {
        self.catalog.type_name_fixed(oid)
    }

    fn routine_call_selection(
        &self,
        name: &str,
        kind: crate::sql::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
    ) -> Option<crate::storage::RoutineCallSelection> {
        self.catalog.routine_call_selection(
            name,
            kind,
            bound_oid,
            argument_names,
            variadic,
            arguments,
        )
    }

    fn validate_explicit_cast(
        &self,
        source_oid: i32,
        target_oid: i32,
        target: ColType,
    ) -> Result<(), SqlError> {
        self.catalog
            .validate_explicit_cast(source_oid, target_oid, target)
    }

    fn visit_named_composite_fields(
        &self,
        name: &str,
        visit: &mut dyn FnMut(&str, crate::sql::exec::StaticTypeMeta),
    ) -> Result<Option<usize>, SqlError> {
        self.catalog.visit_named_composite_fields(name, visit)
    }

    fn routine_record_field(
        &self,
        name: &str,
        kind: crate::sql::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
        index: usize,
    ) -> Option<(crate::util::StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        self.catalog.routine_record_field(
            name,
            kind,
            bound_oid,
            argument_names,
            variadic,
            arguments,
            index,
        )
    }

    fn resolve(&self, qualifier: Option<&str>, name: &str) -> Result<ColType, SqlError> {
        let inner = match self.scope {
            Some(scope) => ScopeCols(scope).resolve(qualifier, name),
            None => self.catalog.resolve(qualifier, name),
        };
        match inner {
            Ok(ctype) => Ok(ctype),
            Err(error)
                if matches!(
                    error.sqlstate.as_str(),
                    sqlstate::UNDEFINED_COLUMN | sqlstate::UNDEFINED_TABLE
                ) =>
            {
                if qualifier.is_some_and(|qualifier| {
                    self.scope.map_or_else(
                        || self.catalog.is_whole_row(qualifier),
                        |scope| scope.qualified_star_columns(qualifier).is_ok(),
                    )
                }) {
                    return Err(error);
                }
                let outer = self.outer.ok_or(error)?;
                let catalog = super::storage_catalog(
                    self.catalog.storage,
                    self.catalog.arena,
                    self.catalog.txid,
                );
                crate::sql::exec::ColTypeResolver::resolve(
                    &crate::sql::eval::RuntimeColumnTypes {
                        row: outer,
                        catalog: Some(&catalog),
                    },
                    qualifier,
                    name,
                )
            }
            Err(error) => Err(error),
        }
    }

    fn column_meta(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::sql::exec::StaticTypeMeta> {
        if let Some(scope) = self.scope
            && scope.find_column(qualifier, name).is_err_and(|error| {
                !matches!(
                    error.sqlstate.as_str(),
                    sqlstate::UNDEFINED_COLUMN | sqlstate::UNDEFINED_TABLE
                )
            })
        {
            return None;
        }
        if let Some(scope) = self.scope
            && scope.find_column(qualifier, name).is_ok()
        {
            return CatalogScopeCols {
                scope,
                outer: None,
                storage: self.catalog.storage,
                txid: self.catalog.txid,
                arena: self.catalog.arena,
            }
            .column_meta(qualifier, name);
        }
        if qualifier.is_some_and(|qualifier| {
            self.scope.map_or_else(
                || self.catalog.is_whole_row(qualifier),
                |scope| scope.qualified_star_columns(qualifier).is_ok(),
            )
        }) {
            return None;
        }
        let outer = self.outer?;
        let catalog =
            super::storage_catalog(self.catalog.storage, self.catalog.arena, self.catalog.txid);
        crate::sql::exec::ColTypeResolver::column_meta(
            &crate::sql::eval::RuntimeColumnTypes {
                row: outer,
                catalog: Some(&catalog),
            },
            qualifier,
            name,
        )
    }

    fn visit_composite_fields(
        &self,
        creation: Option<crate::storage::TypeCreation>,
        visit: &mut dyn FnMut(&str, crate::sql::exec::StaticTypeMeta),
    ) -> Option<usize> {
        self.catalog.visit_composite_fields(creation, visit)
    }

    fn domain_base_type(&self, type_oid: i32) -> Option<ColType> {
        self.catalog.domain_base_type(type_oid)
    }

    fn select_common_type(&self, inputs: &[i32]) -> Result<i32, crate::storage::CommonTypeFailure> {
        self.catalog.select_common_type(inputs)
    }

    fn named_type_oid(&self, type_name: &str) -> Option<i32> {
        self.catalog.named_type_oid(type_name)
    }

    fn routine_result(
        &self,
        name: &str,
        kind: crate::sql::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
    ) -> Option<crate::sql::exec::StaticTypeMeta> {
        self.catalog
            .routine_result(name, kind, bound_oid, argument_names, variadic, arguments)
    }

    fn operator_result(
        &self,
        name: &str,
        left: i32,
        right: i32,
    ) -> Option<crate::sql::exec::StaticTypeMeta> {
        self.catalog.operator_result(name, left, right)
    }

    fn subquery_type(&self, expression: &Expr<'_>) -> Result<Option<(i32, i16)>, SqlError> {
        let schema = self.scope.map(ScopeSchema);
        let empty = crate::sql::eval::NoColumns;
        let inner: &dyn ColumnLookup<'_> = match &schema {
            Some(schema) => schema,
            None => &empty,
        };
        let outer = Chained {
            inner,
            outer: self.outer,
        };
        subquery_expression_type(
            expression,
            self.catalog.storage,
            self.catalog.txid,
            self.catalog.arena,
            &outer,
        )
        .map(|oid| oid.map(|oid| (oid, ColType::from_oid(oid).map_or(-1, ColType::typlen))))
    }

    fn whole_row_scalar_type(&self, name: &str) -> Option<ColType> {
        self.scope?.func_scalar_type(name)
    }

    fn whole_row_composite_type(&self, name: &str) -> Option<ColType> {
        self.scope?
            .whole_row_type(name)
            .filter(|ctype| matches!(ctype, ColType::Composite(_)))
    }

    fn table_columns(&self, name: &str) -> Option<&[crate::storage::ColumnMeta]> {
        let scope = self.scope?;
        let source = scope.source(name).ok()?;
        Some(scope.source_columns(source))
    }

    fn record_column_handle(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        let metadata = self.column_meta(qualifier, name)?;
        (metadata.ctype == ColType::Record && metadata.type_mod >= 0).then_some(metadata.type_mod)
    }
}

pub(crate) fn subquery_expression_type<'a>(
    expression: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &dyn ColumnLookup<'_>,
) -> Result<Option<i32>, SqlError> {
    let (select, array) = match expression {
        Expr::Subquery(select) => (select, false),
        Expr::ArraySubquery(select) => (select, true),
        // One column of a multiple-column assignment's sub-SELECT.
        Expr::RecordFieldIndex {
            base: Expr::RowSubquery { select, .. },
            index,
        } => {
            if select.set_body.is_some() {
                let mut type_oid = None;
                let mut column = 0;
                super::visit_projection_types(
                    select,
                    storage,
                    txid,
                    arena,
                    Some(outer),
                    &mut |source, _| {
                        if column == usize::from(*index) {
                            type_oid = Some(source);
                        }
                        column += 1;
                        Ok(())
                    },
                )?;
                return Ok(type_oid);
            }
            // Views in the sub-SELECT's FROM read through their expansion.
            let types = super::scope::OuterColumnTypes(outer);
            let select = super::cte::expand_ctes_in(select, storage, txid, Some(&types), arena)?;
            let Some(SelectItem::Expr { expression, .. }) = select.items.get(usize::from(*index))
            else {
                return Ok(None);
            };
            let scope = select
                .from
                .as_ref()
                .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, Some(outer)))
                .transpose()?;
            let columns = SubqueryColumns {
                scope: scope.as_ref(),
                outer: Some(outer),
                catalog: crate::sql::exec::CatalogCols {
                    remote_ctid: false,
                    definition: None,
                    alias: None,
                    output_aliases: &[],
                    storage,
                    txid,
                    arena,
                },
            };
            let type_oid = crate::sql::exec::infer_routine_argument_oid(expression, &columns)?;
            return Ok(Some(if type_oid == crate::sql::types::oid::UNKNOWN {
                ColType::Text.oid()
            } else {
                type_oid
            }));
        }
        _ => return Ok(None),
    };
    if select.set_body.is_some() && !array {
        // Each branch may read the enclosing row, as a correlated subquery does.
        let mut type_oid = None;
        let mut columns = 0usize;
        super::visit_projection_types(
            select,
            storage,
            txid,
            arena,
            Some(outer),
            &mut |source, _| {
                if columns == 0 {
                    type_oid = Some(source);
                }
                columns += 1;
                Ok(())
            },
        )?;
        if columns != 1 {
            return Err(subquery_shape_position(
                sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "subquery must return only one column"
                ),
                expression,
            ));
        }
        return Ok(type_oid);
    }
    if select.set_body.is_some() {
        let types = super::scope::OuterColumnTypes(outer);
        return super::subquery_result_type(expression, Some(&types), storage, txid, arena)
            .map(|result| result.map(|result| result.type_oid));
    }
    // Views in the subquery's FROM read through their expansion.
    let types = super::scope::OuterColumnTypes(outer);
    let select = super::cte::expand_ctes_in(select, storage, txid, Some(&types), arena)?;
    let scope = select
        .from
        .as_ref()
        .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, Some(outer)))
        .transpose()?;
    let columns = SubqueryColumns {
        scope: scope.as_ref(),
        outer: Some(outer),
        catalog: crate::sql::exec::CatalogCols {
            remote_ctid: false,
            definition: None,
            alias: None,
            output_aliases: &[],
            storage,
            txid,
            arena,
        },
    };
    let type_oid = match select.items {
        [SelectItem::Expr { expression, .. }] => {
            crate::sql::exec::infer_routine_argument_oid(expression, &columns)?
        }
        [SelectItem::Wildcard(_)]
            if scope
                .as_ref()
                .is_some_and(|scope| scope.star_columns() == 1) =>
        {
            let scope = scope.as_ref().unwrap();
            let entry = scope.star_entry(0);
            let user_type = match entry {
                crate::sql::query::scope::ResolvedColumn::Table(table, column) => {
                    scope.defs.get(table).expect("resolved source").columns[column].user_type
                }
                crate::sql::query::scope::ResolvedColumn::Merged(_)
                | crate::sql::query::scope::ResolvedColumn::TableOid(_) => None,
            };
            storage
                .routine_type_oid(scope.output_type(entry), user_type, txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "subquery column has no declared type"
                    )
                })?
        }
        _ => {
            let types = super::scope::OuterColumnTypes(outer);
            return super::subquery_result_type(expression, Some(&types), storage, txid, arena)
                .map(|result| result.map(|result| result.type_oid));
        }
    };
    let type_oid = if type_oid == crate::sql::types::oid::UNKNOWN {
        ColType::Text.oid()
    } else {
        type_oid
    };
    if !array {
        return Ok(Some(type_oid));
    }
    Ok(Some(
        array_element_plan(type_oid, storage, txid)?
            .element
            .array_oid(),
    ))
}

fn array_element_plan(
    type_oid: i32,
    storage: &Storage,
    txid: u32,
) -> Result<crate::sql::eval::ArrayConstructorType, SqlError> {
    let domain = matches!(
        crate::storage::NamedTypeKind::from_oid(type_oid),
        Some((crate::storage::NamedTypeKind::Domain, _, false))
    );
    let physical = crate::sql::eval::constructor_type_from_oid(type_oid, &|oid| {
        storage.domain_base_type_for_oid(oid, txid)
    });
    let element = if let Some((crate::storage::NamedTypeKind::Domain, creation, false)) =
        crate::storage::NamedTypeKind::from_oid(type_oid)
    {
        storage
            .domain_base_type_for_oid(type_oid, txid)
            .and_then(|base| crate::sql::types::ArrElem::domain(creation, base))
    } else {
        physical.and_then(|ctype| match ctype {
            ColType::Array(element) => Some(element),
            scalar => crate::sql::types::ArrElem::from_coltype(scalar),
        })
    }
    .ok_or_else(|| {
        sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "ARRAY subquery result type is not supported"
        )
    })?;
    Ok(crate::sql::eval::ArrayConstructorType {
        element,
        multidimensional: !domain && matches!(physical, Some(ColType::Array(_))),
    })
}

fn array_subquery_plan(
    select: &Select<'_>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<crate::sql::eval::ArrayConstructorType, SqlError> {
    let empty = crate::sql::eval::NoColumns;
    let type_oid = subquery_expression_type(
        &Expr::Subquery(select),
        storage,
        txid,
        arena,
        outer.unwrap_or(&empty),
    )?
    .ok_or_else(|| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "array subquery has no declared column type"
        )
    })?;
    array_element_plan(type_oid, storage, txid)
}

fn catalog_type_witness(
    storage: &Storage,
    txid: u32,
    type_oid: i32,
) -> Result<Datum<'static>, SqlError> {
    crate::sql::exec::catalog_column_type(storage, txid, type_oid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "subquery result type (oid {}) is not supported",
                type_oid
            )
        })
        .and_then(|(ctype, _)| type_witness(ctype))
}

#[allow(clippy::too_many_arguments)]
fn run_scalar_record_subquery<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: Option<&dyn ColumnLookup<'a>>,
    row_arity: usize,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    // The row type the statement bound, when it did.
    bound_witness: Option<Datum<'a>>,
) -> Result<(&'a [Datum<'a>], bool, Datum<'a>), SqlError> {
    let _sublink = super::instrument::enter_sublink(select);
    let witness = match bound_witness {
        Some(witness) => witness,
        None => {
            count_subquery_analysis();
            row_subquery_witness(select, storage, txid, arena, outer)?
        }
    };
    let Datum::Record(witness_fields) = witness else {
        unreachable!("row subquery witness is a record")
    };
    if witness_fields.len() < row_arity {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "subquery has too few columns"
        ));
    }
    if witness_fields.len() > row_arity {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "subquery has too many columns"
        ));
    }
    let mut value = None;
    select_into_rows(
        storage,
        txid,
        select,
        arena,
        params,
        outer,
        sequences,
        &mut |row| {
            if row.len() != row_arity {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "subquery changed its projected column count"
                ));
            }
            if value.is_some() {
                return Err(second_scalar_row(select));
            }
            let mut fields = [RecordField {
                name: "",
                type_oid: 0,
                type_mod: -1,
                value: Datum::Null,
            }; MAX_PROJ];
            for (column, field_value) in row.iter().copied().enumerate() {
                fields[column] = RecordField {
                    name: witness_fields[column].name,
                    type_oid: witness_fields[column].type_oid,
                    type_mod: witness_fields[column].type_mod,
                    value: crate::sql::exec::detach_routine_datum(field_value, arena)?,
                };
            }
            let fields = arena
                .alloc_slice_copy(&fields[..row_arity])
                .map_err(|_| arena_full())?;
            value = Some(Datum::Record(fields));
            Ok(())
        },
    )?;
    let output = match value {
        Some(value) => arena.alloc_slice_copy(&[value]).map_err(|_| arena_full())?,
        None => &[][..],
    };
    Ok((output, false, witness))
}

#[allow(clippy::too_many_arguments)]
fn run_record_subquery<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: Option<&dyn ColumnLookup<'a>>,
    row_arity: usize,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    // The row type the statement bound, when it did.
    bound_witness: Option<Datum<'a>>,
) -> Result<(&'a [Datum<'a>], bool, Datum<'a>), SqlError> {
    let _sublink = super::instrument::enter_sublink(select);
    let witness = match bound_witness {
        Some(witness) => witness,
        None => {
            count_subquery_analysis();
            row_subquery_witness(select, storage, txid, arena, outer)?
        }
    };
    let Datum::Record(witness_fields) = witness else {
        unreachable!("row subquery witness is a record")
    };
    if witness_fields.len() < row_arity {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "subquery has too few columns"
        ));
    }
    if witness_fields.len() > row_arity {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "subquery has too many columns"
        ));
    }
    let mut output = ArenaList::new(arena);
    select_into_rows(
        storage,
        txid,
        select,
        arena,
        params,
        outer,
        sequences,
        &mut |values| {
            if values.len() != row_arity {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "subquery changed its projected column count"
                ));
            }
            let mut fields = [RecordField {
                name: "",
                type_oid: 0,
                type_mod: -1,
                value: Datum::Null,
            }; MAX_PROJ];
            for (column, value) in values.iter().copied().enumerate() {
                fields[column] = RecordField {
                    name: witness_fields[column].name,
                    type_oid: witness_fields[column].type_oid,
                    type_mod: witness_fields[column].type_mod,
                    value,
                };
            }
            let fields = arena
                .alloc_slice_copy(&fields[..row_arity])
                .map_err(|_| arena_full())?;
            let encoded =
                crate::sql::exec::encode_projected_pub(&[Datum::Record(&*fields)], arena)?;
            let value = crate::sql::exec::decode_projected_col_record(encoded, 0, arena)?;
            output.push(value).map_err(|_| arena_full())?;
            Ok(())
        },
    )?;
    Ok((output.as_slice(), false, witness))
}

#[allow(clippy::too_many_arguments)]
fn run_row_subquery<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    depth: u32,
    outer: Option<&dyn ColumnLookup<'a>>,
    row_arity: usize,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    binding: Option<&SubqueryBinding<'a>>,
) -> Result<(&'a [Datum<'a>], bool, Datum<'a>), SqlError> {
    let _sublink = super::instrument::enter_sublink(select);
    let select = super::pullup::pull_up_subqueries(select, storage, txid, arena, outer)?;
    // A binding describes the query as written; one rewritten for this row
    // is analysed again.
    let binding = binding.filter(|binding| core::ptr::eq(binding.select, select));
    if depth == 0 {
        return Err(sql_err!(
            sqlstate::STATEMENT_TOO_COMPLEX,
            "subqueries nested too deeply"
        ));
    }
    if let Some(tree) = select.set_body {
        let (values, saw_null, witness) = run_set_subquery(
            tree,
            select,
            storage,
            txid,
            arena,
            params,
            row_arity,
            outer,
            sequences,
            Some(2),
        )?;
        if values.len() > 1 {
            return Err(second_scalar_row(select));
        }
        return Ok((values, saw_null, witness));
    }
    run_scalar_record_subquery(
        select,
        storage,
        txid,
        arena,
        params,
        outer,
        row_arity,
        sequences,
        binding.and_then(|binding| binding.row_witness),
    )
}

/// Executes a subquery to a value list: exactly one select item, full
/// WHERE/aggregate support, no grouping/ordering (irrelevant for IN, and a
/// scalar has at most one row). Also returns a type witness for the result
/// column (see [`type_witness`]); scalar callers ignore it.
#[allow(clippy::too_many_arguments)]
fn run_subquery<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    depth: u32,
    outer: Option<&dyn ColumnLookup<'a>>,
    row_arity: usize,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    binding: Option<&SubqueryBinding<'a>>,
    // The most rows the caller reads: a scalar subquery stops at its
    // second row, which is an error.
    wanted: Option<usize>,
) -> Result<(&'a [Datum<'a>], bool, Datum<'a>), SqlError> {
    // A subquery's operators are kept apart from its query's.
    let _sublink = super::instrument::enter_sublink(select);
    let select = super::pullup::pull_up_subqueries(select, storage, txid, arena, outer)?;
    // A binding describes the query as written; one rewritten for this row
    // is analysed again.
    let binding = binding.filter(|binding| core::ptr::eq(binding.select, select));
    if depth == 0 {
        return Err(sql_err!(
            sqlstate::STATEMENT_TOO_COMPLEX,
            "subqueries nested too deeply"
        ));
    }
    if let Some(tree) = select.set_body {
        return run_set_subquery(
            tree, select, storage, txid, arena, params, row_arity, outer, sequences, wanted,
        );
    }
    if row_arity > 1 {
        return run_record_subquery(
            select,
            storage,
            txid,
            arena,
            params,
            outer,
            row_arity,
            sequences,
            binding.and_then(|binding| binding.row_witness),
        );
    }
    if select.items.len() != 1 {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "subquery must return exactly one column"
        ));
    }
    // `SELECT *` is accepted when the source has exactly one column (resolved
    // below); until then a placeholder stands in (a wildcard carries no
    // subqueries or aggregates of its own).
    let wildcard = matches!(&select.items[0], SelectItem::Wildcard(_));
    let table_star = match &select.items[0] {
        SelectItem::TableWildcard(q) => Some(*q),
        _ => None,
    };
    let item: &Expr = match &select.items[0] {
        SelectItem::Expr { expression, .. } => expression,
        SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) | SelectItem::RecordStar(_) => {
            &Expr::Null
        }
    };
    // A window function needs rows materialized before it can be computed, so
    // its body belongs to the row-source executor just as a grouped one does.
    let has_window = super::expr_has_window(item)
        || select
            .order_by
            .iter()
            .any(|key| super::expr_has_window(key.expression));
    // A set-returning function in the subquery's select list expands to many
    // rows, so its body belongs to the row-source executor too (which handles
    // SRF expansion) — just like a grouped or windowed subquery.
    let row_source = match binding {
        Some(binding) => binding.row_source,
        None => {
            has_window
                || super::srf::has_project_set(select.items, storage, txid)
                || needs_row_source(select, storage, txid, arena)?
        }
    };
    if row_source {
        // Grouped/DISTINCT/windowed/SRF subquery: the row-source executor
        // already handles grouping, HAVING, DISTINCT, windows, and SRF
        // expansion; collect its single output column.
        let mut out = ArenaList::new(arena);
        let mut any_null = false;
        let read = |rows: &mut super::RowSink<'_>| {
            select_into_rows(storage, txid, select, arena, params, outer, sequences, rows)
        };
        let wanted = wanted
            .and_then(|wanted| core::num::NonZeroU64::new(wanted as u64))
            .unwrap_or(core::num::NonZeroU64::MAX);
        super::consume_query_rows(wanted, read, &mut |vals| {
            if vals.len() != 1 {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "subquery must return only one column"
                ));
            }
            // Row-source values may borrow a recycling external-run
            // reader. Re-encode the scalar into the statement arena
            // before retaining it in the subquery result.
            let encoded = crate::sql::exec::encode_projected_pub(vals, arena)?;
            out.push(crate::sql::exec::decode_projected_col_record(
                encoded, 0, arena,
            )?)
            .map_err(|_| arena_full())?;
            any_null |= vals[0].is_null();
            Ok(())
        })?;
        let witness = bound_witness(binding, || {
            let own_scope = select
                .from
                .as_ref()
                .and_then(|f| QueryScope::resolve_schema(storage, f, txid, arena, outer).ok());
            spooled_column_witness(
                select,
                storage,
                txid,
                own_scope.as_ref(),
                arena,
                item,
                outer,
            )
        })?;
        return Ok((out.as_slice(), any_null, witness));
    }

    // Inner subqueries first.
    let sample_capacity = select
        .from
        .as_ref()
        .map_or(0, |from| 2 * (from.joins.len() + 1));
    let joins = select.from.as_ref().map_or(&[][..], |from| from.joins);
    let bounds = 4 + select.order_by.len() + joins.len();
    let inner_expressions = arena
        .alloc_slice_with(bounds + sample_capacity, |_| None)
        .map_err(|_| arena_full())?;
    inner_expressions[0] = Some(item);
    inner_expressions[1] = select.where_clause;
    inner_expressions[2] = select.limit;
    inner_expressions[3] = select.offset;
    // A join condition's subquery runs for each pair of rows it compares.
    for (slot, expression) in inner_expressions[4..bounds].iter_mut().zip(
        select
            .order_by
            .iter()
            .map(|order| Some(order.expression))
            .chain(joins.iter().map(|join| join.on)),
    ) {
        *slot = expression;
    }
    if let Some(from) = &select.from {
        collect_table_sample_expressions(from, &mut inner_expressions[bounds..]);
    }
    let inner_subs = prepare_subqueries(
        inner_expressions,
        storage,
        txid,
        arena,
        params,
        depth - 1,
        outer,
        sequences,
    )?;
    let catalog = super::storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        group: None,
        aggs: None,
        subs: Some(&inner_subs),
        subquery_executor: None,
        windows: None,
        catalog: Some(&catalog),
        srf_index: None,
        project_sets: None,
        sequences,
        merge_action: None,
    };

    let Some(from) = &select.from else {
        if wildcard {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "SELECT * with no tables specified is not valid"
            ));
        }
        // OFFSET and LIMIT apply to the one row, and run before it as
        // PostgreSQL's Limit does.
        let offset =
            crate::sql::exec::eval_offset_pub(select.offset, arena, params, &hooks, outer)?;
        let limit = crate::sql::exec::eval_limit_pub(select.limit, arena, params, &hooks, outer)?;
        if offset > 0 || limit == 0 {
            return Ok((
                &[],
                false,
                bound_witness(binding, || {
                    subquery_witness_with_outer(storage, txid, item, None, outer, arena)
                })?,
            ));
        }
        // FROM-less: one row (outer columns still visible if correlated).
        // Aggregates fold over that single virtual row (zero when WHERE is
        // false) and still yield their one output row.
        let aggregate_columns = SubqueryColumns {
            scope: None,
            outer,
            catalog: crate::sql::exec::CatalogCols {
                remote_ctid: false,
                definition: None,
                alias: None,
                output_aliases: &[],
                storage,
                txid,
                arena,
            },
        };
        let mut agg_nodes = ArenaList::new(arena);
        collect_aggs(item, &mut agg_nodes, storage, txid, &aggregate_columns)?;
        if !agg_nodes.is_empty() {
            let Some((ptrs, values)) = fromless_aggregate_hooks(
                select,
                agg_nodes.as_slice(),
                storage,
                txid,
                arena,
                params,
                &Chained {
                    inner: &crate::sql::eval::NoColumns,
                    outer,
                },
                &hooks,
            )?
            else {
                return Ok((
                    &[],
                    false,
                    bound_witness(binding, || {
                        subquery_witness_with_outer(storage, txid, item, None, outer, arena)
                    })?,
                ));
            };
            let agg_hooks = EvalHooks {
                aggs: Some((ptrs, values)),
                ..hooks
            };
            let base = Chained {
                inner: &crate::sql::eval::NoColumns,
                outer,
            };
            let v = eval_full(item, arena, params, &base, &agg_hooks)?;
            let out = arena.alloc_slice_copy(&[v]).map_err(|_| arena_full())?;
            return Ok((
                &*out,
                v.is_null(),
                bound_witness(binding, || {
                    subquery_witness_with_outer(storage, txid, item, None, outer, arena)
                })?,
            ));
        }
        let base = Chained {
            inner: &crate::sql::eval::NoColumns,
            outer,
        };
        // EXPLAIN ANALYZE's nodes: the one-row `Result` and the stages
        // above it, as a FROM-less query run on its own counts them.
        let stages = super::instrument::Stages::current();
        let _stages = stages.start();
        let result = super::instrument::node(super::instrument::Role::Result);
        let _result = result.start();
        if let Some(w) = select.where_clause
            && !where_passes(w, arena, params, &base, &hooks)?
        {
            return Ok((
                &[],
                false,
                bound_witness(binding, || {
                    subquery_witness_with_outer(storage, txid, item, None, outer, arena)
                })?,
            ));
        }
        let v = eval_full(item, arena, params, &base, &hooks)?;
        result.row();
        let out = arena.alloc_slice_copy(&[v]).map_err(|_| arena_full())?;
        return Ok((
            &*out,
            v.is_null(),
            bound_witness(binding, || {
                subquery_witness_with_outer(storage, txid, item, None, outer, arena)
            })?,
        ));
    };
    let scope = QueryScope::resolve_exec_level(
        storage,
        from,
        select.where_clause,
        txid,
        arena,
        params,
        hooks.sequences,
        outer,
        Some(select),
    )?;
    let select = scope.select_after_gate(select, arena)?;

    // `SELECT *` is a single-column subquery only if the source is exactly one
    // column; expand it to that column so the row-value path below applies.
    let item: &Expr = if wildcard {
        if scope.star_columns() != 1 {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "subquery must return only one column"
            ));
        }
        let name = scope.output_name(scope.star_entry(0));
        arena
            .alloc(Expr::Column {
                qualifier: None,
                name,
            })
            .map_err(|_| arena_full())?
    } else if let Some(q) = table_star {
        if scope.qualified_star_columns(q)? != 1 {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "subquery must return only one column"
            ));
        }
        arena
            .alloc(Expr::Column {
                qualifier: Some(q),
                name: scope.output_name(scope.qualified_star_entry(q, 0)?),
            })
            .map_err(|_| arena_full())?
    } else {
        item
    };

    // Aggregate subquery: one row.
    let aggregate_columns = SubqueryColumns {
        scope: Some(&scope),
        outer,
        catalog: crate::sql::exec::CatalogCols {
            remote_ctid: false,
            definition: None,
            alias: None,
            output_aliases: &[],
            storage,
            txid,
            arena,
        },
    };
    let bound_aggregates = binding.and_then(|binding| binding.aggregates);
    let mut agg_nodes = ArenaList::new(arena);
    if bound_aggregates.is_none() {
        collect_aggs(item, &mut agg_nodes, storage, txid, &aggregate_columns)?;
    }
    let agg_nodes = match bound_aggregates {
        Some(bound) => bound.nodes,
        None => agg_nodes.as_slice(),
    };
    if !agg_nodes.is_empty() {
        // The subplan's `Aggregate` returns its one row once per run.
        let aggregate = super::instrument::node(super::instrument::Role::Aggregate);
        let aggregate_loop = aggregate.start();
        let agg_values = fold_aggregates(
            storage,
            &scope,
            from,
            txid,
            select.where_clause,
            agg_nodes,
            arena,
            params,
            &hooks,
            outer,
            bound_aggregates.map(|bound| bound.states()),
        )?;
        let ptrs = arena
            .alloc_slice_with(agg_nodes.len(), |i| agg_nodes[i].0)
            .map_err(|_| arena_full())?;
        let agg_hooks = EvalHooks {
            group: None,
            aggs: Some((&*ptrs, agg_values)),
            subs: hooks.subs,
            subquery_executor: hooks.subquery_executor,
            windows: None,
            catalog: hooks.catalog,
            srf_index: None,
            project_sets: None,
            sequences: hooks.sequences,
            merge_action: hooks.merge_action,
        };
        let schema = ScopeSchema(&scope);
        let base = Chained {
            inner: &schema,
            outer,
        };
        aggregate.row();
        drop(aggregate_loop);
        let v = eval_full(item, arena, params, &base, &agg_hooks)?;
        // OFFSET and LIMIT apply to the aggregate's one row.
        let offset =
            crate::sql::exec::eval_offset_pub(select.offset, arena, params, &hooks, outer)?;
        let limit = crate::sql::exec::eval_limit_pub(select.limit, arena, params, &hooks, outer)?;
        let rows = usize::from(offset == 0 && limit > 0);
        let out = arena
            .alloc_slice_copy(&[v][..rows])
            .map_err(|_| arena_full())?;
        return Ok((
            &*out,
            rows == 1 && v.is_null(),
            bound_witness(binding, || {
                spooled_column_witness(select, storage, txid, Some(&scope), arena, item, outer)
            })?,
        ));
    }

    // Plain scan: collect item values (and ORDER BY keys). Two passes (count
    // then fill), then sort and apply OFFSET/LIMIT so a subquery's own ORDER BY
    // / LIMIT is honored (element order matters for ARRAY(...) and scalar).
    let n_keys = select.order_by.len();
    let mut expressions = [&Expr::Null; MAX_PROJ + 3];
    expressions[0] = item;
    let mut expression_count = 1;
    if let Some(predicate) = select.where_clause {
        expressions[expression_count] = predicate;
        expression_count += 1;
    }
    for order in select.order_by {
        expressions[expression_count] = order.expression;
        expression_count += 1;
    }
    if let Some(limit) = select.limit {
        expressions[expression_count] = limit;
        expression_count += 1;
    }
    if let Some(offset) = select.offset {
        expressions[expression_count] = offset;
        expression_count += 1;
    }
    let pax_columns = pax_column_demand(&scope, from, &expressions[..expression_count]);
    // Without ORDER BY, LIMIT ends the scan once its rows are read, as
    // PostgreSQL's Limit stops pulling from the plan below it, and so do
    // the rows the caller wants.
    let stop_after = if select.order_by.is_empty() && (select.limit.is_some() || wanted.is_some()) {
        let offset =
            crate::sql::exec::eval_offset_pub(select.offset, arena, params, &hooks, outer)?;
        let limit = crate::sql::exec::eval_limit_pub(select.limit, arena, params, &hooks, outer)?;
        Some(offset.saturating_add(limit.min(wanted.map_or(u64::MAX, |wanted| wanted as u64))))
    } else {
        None
    };
    let stages = super::instrument::Stages::current();
    let _limit_loop = stages.limit.start();
    let _sort_loop = (n_keys > 0).then(|| stages.sort.start());
    let mut vals = ArenaList::new(arena);
    let mut keys = ArenaList::new(arena);
    // `LIMIT 0` reads no row.
    if stop_after != Some(0) {
        scan_source_with_pax_columns(
            storage,
            &scope,
            from,
            txid,
            select.where_clause,
            arena,
            params,
            &hooks,
            outer,
            pax_columns,
            &mut |row| {
                let chained_row = Chained { inner: row, outer };
                let value = eval_full(item, arena, params, &chained_row, &hooks)?;
                vals.push(value).map_err(|_| arena_full())?;
                for o in select.order_by.iter() {
                    // A positional `ORDER BY 1` sorts by the single output column.
                    let key = match o.expression {
                        Expr::Int(_) => value,
                        e => eval_full(e, arena, params, &chained_row, &hooks)?,
                    };
                    keys.push(key).map_err(|_| arena_full())?;
                }
                Ok(stop_after.is_none_or(|stop| (vals.len() as u64) < stop))
            },
        )?;
    }

    let count = vals.len();
    let vals = vals.as_slice();
    let keys = keys.as_slice();

    // Stable sort of row indices by the ORDER BY keys.
    let order = arena
        .alloc_slice_with(count, |i| i)
        .map_err(|_| arena_full())?;
    if n_keys > 0 {
        let collations = arena
            .alloc_slice_with(n_keys, |_| crate::sql::ast::Collation::None)
            .map_err(|_| arena_full())?;
        for (collation, o) in collations.iter_mut().zip(select.order_by) {
            // A positional `ORDER BY 1` sorts by the single output column.
            let expression = match o.expression {
                Expr::Int(_) => item,
                e => e,
            };
            *collation = scope.expression_collation(storage, arena, expression)?;
        }
        crate::mem::arena::try_stable_sort_via(
            arena,
            order,
            |&a, &b| {
                cmp_key_rows(
                    storage,
                    txid,
                    collations,
                    &keys[a * n_keys..a * n_keys + n_keys],
                    &keys[b * n_keys..b * n_keys + n_keys],
                    select.order_by,
                )
            },
            |_| arena_full(),
        )?;
    }

    // Apply OFFSET/LIMIT over the ordered rows.
    let offset =
        crate::sql::exec::eval_offset_pub(select.offset, arena, params, &hooks, outer)? as usize;
    let limit = crate::sql::exec::eval_limit_pub(select.limit, arena, params, &hooks, outer)?;
    let start = offset.min(count);
    let n = ((count - start) as u64).min(limit) as usize;
    if n_keys > 0 {
        // The sort returns the rows the limit pulls: those it skips and
        // those it returns.
        stages.sort.rows((start + n) as u64);
        let bound = usize::try_from((offset as u64).saturating_add(limit))
            .ok()
            .filter(|&bound| select.limit.is_some() && count > bound * 2);
        stages.sort.sorted(super::instrument::SortSpace {
            method: if bound.is_some() {
                super::instrument::SortMethod::TopNHeapsort
            } else {
                super::instrument::SortMethod::Quicksort
            },
            bytes: core::mem::size_of_val(vals) + core::mem::size_of_val(keys),
        });
    }
    stages.limit.rows(n as u64);
    let mut saw_null = false;
    let out = arena
        .alloc_slice_with(n, |i| {
            let v = vals[order[start + i]];
            if v.is_null() {
                saw_null = true;
            }
            v
        })
        .map_err(|_| arena_full())?;
    Ok((
        &*out,
        saw_null,
        bound_witness(binding, || {
            spooled_column_witness(select, storage, txid, Some(&scope), arena, item, outer)
        })?,
    ))
}

/// Runs a set-operation query (UNION / INTERSECT / EXCEPT) in subquery position,
/// yielding its single output column as datums. Mirrors [`set_query`]'s type
/// unification and row combining, then decodes the lone column back to datums so
/// scalar / IN callers can consume them. Correlated columns are not visible to a
/// set-operation body (each leaf is materialized independently); an unresolved
/// reference surfaces loudly as a missing-column error from the leaf itself.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit subquery execution context"
)]
fn run_set_subquery<'a>(
    tree: &'a SetTree<'a>,
    outer_select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row_arity: usize,
    outer: Option<&dyn ColumnLookup<'a>>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    wanted: Option<usize>,
) -> Result<(&'a [Datum<'a>], bool, Datum<'a>), SqlError> {
    let _sublink = super::instrument::enter_sublink(outer_select);
    let bound_catalog = super::storage_catalog(storage, arena, txid);
    let bound_queries = super::ProceduralSubqueries { storage, txid };
    let bound_hooks = crate::sql::eval::EvalHooks {
        catalog: Some(&bound_catalog),
        subquery_executor: Some(&bound_queries),
        sequences,
        ..crate::sql::eval::NO_HOOKS
    };

    // Without ORDER BY the branches stream, and stop once `wanted` rows
    // came out, as PostgreSQL's `Append` does under the subplan; OFFSET
    // and LIMIT apply as the rows arrive.
    let (rows, target, n_cols, window) = if outer_select.order_by.is_empty() {
        let (target, collations) =
            super::setops::set_body_columns(storage, txid, tree, arena, outer)?;
        if target.len() != row_arity {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "subquery must return only one column"
            ));
        }
        let mut rows = ArenaList::new_persistent(arena);
        super::setops::stream_set_query(
            storage,
            txid,
            tree,
            (outer_select.limit, outer_select.offset),
            (target, collations),
            arena,
            params,
            sequences,
            outer,
            false,
            &mut |values| {
                let encoded = crate::sql::exec::encode_projected_persistent_pub(values, arena)?;
                rows.push(encoded).map_err(|_| arena_full())?;
                Ok(wanted.is_none_or(|wanted| rows.len() < wanted))
            },
        )?;
        let rows: &'a [&'a [u8]] = rows.into_mut_slice().map_err(|_| arena_full())?;
        (rows, target, target.len(), Some((0, rows.len())))
    } else {
        // The ORDER BY is checked before any branch runs.
        let order_columns = super::setops::check_set_body_order(
            storage,
            txid,
            tree,
            arena,
            outer,
            outer_select.order_by,
        )?;
        let (rows, target, n_cols) = super::setops::materialize_set_body_tied(
            storage, txid, tree, arena, params, sequences, outer,
        )?;
        // The trailing ORDER BY sorts the combined rows before LIMIT and OFFSET.
        let rows = if let Some(columns) = order_columns {
            let sorted = arena.alloc_slice_copy(rows).map_err(|_| arena_full())?;
            super::setops::sort_set_rows(
                storage,
                txid,
                arena,
                sorted,
                (tree, outer),
                outer_select.order_by,
                &columns[..n_cols],
                None,
                super::instrument::node(super::instrument::Role::Sort),
            )?;
            &*sorted
        } else {
            rows
        };
        (rows, target, n_cols, None)
    };
    if n_cols != row_arity {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "subquery must return only one column"
        ));
    }
    let (start, n) = match window {
        Some(window) => window,
        None => set_window(rows.len(), outer_select, arena, params, &bound_hooks)?,
    };
    if row_arity > 1 {
        return set_record_rows(&rows[start..start + n], &target[..n_cols], arena);
    }
    let mut saw_null = false;
    // The slice is reserved before any element decodes: a record column's
    // structural decode allocates its fields from the same arena, which must
    // not interleave with the slice's own reservation.
    let out = arena
        .alloc_slice_with(n, |_| Datum::Null)
        .map_err(|_| arena_full())?;
    for (i, slot) in out.iter_mut().enumerate() {
        let v = crate::sql::exec::decode_projected_col_record(rows[start + i], 0, arena)?;
        if v.is_null() {
            saw_null = true;
        }
        *slot = v;
    }
    let witness = match target[0] {
        ColType::Composite(slot) => {
            composite_slot_witness(
                storage,
                txid,
                crate::storage::TypeCreation::require(slot)?,
                arena,
            )?
            .0
        }
        ctype => type_witness(ctype)?,
    };
    Ok((&*out, saw_null, witness))
}

/// The row-comparison form of the above: each materialized row becomes a
/// `Datum::Record` of its columns, so `(a, b) IN (SELECT x, y ... UNION ...)`
/// compares against the same record the left-hand `ROW(...)` builds. The
/// branches were already combined and deduplicated column-wise, which is where
/// a record — having no storage type — could not have gone.
fn set_record_rows<'a>(
    rows: &'a [&'a [u8]],
    target: &[ColType],
    arena: &'a Arena,
) -> Result<(&'a [Datum<'a>], bool, Datum<'a>), SqlError> {
    let mut names = [""; MAX_PROJ];
    for (column, name) in names[..target.len()].iter_mut().enumerate() {
        let text = stack_format!(12, "f{}", column + 1);
        *name = arena.alloc_str(text.as_str()).map_err(|_| arena_full())?;
    }
    let record = |values: &mut dyn FnMut(usize) -> Result<Datum<'a>, SqlError>|
     -> Result<Datum<'a>, SqlError> {
        let mut fields = [RecordField {
            name: "",
            type_oid: 0,
            type_mod: -1,
            value: Datum::Null,
        }; MAX_PROJ];
        for (column, field) in fields[..target.len()].iter_mut().enumerate() {
            let value = values(column)?;
            *field = RecordField {
                name: names[column],
                type_oid: target[column].oid(),
                type_mod: -1,
                value,
            };
        }
        let fields = arena.alloc_slice_copy(&fields[..target.len()]).map_err(|_| arena_full())?;
        Ok(Datum::Record(&*fields))
    };
    let out = arena
        .alloc_slice_with(rows.len(), |_| Datum::Null)
        .map_err(|_| arena_full())?;
    for (slot, row) in out.iter_mut().zip(rows) {
        *slot = record(&mut |column| {
            crate::sql::exec::decode_projected_col_record(row, column, arena)
        })?;
    }
    // The witness types the IN operand before any comparison, so it is built
    // from the column types rather than from a row that may not exist.
    let witness = record(&mut |column| type_witness(target[column]))?;
    // A record itself is never null here; a null *field* makes an individual
    // membership comparison unknown, which `membership_eq` decides.
    Ok((&*out, false, witness))
}

/// The `OFFSET` / `LIMIT` trailing a set operation, as a `(start, count)`
/// window over the materialized rows.
fn set_window<'a>(
    total: usize,
    outer_select: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(usize, usize), SqlError> {
    let offset =
        crate::sql::exec::eval_offset_pub(outer_select.offset, arena, params, hooks, None)?;
    let limit = crate::sql::exec::eval_limit_pub(outer_select.limit, arena, params, hooks, None)?;
    let start = (offset as usize).min(total);
    Ok((start, ((total - start) as u64).min(limit) as usize))
}

/// Serialize the already-typed value without rechecking domain constraints.
fn normalize_array_subquery_element<'a>(
    value: Datum<'a>,
    element: crate::sql::types::ArrElem,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if value.is_null() {
        return Ok(value);
    }
    match element.to_coltype() {
        ColType::Composite(identity) => crate::sql::exec::coerce_user_type_array_element(
            value,
            crate::sql::types::ArrElem::Composite(identity),
            crate::sql::eval::DomainCoercion::Input,
            storage,
            txid,
            arena,
            None,
        ),
        _ => crate::sql::eval::cast_to(value, element.to_coltype(), arena),
    }
}

/// Declarations fix the element type and whether arrays add a dimension, even
/// when the subquery produces no rows or only null values.
fn build_array_scalar<'a>(
    values: &[Datum<'a>],
    plan: crate::sql::eval::ArrayConstructorType,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if plan.multidimensional {
        if values.is_empty() {
            return Ok(Datum::Array {
                element: plan.element,
                raw: crate::sql::array::EMPTY,
            });
        }
        return crate::sql::array::stack(values, arena);
    }
    let element = plan.element;
    let buffer = arena
        .alloc_slice_with(values.len(), |i| values[i])
        .map_err(|_| arena_full())?;
    for v in buffer.iter_mut() {
        if !v.is_null() {
            *v = normalize_array_subquery_element(*v, element, storage, txid, arena)?;
        }
    }
    Ok(Datum::Array {
        element,
        raw: crate::sql::array::build(buffer, arena)?,
    })
}

/// Order helpers exported for update/delete WHERE-subquery support.
pub fn subquery_hooks<'h, 'a: 'h>(
    exprs: &[Option<&'a Expr<'a>>],
    storage: &'h Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<SubqueryValues<'h, 'a>, SqlError> {
    subquery_hooks_with_outer(exprs, storage, txid, arena, params, None, sequences)
}

/// [`subquery_hooks`] for the expressions of a data change's action on a
/// row (`ON CONFLICT DO UPDATE`): each subquery runs when first read, as of
/// `command`, so it does not see the rows the statement wrote before.
pub(crate) fn data_change_subquery_hooks<'a>(
    exprs: &[Option<&'a Expr<'a>>],
    storage: &Storage,
    txid: u32,
    command: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<SubqueryValues<'a, 'a>, SqlError> {
    let mut nodes = ArenaList::new(arena);
    for expression in exprs.iter().flatten() {
        collect_subqueries(expression, &mut nodes)?;
    }
    let borrowed = eval_subquery_nodes(
        nodes.as_slice(),
        storage,
        txid,
        arena,
        params,
        SUBQUERY_DEPTH,
        None,
        super::super::eval::StatementScope::default(),
        sequences,
        SubqueryTiming::FirstRead {
            uncorrelated: false,
            runs: DeferredRuns::DataChange { command },
        },
        &[],
        None,
    )?;
    detach_subquery_values(borrowed, arena)
}

/// [`subquery_hooks`] for a data change's expressions: a subquery that reads
/// no column of the target row runs once, when first read; a correlated one
/// runs for each row that reaches it through the evaluator's subquery
/// executor ([`DmlSubqueries`]). Both read as of `command`, so a subquery
/// first run after the statement wrote rows does not see them.
#[expect(
    clippy::too_many_arguments,
    reason = "a data change's subqueries are prepared against its command and row"
)]
pub(crate) fn uncorrelated_subquery_hooks<'h, 'a: 'h>(
    exprs: &[Option<&'a Expr<'a>>],
    storage: &Storage,
    txid: u32,
    runs: DeferredRuns<'h>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: Option<&'h dyn ColumnLookup<'a>>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<SubqueryValues<'h, 'a>, SqlError> {
    let mut nodes = ArenaList::new(arena);
    for expression in exprs.iter().flatten() {
        collect_subqueries(expression, &mut nodes)?;
    }
    let mut uncorrelated = ArenaList::new(arena);
    for &node in nodes.as_slice() {
        if !subquery_node_correlated(node, storage, txid, arena)? {
            uncorrelated.push(node).map_err(|_| arena_full())?;
        }
    }
    let borrowed = eval_subquery_nodes(
        uncorrelated.as_slice(),
        storage,
        txid,
        arena,
        params,
        SUBQUERY_DEPTH,
        outer,
        outer
            .map(|outer| outer.statement_subqueries())
            .unwrap_or_default(),
        sequences,
        SubqueryTiming::FirstRead {
            uncorrelated: true,
            runs,
        },
        &[],
        None,
    )?;
    detach_subquery_values(borrowed, arena)
}

pub(crate) fn subquery_hooks_outer<'h, 'a: 'h>(
    exprs: &[Option<&'a Expr<'a>>],
    storage: &'h Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: &'h dyn ColumnLookup<'a>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<SubqueryValues<'h, 'a>, SqlError> {
    subquery_hooks_with_outer(exprs, storage, txid, arena, params, Some(outer), sequences)
}

/// [`subquery_hooks_outer`] for an expression of a statement that keeps
/// `statement`'s slots for its uncorrelated subqueries: each one reads its
/// slot, run once when first read.
#[allow(clippy::too_many_arguments)]
pub(crate) fn subquery_hooks_in_statement<'h, 'a: 'h>(
    exprs: &[Option<&'a Expr<'a>>],
    storage: &'h Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: &'h dyn ColumnLookup<'a>,
    statement: super::super::eval::StatementScope<'h, 'a>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<SubqueryValues<'h, 'a>, SqlError> {
    if statement.is_empty() {
        return subquery_hooks_outer(exprs, storage, txid, arena, params, outer, sequences);
    }
    let mut nodes = ArenaList::new(arena);
    for expression in exprs.iter().flatten() {
        collect_subqueries(expression, &mut nodes)?;
    }
    let borrowed = eval_subquery_nodes(
        nodes.as_slice(),
        storage,
        txid,
        arena,
        params,
        SUBQUERY_DEPTH,
        Some(outer),
        statement,
        sequences,
        SubqueryTiming::FirstRead {
            uncorrelated: false,
            runs: DeferredRuns::Query(storage),
        },
        &[],
        None,
    )?;
    detach_subquery_values(borrowed, arena)
}

pub(crate) fn subquery_hooks_with_outer<'h, 'a: 'h>(
    exprs: &[Option<&'a Expr<'a>>],
    storage: &'h Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: Option<&'h dyn ColumnLookup<'a>>,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<SubqueryValues<'h, 'a>, SqlError> {
    let borrowed = prepare_subqueries(
        exprs,
        storage,
        txid,
        arena,
        params,
        SUBQUERY_DEPTH,
        outer,
        sequences,
    )?;
    detach_subquery_values(borrowed, arena)
}

pub(super) fn detach_subquery_values<'h, 'a: 'h>(
    borrowed: SubqueryValues<'h, 'a>,
    arena: &'a Arena,
) -> Result<SubqueryValues<'h, 'a>, SqlError> {
    let scalars = arena
        .alloc_slice_with(borrowed.scalars.len(), |_| {
            (core::ptr::null(), Datum::Null, Datum::Null)
        })
        .map_err(|_| arena_full())?;
    for (index, (node, value, witness)) in borrowed.scalars.iter().enumerate() {
        scalars[index] = (
            (*node).cast(),
            detach_subquery_datum(*value, arena)?,
            detach_subquery_datum(*witness, arena)?,
        );
    }
    let lists: &mut [SubqueryList<'a>] = arena
        .alloc_slice_with(borrowed.lists.len(), |_| empty_subquery_list())
        .map_err(|_| arena_full())?;
    for (index, list) in borrowed.lists.iter().enumerate() {
        let detached_values = arena
            .alloc_slice_with(list.values.len(), |_| Datum::Null)
            .map_err(|_| arena_full())?;
        for (value_index, value) in list.values.iter().enumerate() {
            detached_values[value_index] = detach_subquery_datum(*value, arena)?;
        }
        let collations = arena
            .alloc_slice_copy(list.collations)
            .map_err(|_| arena_full())?;
        lists[index] = SubqueryList {
            node: list.node,
            values: &*detached_values,
            probe: list.probe,
            saw_null: list.saw_null,
            witness: detach_subquery_datum(list.witness, arena)?,
            column_types: &*arena
                .alloc_slice_copy(list.column_types)
                .map_err(|_| arena_full())?,
            collations: &*collations,
        };
    }
    Ok(SubqueryValues {
        scalars: &*scalars,
        lists: &*lists,
        deferred: borrowed.deferred,
        statement: borrowed.statement,
        bindings: borrowed.bindings,
        correlated: borrowed.correlated,
    })
}

/// Runs a data-modifying statement's subqueries as of its command, so one
/// first run after the statement has written rows does not see them.
#[derive(Clone, Copy)]
pub(crate) struct DmlSubqueries<'s> {
    storage: &'s Storage,
    txid: u32,
    command: u32,
}

impl<'s> DmlSubqueries<'s> {
    pub(crate) fn new(storage: &'s Storage, txid: u32, command: u32) -> Self {
        Self {
            storage,
            txid,
            command,
        }
    }
}

impl super::super::eval::SubqueryExecution for DmlSubqueries<'_> {
    fn evaluate<'a>(
        &self,
        expression: &Expr<'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        outer: &dyn ColumnLookup<'a>,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<super::super::eval::SubqueryResult<'a>, SqlError> {
        let _snapshot = self.storage.dml_expression_snapshot(self.command);
        ProceduralSubqueries {
            storage: self.storage,
            txid: self.txid,
        }
        .evaluate(expression, arena, params, outer, sequences)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ProceduralSubqueries<'s> {
    pub storage: &'s Storage,
    pub txid: u32,
}

impl super::super::eval::SubqueryExecution for ProceduralSubqueries<'_> {
    fn evaluate<'a>(
        &self,
        expression: &Expr<'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        outer: &dyn ColumnLookup<'a>,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<super::super::eval::SubqueryResult<'a>, SqlError> {
        let borrowed = eval_subquery_nodes(
            &[expression],
            self.storage,
            self.txid,
            arena,
            params,
            SUBQUERY_DEPTH,
            Some(outer),
            outer.statement_subqueries(),
            sequences,
            SubqueryTiming::Now,
            &[],
            None,
        )?;
        let values = detach_subquery_values(borrowed, arena)?;
        match (values.scalars, values.lists) {
            ([(_, value, witness)], []) => Ok(super::super::eval::SubqueryResult::Scalar {
                value: *value,
                witness: *witness,
            }),
            ([], [list]) => Ok(super::super::eval::SubqueryResult::List(*list)),
            _ => Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "one subquery produced an invalid result shape"
            )),
        }
    }

    fn evaluate_scanned_list<'a>(
        &self,
        expression: &Expr<'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        outer: &dyn ColumnLookup<'a>,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
        scanned: crate::sql::eval::ScannedList<'_>,
        visit: &mut crate::sql::eval::ListVisitor<'_, 'a>,
    ) -> Result<Option<SubqueryList<'a>>, SqlError> {
        let Expr::QuantifiedSubquery {
            operand, select, ..
        } = expression
        else {
            return Ok(None);
        };
        let (storage, txid) = (self.storage, self.txid);
        let mode = match scanned.cache.get().scanned_rows {
            ScannedRows::Rescan => ListRead::Rescan,
            ScannedRows::Retained(_) => ListRead::Inline,
            ScannedRows::External(_) => ListRead::External,
            ScannedRows::Sorted(_) => ListRead::Sorted,
            ScannedRows::Unread => match list_read(select, storage, txid) {
                Some(mode) => mode,
                None => return Ok(None),
            },
        };
        if matches!(mode, ListRead::Rescan) {
            let mut cached = scanned.cache.get();
            cached.scanned_rows = ScannedRows::Rescan;
            scanned.cache.set(cached);
            let result = eval_subquery_nodes(
                &[expression],
                storage,
                txid,
                arena,
                params,
                SUBQUERY_DEPTH,
                Some(outer),
                outer.statement_subqueries(),
                sequences,
                SubqueryTiming::Now,
                &[],
                Some(visit),
            )?;
            return Ok(result.lists.first().copied());
        }
        let arity = sublink_arity(operand, select)?;
        let row_witness = (arity > 1)
            .then(|| row_subquery_witness(select, storage, txid, arena, Some(outer)))
            .transpose()?;
        let witness = match row_witness {
            Some(witness) => witness,
            None => {
                let scope = select
                    .from
                    .as_ref()
                    .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, Some(outer)))
                    .transpose()?;
                let item = match select.items.first() {
                    Some(SelectItem::Expr { expression, .. }) => expression,
                    _ => &Expr::Null,
                };
                spooled_column_witness(
                    select,
                    storage,
                    txid,
                    scope.as_ref(),
                    arena,
                    item,
                    Some(outer),
                )?
            }
        };
        let description = SubqueryList {
            node: (expression as *const Expr).cast(),
            witness,
            column_types: list_column_types(
                select,
                row_witness,
                storage,
                txid,
                arena,
                Some(outer),
            )?,
            collations: subquery_collations(select, storage, txid, arena, Some(outer))?,
            ..empty_subquery_list()
        };
        let read = super::DeferredCteRead {
            storage,
            txid,
            params,
            sequences,
            outer: None,
        };
        let material = super::instrument::node(super::instrument::Role::SublinkMaterialize);
        let mut material_run = None;
        let mut compare = |bytes: &[u8]| {
            material_run.get_or_insert_with(|| material.start());
            material.row();
            compare_list_row(bytes, arena, description, visit)
        };
        let ran = match mode {
            ListRead::Inline => scan_materialized_list(scanned, arena, read, &mut compare)?,
            ListRead::External => scan_external_list(scanned, arena, read, &mut compare)?,
            ListRead::Sorted => scan_sorted_list(scanned, arena, read, &mut compare)?,
            ListRead::Rescan => unreachable!("rescans use the row callback directly"),
        };
        if ran && material_run.is_none() {
            let _empty = material.start();
        }
        Ok(ran.then_some(description))
    }
}

enum ListRead {
    Rescan,
    Inline,
    External,
    Sorted,
}

fn list_read(select: &Select<'_>, storage: &Storage, txid: u32) -> Option<ListRead> {
    if direct_function_scan(select, storage, txid) {
        return Some(ListRead::Rescan);
    }
    let sources = local_list_sources(select, storage, txid);
    let reads_saved_rows = if super::setops::unordered_values_body(select).is_some() {
        false
    } else if let Some(reads_saved_rows) = sources {
        reads_saved_rows
    } else {
        append_list_scan(select, storage, txid)?
    };
    Some(if !crate::sql::guc::planner_methods().material {
        if sources.is_some() && (!select.order_by.is_empty() || !select.distinct_on.is_empty()) {
            ListRead::Sorted
        } else {
            ListRead::Rescan
        }
    } else if reads_saved_rows && storage.spill_attached() {
        ListRead::External
    } else {
        ListRead::Inline
    })
}

/// Whether any of this leaf's local sources can read from object storage.
/// The retained join planner checks the join's operators when opening it.
fn local_list_sources(select: &Select<'_>, storage: &Storage, txid: u32) -> Option<bool> {
    if !simple_list_leaf(select, storage, txid) {
        return None;
    }
    let from = select.from.as_ref()?;
    let mut reads_saved_rows = false;
    for source in core::iter::once(&from.base).chain(from.joins.iter().map(|join| &join.table)) {
        if source.cte.is_some() || source.sample.is_some() {
            return None;
        }
        if source.subquery.is_some() || source.is_function_source() {
            if from.joins.is_empty() {
                return None;
            }
            // The retained planner admits literal, function and eligible
            // lateral inputs. A lateral reader can itself read saved rows.
            reads_saved_rows |= source.lateral && storage.spill_attached();
            continue;
        }
        let crate::storage::ResolvedRelation::Table(table) =
            storage.resolve_relation(source.schema, source.table, txid)?
        else {
            return None;
        };
        if storage.table_def(table, txid).kind != crate::storage::TableKind::Local {
            return None;
        }
        reads_saved_rows |= storage.spill_generation_count(table) > 0;
    }
    Some(reads_saved_rows)
}

pub(super) fn table_list_scan(select: &Select<'_>, storage: &Storage, txid: u32) -> Option<usize> {
    if !simple_list_leaf(select, storage, txid) {
        return None;
    }
    let from = select.from.as_ref()?;
    let base = &from.base;
    if !from.joins.is_empty()
        || base.cte.is_some()
        || base.subquery.is_some()
        || base.is_function_source()
        || base.sample.is_some()
    {
        return None;
    }
    match storage.resolve_relation(base.schema, base.table, txid)? {
        crate::storage::ResolvedRelation::Table(slot)
            if storage.table_def(slot, txid).kind == crate::storage::TableKind::Local =>
        {
            Some(slot)
        }
        _ => None,
    }
}

fn simple_list_leaf(select: &Select<'_>, storage: &Storage, txid: u32) -> bool {
    !select.with_ties
        && super::source_is_simple_subquery(
            &Select {
                limit: None,
                offset: None,
                order_by: &[],
                distinct: select.distinct && select.distinct_on.is_empty(),
                distinct_on: &[],
                ..*select
            },
            storage,
            txid,
        )
}

/// The branches of an unordered UNION ALL run in order. Admit leaves whose
/// projections can be evaluated when that branch's next row is requested.
fn append_list_scan(select: &Select<'_>, storage: &Storage, txid: u32) -> Option<bool> {
    select.set_body?;
    let mut reads_saved_rows = false;
    let admitted = super::pulled_queries(&SetTree::Select(select), &mut |leaf| {
        if leaf.from.is_none() {
            return leaf.order_by.is_empty()
                && leaf.distinct_on.is_empty()
                && simple_list_leaf(leaf, storage, txid);
        }
        let Some(cold) = local_list_sources(leaf, storage, txid) else {
            return false;
        };
        reads_saved_rows |= cold;
        true
    });
    admitted.then_some(reads_saved_rows)
}

/// A Function Scan with no operator above it that changes its rescan.
fn direct_function_scan(select: &Select<'_>, storage: &Storage, txid: u32) -> bool {
    select
        .from
        .is_some_and(|from| from.joins.is_empty() && from.base.is_function_source())
        && super::source_is_simple_subquery(select, storage, txid)
        && select.where_clause.is_none()
        && super::cte::select_reads_repeatably(
            &Select {
                items: &[],
                ..*select
            },
            storage,
            txid,
        )
}

/// Reads the cached prefix first and fills it only as far as the comparison
/// scans. The query and encoded rows live in the subplan's statement arena.
fn scan_materialized_list<'a>(
    scanned: crate::sql::eval::ScannedList<'a>,
    arena: &'a Arena,
    read: super::DeferredCteRead<'_, 'a>,
    visit: &mut impl FnMut(&[u8]) -> Result<bool, SqlError>,
) -> Result<bool, SqlError> {
    let owner = scanned.owner;
    let store = match scanned.cache.get().scanned_rows {
        ScannedRows::Retained(address) => super::DeferredCteStoreRef(address as *mut _),
        ScannedRows::Rescan | ScannedRows::External(_) | ScannedRows::Sorted(_) => {
            unreachable!("an inline store must use its recorded read mode")
        }
        ScannedRows::Unread => {
            let select = original_list_select(scanned);
            let run = if let Some(rows) = super::setops::ValuesRows::open(
                select,
                read.storage,
                read.txid,
                arena,
                owner,
                None,
            )? {
                super::DeferredRun::values(rows, owner)?
            } else {
                let Some(producer) = open_list_producer(
                    select,
                    arena,
                    owner,
                    read,
                    super::ProducerMemory::Statement,
                )?
                else {
                    return Ok(false);
                };
                super::DeferredRun::Pulled(producer)
            };
            let store = super::DeferredCteStoreRef::new(owner, run, None)?;
            let mut cached = scanned.cache.get();
            cached.scanned_rows = ScannedRows::Retained(store.0 as usize);
            scanned.cache.set(cached);
            store
        }
    };
    let mut index = 0;
    let resident = store.rows().len();
    let material = super::instrument::node(super::instrument::Role::SublinkMaterialize);
    material.store_opened();
    while let Some(bytes) = super::pulled_stored_row(
        store,
        index,
        arena,
        owner,
        read,
        "quantified subquery",
        crate::storage::CursorScratch::Statement,
    )? {
        if material.measured() && index >= resident {
            material.store_row(Some(super::postgres_memory::projected_tuple_len(
                None, bytes, None,
            )));
        }
        if !visit(bytes)? {
            break;
        }
        index += 1;
    }
    Ok(true)
}

fn original_list_select<'a>(scanned: crate::sql::eval::ScannedList<'a>) -> &'a Select<'a> {
    // SAFETY: the slot's original syntax outlives its cache. A rewritten
    // copy that reads this slot is only row-local.
    let original = unsafe { &*scanned.origin.cast::<Expr<'_>>() };
    let Expr::QuantifiedSubquery { select, .. } = original else {
        unreachable!("only a quantified comparison opens this store");
    };
    select
}

fn open_list_producer<'a>(
    select: &'a Select<'a>,
    arena: &'a Arena,
    owner: &'a Arena,
    read: super::DeferredCteRead<'_, 'a>,
    memory: super::ProducerMemory,
) -> Result<Option<*mut super::DeferredProducer<'a>>, SqlError> {
    let wrapper = owner
        .alloc_persistent_slice_with(1, |_| SetTree::Select(select))
        .map_err(|_| arena_full())?;
    super::open_query_producer(&wrapper[0], arena, owner, read, memory)
}

fn scan_external_list<'a>(
    scanned: crate::sql::eval::ScannedList<'a>,
    arena: &'a Arena,
    read: super::DeferredCteRead<'_, 'a>,
    visit: &mut impl FnMut(&[u8]) -> Result<bool, SqlError>,
) -> Result<bool, SqlError> {
    use super::quantified_store::ColdQuantified;
    use core::cell::RefCell;

    let store = match scanned.cache.get().scanned_rows {
        ScannedRows::External(address) => {
            // SAFETY: the cache and its finalized store share one arena.
            unsafe { &*(address as *const RefCell<ColdQuantified<'a>>) }
        }
        ScannedRows::Unread => {
            let Some(producer) = open_list_producer(
                original_list_select(scanned),
                arena,
                scanned.owner,
                read,
                super::ProducerMemory::PlanBuild,
            )?
            else {
                return Ok(false);
            };
            let store = scanned
                .owner
                .alloc_finalized(RefCell::new(ColdQuantified::new(read.storage, producer)?))
                .map_err(|_| arena_full())?;
            let mut cached = scanned.cache.get();
            cached.scanned_rows = ScannedRows::External(core::ptr::from_ref(store) as usize);
            scanned.cache.set(cached);
            store
        }
        ScannedRows::Rescan | ScannedRows::Retained(_) | ScannedRows::Sorted(_) => {
            unreachable!("an external store must use its recorded read mode")
        }
    };
    store
        .try_borrow_mut()
        .map_err(|_| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "quantified subquery was read while producing a row"
            )
        })?
        .scan(arena, read, visit)?;
    Ok(true)
}

/// With Materialize disabled, a sort keeps its input and applies each
/// comparison's projection above it again. A resumed sort fill keeps the
/// input rows already read, and a resumed output probe starts at its first row.
fn scan_sorted_list<'a>(
    scanned: crate::sql::eval::ScannedList<'a>,
    arena: &'a Arena,
    read: super::DeferredCteRead<'_, 'a>,
    visit: &mut impl FnMut(&[u8]) -> Result<bool, SqlError>,
) -> Result<bool, SqlError> {
    use core::cell::RefCell;

    let store = match scanned.cache.get().scanned_rows {
        ScannedRows::Sorted(address) => {
            // SAFETY: the cache and its finalized reader have one arena.
            unsafe { &*(address as *const RefCell<*mut super::DeferredProducer<'a>>) }
        }
        ScannedRows::Unread => {
            let select = original_list_select(scanned);
            let memory = if read.storage.spill_attached()
                && local_list_sources(select, read.storage, read.txid) == Some(true)
            {
                super::ProducerMemory::PlanBuild
            } else {
                super::ProducerMemory::Statement
            };
            let Some(producer) = open_list_producer(select, arena, scanned.owner, read, memory)?
            else {
                return Ok(false);
            };
            let store = scanned
                .owner
                .alloc_finalized(RefCell::new(producer))
                .map_err(|_| arena_full())?;
            let mut cached = scanned.cache.get();
            cached.scanned_rows = ScannedRows::Sorted(core::ptr::from_ref(store) as usize);
            scanned.cache.set(cached);
            store
        }
        ScannedRows::Rescan | ScannedRows::Retained(_) | ScannedRows::External(_) => {
            unreachable!("a sorted comparison must use its recorded read mode")
        }
    };
    let guard = store.try_borrow_mut().map_err(|_| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "quantified sort was read while producing a row"
        )
    })?;
    let address = *guard;
    // SAFETY: the producer was finalized before this RefCell and the borrow
    // keeps another comparison from accessing the same reader.
    let producer = unsafe { &mut *address };
    if !producer.rewind_sorted()? {
        return Ok(false);
    }
    let access = read
        .storage
        .spill_attached()
        .then(|| read.storage.external_run_access())
        .transpose()?;
    let _rereads = access
        .as_ref()
        .map(crate::storage::ExternalRunAccess::rereads);
    while let Some(true) = producer.next_row_with(
        arena,
        read,
        crate::storage::CursorScratch::Statement,
        &mut *visit,
    )? {}
    Ok(true)
}

fn compare_list_row<'a>(
    bytes: &[u8],
    arena: &'a Arena,
    description: SubqueryList<'a>,
    visit: &mut crate::sql::eval::ListVisitor<'_, 'a>,
) -> Result<bool, SqlError> {
    let mark = arena.mark();
    let compared = (|| {
        let bytes = arena.alloc_slice_copy(bytes).map_err(|_| arena_full())?;
        let value = if description.column_types.len() > 1 {
            let Datum::Record(fields) = description.witness else {
                unreachable!("a multi-column subquery has a record witness");
            };
            let values = arena
                .alloc_slice_with(fields.len(), |index| RecordField {
                    name: "",
                    value: Datum::Null,
                    ..fields[index]
                })
                .map_err(|_| arena_full())?;
            for (column, field) in values.iter_mut().enumerate() {
                field.value = crate::sql::exec::decode_projected_col_record(bytes, column, arena)?;
            }
            Datum::Record(values)
        } else {
            crate::sql::exec::decode_projected_col_record(bytes, 0, arena)?
        };
        let values = arena.alloc_slice_copy(&[value]).map_err(|_| arena_full())?;
        visit(SubqueryList {
            values,
            saw_null: value.is_null(),
            ..description
        })
    })();
    // SAFETY: the visitor compared the row before returning. Only the
    // store's encoded rows survive a comparison.
    unsafe { arena.rewind_to(mark) };
    compared
}

/// PL/pgSQL's own error for a second row of an expression written as a
/// query, which its caller reports with the query's text.
pub(crate) const PROCEDURAL_SECOND_ROW: &str =
    "procedural expression query returned more than one row";

/// The columns of `select`, a PL/pgSQL expression written as a query, with
/// `*` counted as the columns of its FROM items and `(record).*` as the
/// record's fields. `source` is the expression's text, where a `*` is
/// reported.
pub(crate) fn procedural_query_columns<'a>(
    select: &'a Select<'a>,
    source: &str,
    storage: &'a Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<usize, SqlError> {
    // The description expands a record's fields as the query does.
    if select
        .items
        .iter()
        .any(|item| matches!(item, SelectItem::RecordStar(_)))
    {
        let mark = arena.mark();
        let mut columns = [super::ColDesc::new("", 0, 0); crate::sql::exec::MAX_PROJ];
        let described = super::describe_select(
            select,
            storage,
            txid,
            arena,
            &mut columns,
            crate::sql::exec::DescriptionTarget::Sql,
            outer,
        );
        // SAFETY: only the count leaves; the description is discarded.
        unsafe { arena.rewind_to(mark) };
        return described;
    }
    let resolved = select
        .from
        .as_ref()
        .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, outer))
        .transpose()?;
    let mut count = 0;
    for item in select.items {
        let scope = || {
            resolved.as_ref().ok_or_else(|| {
                let error = sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "SELECT * with no tables specified is not valid"
                );
                match item {
                    SelectItem::Wildcard(at) => crate::sql::error_position::at_subject(
                        error,
                        at.get()
                            .and_then(|at| source.get(at..at + 1))
                            .unwrap_or(source),
                    ),
                    _ => crate::sql::error_position::at_item(error, item),
                }
            })
        };
        count += match item {
            SelectItem::Expr { .. } => 1,
            SelectItem::Wildcard(_) => scope()?.star_columns(),
            SelectItem::TableWildcard(qualifier) => match &resolved {
                Some(scope) => scope.qualified_star_columns(qualifier),
                None => Err(sql_err!(
                    sqlstate::UNDEFINED_TABLE,
                    "missing FROM-clause entry for table \"{}\"",
                    qualifier
                )),
            }
            .map_err(|error| crate::sql::error_position::at_subject(error, qualifier))?,
            SelectItem::RecordStar(_) => unreachable!("described above"),
        };
    }
    Ok(count)
}

/// The error for a second row of the scalar subquery `select`.
fn second_scalar_row(select: &Select<'_>) -> SqlError {
    if select.written.procedural {
        sql_err!(sqlstate::CARDINALITY_VIOLATION, "{}", PROCEDURAL_SECOND_ROW)
    } else {
        sql_err!(
            sqlstate::CARDINALITY_VIOLATION,
            "more than one row returned by a subquery used as an expression"
        )
    }
}

/// Detaches a subquery result before DML mutates storage. Records retain their
/// typed fields instead of being flattened through the scalar row codec.
fn detach_subquery_datum<'a>(value: Datum<'_>, arena: &'a Arena) -> Result<Datum<'a>, SqlError> {
    crate::sql::exec::detach_routine_datum(value, arena)
}

/// A correlated scalar or `ARRAY` subquery analysed once per statement,
/// before any outer row is read: which executor runs it, its result type
/// witness and, for an aggregate query over FROM items, its aggregate calls
/// with their initialized states. Each outer row reuses these instead of
/// resolving the calls and types again.
#[derive(Clone, Copy)]
pub(crate) struct SubqueryBinding<'a> {
    select: *const Select<'a>,
    /// Grouped, `DISTINCT`, windowed or set-returning: the row-source
    /// executor runs it.
    row_source: bool,
    witness: Datum<'a>,
    aggregates: Option<BoundAggregates<'a>>,
    /// A row subquery's, or a list compared field by field, its row type.
    row_witness: Option<Datum<'a>>,
    /// An `IN`/`ANY`/`ALL` list's comparison collations and column types.
    collations: &'a [Collation],
    column_types: &'a [i32],
}

impl<'a> SubqueryBinding<'a> {
    /// The binding of `select` among `bindings`.
    fn of<'b>(bindings: &'b [Self], select: &Select<'_>) -> Option<&'b Self> {
        bindings.iter().find(|binding| {
            core::ptr::eq(
                binding.select.cast::<()>(),
                (select as *const Select<'_>).cast(),
            )
        })
    }
}

#[derive(Clone, Copy)]
struct BoundAggregates<'a> {
    nodes: &'a [(*const Expr<'a>, &'a Expr<'a>)],
    /// The initialized states, one per node, in the statement arena. A raw
    /// extent keeps the binding covariant like the subquery values holding it
    /// (an aggregate state is invariant in its lifetime).
    states: *const AggState<'static>,
}

impl<'a> BoundAggregates<'a> {
    fn states(&self) -> &'a [AggState<'a>] {
        // SAFETY: `bind_scalar_subquery` allocated `nodes.len()` initialized
        // states in the same statement arena as `nodes`, which lives for 'a;
        // only the lifetime parameter was erased.
        unsafe { core::slice::from_raw_parts(self.states.cast::<AggState<'a>>(), self.nodes.len()) }
    }
}

#[cfg(test)]
thread_local! {
    /// Scalar subquery analyses run, for tests that bound their count.
    static SUBQUERY_ANALYSES: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

fn count_subquery_analysis() {
    #[cfg(test)]
    SUBQUERY_ANALYSES.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
pub(crate) fn subquery_analyses() -> u64 {
    SUBQUERY_ANALYSES.with(core::cell::Cell::get)
}

/// The binding's witness, or one analysed now for a subquery without one.
fn bound_witness<'a>(
    binding: Option<&SubqueryBinding<'a>>,
    analyse: impl FnOnce() -> Result<Datum<'a>, SqlError>,
) -> Result<Datum<'a>, SqlError> {
    match binding {
        Some(binding) => Ok(binding.witness),
        None => {
            count_subquery_analysis();
            analyse()
        }
    }
}

/// Binds the correlated subqueries among `nodes` against
/// `outer`, the declared types of the rows they will read. A subquery this
/// cannot bind ahead of its rows (one whose analysis fails before any row
/// exists) is analysed for each row as before, so its errors still surface
/// only when a row reaches it.
pub(super) fn bind_correlated_subqueries<'a>(
    nodes: &[&'a Expr<'a>],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &dyn ColumnLookup<'a>,
) -> Result<&'a [SubqueryBinding<'a>], SqlError> {
    let mut bindings = ArenaList::new(arena);
    for node in nodes {
        let mark = arena.mark();
        match bind_correlated_subquery(node, storage, txid, arena, outer) {
            Ok(Some(binding)) => bindings.push(binding).map_err(|_| arena_full())?,
            Ok(None) | Err(_) => {
                // SAFETY: nothing allocated by the failed analysis escapes.
                unsafe { arena.rewind_to(mark) };
            }
        }
    }
    Ok(bindings.as_slice())
}

/// Binds the correlated subquery `node` against `outer`, the declared types
/// of the rows it will read, or `None` for one bound for each row instead.
fn bind_correlated_subquery<'a>(
    node: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &dyn ColumnLookup<'a>,
) -> Result<Option<SubqueryBinding<'a>>, SqlError> {
    match node {
        Expr::Subquery(select) | Expr::ArraySubquery(select) => {
            bind_scalar_subquery(select, storage, txid, arena, outer)
        }
        Expr::Exists(select) => bind_exists_subquery(select, storage, txid, arena, outer),
        Expr::RowSubquery { select, .. } => bind_row_subquery(select, storage, txid, arena, outer),
        Expr::InSubquery {
            operand, select, ..
        }
        | Expr::QuantifiedSubquery {
            operand, select, ..
        } => bind_list_subquery(operand, select, storage, txid, arena, outer),
        _ => Ok(None),
    }
}

/// The bytes of a statement's workspace for the bindings of correlated
/// subqueries nested in queries it runs for each row.
const NESTED_BINDING_WORKSPACE_BYTES: usize = 64 << 10;

/// A statement's bindings for the correlated subqueries nested, at any
/// depth, in the queries it runs again for each row (correlated and
/// `LATERAL` subqueries). A nested query prepared for a row binds each of
/// its correlated subqueries once, in a fixed workspace in the statement
/// arena's persistent tail, and every later run of that query reuses the
/// binding, so each is analysed once per statement as at the top level.
#[derive(Clone, Copy)]
pub(crate) struct NestedBindings<'a> {
    // `Cell`s of `'a` data, erased so the scope stays covariant in `'a` like
    // the rest of a query's subquery state; see `entries` and `workspace`.
    entries: *const (),
    len: usize,
    workspace: *const (),
    owner: &'a Arena,
}

#[derive(Clone, Copy)]
struct NestedBinding<'a> {
    node: &'a Expr<'a>,
    state: NestedBindingState<'a>,
}

#[derive(Clone, Copy)]
enum NestedBindingState<'a> {
    Unbound,
    Bound(SubqueryBinding<'a>),
    /// Bound for each row, as a top-level subquery that cannot be bound
    /// ahead of its rows is.
    PerRow,
}

impl<'a> NestedBindings<'a> {
    /// An unbound entry for each of the `correlated` subqueries found in the
    /// statement, kept in `arena`'s persistent tail.
    fn new(correlated: &[&'a Expr<'a>], arena: &'a Arena) -> Result<Option<Self>, SqlError> {
        if correlated.is_empty() {
            return Ok(None);
        }
        let entries = arena
            .alloc_persistent_slice_with(correlated.len(), |index| NestedBinding {
                node: correlated[index],
                state: NestedBindingState::Unbound,
            })
            .map_err(|_| arena_full())?;
        let workspace = arena
            .alloc_persistent_slice_with(1, |_| None::<&'a Arena>)
            .map_err(|_| arena_full())?;
        let entries = core::cell::Cell::from_mut(entries).as_slice_of_cells();
        Ok(Some(Self {
            entries: entries.as_ptr().cast(),
            len: entries.len(),
            workspace: core::cell::Cell::from_mut(&mut workspace[0]) as *const _ as *const (),
            owner: arena,
        }))
    }

    fn entries(&self) -> &'a [core::cell::Cell<NestedBinding<'a>>] {
        // SAFETY: `new` allocated `len` cells in the persistent tail of
        // `owner`, which lives for 'a; only their lifetime was erased.
        unsafe { core::slice::from_raw_parts(self.entries.cast(), self.len) }
    }

    fn workspace_cell(&self) -> &'a core::cell::Cell<Option<&'a Arena>> {
        // SAFETY: as for `entries`.
        unsafe { &*self.workspace.cast() }
    }

    /// The bindings of the correlated subqueries `nodes` of one run of a
    /// nested query whose rows have the declared types `outer`: those bound
    /// by an earlier run, and the others bound now. A subquery the statement
    /// does not hold (one expanded from a view as the query runs) is bound
    /// for this run in `arena`.
    fn bind(
        &self,
        nodes: &[&'a Expr<'a>],
        storage: &Storage,
        txid: u32,
        outer: &dyn ColumnLookup<'a>,
        arena: &'a Arena,
    ) -> Result<&'a [SubqueryBinding<'a>], SqlError> {
        let mut bindings = ArenaList::new(arena);
        for &node in nodes {
            match self.entry(node) {
                Some(entry) => {
                    if let Some(binding) = self.bind_entry(entry, storage, txid, outer)? {
                        bindings.push(binding).map_err(|_| arena_full())?;
                    }
                }
                None => {
                    for &binding in
                        bind_correlated_subqueries(&[node], storage, txid, arena, outer)?
                    {
                        bindings.push(binding).map_err(|_| arena_full())?;
                    }
                }
            }
        }
        Ok(bindings.as_slice())
    }

    /// The bindings of those of `nodes`, subqueries run for one row, that the
    /// statement holds; the others are analysed as they run.
    fn bind_registered(
        &self,
        nodes: &[&Expr<'a>],
        storage: &Storage,
        txid: u32,
        outer: &dyn ColumnLookup<'a>,
        arena: &'a Arena,
    ) -> Result<&'a [SubqueryBinding<'a>], SqlError> {
        let mut bindings = ArenaList::new(arena);
        for &node in nodes {
            if let Some(entry) = self.entry(node)
                && let Some(binding) = self.bind_entry(entry, storage, txid, outer)?
            {
                bindings.push(binding).map_err(|_| arena_full())?;
            }
        }
        Ok(bindings.as_slice())
    }

    /// The entry for `node`: the one made for that very node, or else the one
    /// for the same sublink, which `node` copies after a per-row rewrite.
    fn entry(&self, node: &Expr<'_>) -> Option<&'a core::cell::Cell<NestedBinding<'a>>> {
        let entries = self.entries();
        let address = (node as *const Expr<'_>).cast::<()>();
        entries
            .iter()
            .find(|entry| {
                core::ptr::eq((entry.get().node as *const Expr<'a>).cast::<()>(), address)
            })
            .or_else(|| {
                entries
                    .iter()
                    .find(|entry| super::super::eval::same_sublink(entry.get().node, node))
            })
    }

    /// `entry`'s binding, analysed in the statement's workspace on first use.
    fn bind_entry(
        &self,
        entry: &'a core::cell::Cell<NestedBinding<'a>>,
        storage: &Storage,
        txid: u32,
        outer: &dyn ColumnLookup<'a>,
    ) -> Result<Option<SubqueryBinding<'a>>, SqlError> {
        let node = entry.get().node;
        match entry.get().state {
            NestedBindingState::Bound(binding) => return Ok(Some(binding)),
            NestedBindingState::PerRow => return Ok(None),
            NestedBindingState::Unbound => {}
        }
        let workspace = self.workspace()?;
        let mark = workspace.mark();
        let bound = match bind_correlated_subquery(node, storage, txid, workspace, outer) {
            Ok(bound) => bound,
            Err(error) if error.sqlstate == sqlstate::PROGRAM_LIMIT_EXCEEDED => {
                return Err(nested_binding_workspace_full());
            }
            // Analysed for each row instead, where its error surfaces only
            // when a row reaches it.
            Err(_) => None,
        };
        if bound.is_none() {
            // SAFETY: nothing allocated by the failed analysis escapes; the
            // workspace holds only bindings.
            unsafe { workspace.rewind_to(mark) };
        }
        entry.set(NestedBinding {
            node,
            state: bound.map_or(NestedBindingState::PerRow, NestedBindingState::Bound),
        });
        Ok(bound)
    }

    /// The statement's binding workspace, carved from the arena's persistent
    /// tail when a nested query first binds a subquery.
    fn workspace(&self) -> Result<&'a Arena, SqlError> {
        if let Some(workspace) = self.workspace_cell().get() {
            return Ok(workspace);
        }
        let workspace = self
            .owner
            .persistent_workspace(
                "nested correlated subquery bindings",
                NESTED_BINDING_WORKSPACE_BYTES,
            )
            .map_err(|_| arena_full())?;
        self.workspace_cell().set(Some(workspace));
        Ok(workspace)
    }
}

fn nested_binding_workspace_full() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "correlated subqueries nested in a correlated or LATERAL subquery exceed their {} KiB binding workspace",
        NESTED_BINDING_WORKSPACE_BYTES >> 10
    )
}

/// Binds an `EXISTS` subquery: which executor runs it.
fn bind_exists_subquery<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &dyn ColumnLookup<'a>,
) -> Result<Option<SubqueryBinding<'a>>, SqlError> {
    if select.set_body.is_some()
        || !core::ptr::eq(
            super::pullup::pull_up_subqueries(select, storage, txid, arena, Some(outer))?,
            select,
        )
    {
        return Ok(None);
    }
    count_subquery_analysis();
    Ok(Some(SubqueryBinding {
        select,
        row_source: needs_row_source(select, storage, txid, arena)?,
        witness: Datum::Null,
        aggregates: None,
        row_witness: None,
        collations: &[],
        column_types: &[],
    }))
}

/// Binds a row subquery: its row type.
fn bind_row_subquery<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &dyn ColumnLookup<'a>,
) -> Result<Option<SubqueryBinding<'a>>, SqlError> {
    if select.set_body.is_some()
        || !core::ptr::eq(
            super::pullup::pull_up_subqueries(select, storage, txid, arena, Some(outer))?,
            select,
        )
    {
        return Ok(None);
    }
    count_subquery_analysis();
    let witness = row_subquery_witness(select, storage, txid, arena, Some(outer))?;
    Ok(Some(SubqueryBinding {
        select,
        row_source: false,
        witness,
        aggregates: None,
        row_witness: Some(witness),
        collations: &[],
        column_types: &[],
    }))
}

/// Binds an `IN`/`ANY`/`ALL` subquery: its comparison collations, column
/// types and, compared with a single value, what a scalar subquery binds.
fn bind_list_subquery<'a>(
    operand: &'a Expr<'a>,
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &dyn ColumnLookup<'a>,
) -> Result<Option<SubqueryBinding<'a>>, SqlError> {
    if select.set_body.is_some()
        || !core::ptr::eq(
            super::pullup::pull_up_subqueries(select, storage, txid, arena, Some(outer))?,
            select,
        )
    {
        return Ok(None);
    }
    let arity = sublink_arity(operand, select)?;
    let binding = if arity == 1 {
        match bind_scalar_subquery(select, storage, txid, arena, outer)? {
            Some(binding) => binding,
            None => return Ok(None),
        }
    } else {
        count_subquery_analysis();
        SubqueryBinding {
            select,
            row_source: false,
            witness: Datum::Null,
            aggregates: None,
            row_witness: Some(row_subquery_witness(
                select,
                storage,
                txid,
                arena,
                Some(outer),
            )?),
            collations: &[],
            column_types: &[],
        }
    };
    Ok(Some(SubqueryBinding {
        collations: subquery_collations(select, storage, txid, arena, Some(outer))?,
        column_types: list_column_types(
            select,
            binding.row_witness,
            storage,
            txid,
            arena,
            Some(outer),
        )?,
        ..binding
    }))
}

fn bind_scalar_subquery<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: &dyn ColumnLookup<'a>,
) -> Result<Option<SubqueryBinding<'a>>, SqlError> {
    let item = match select.items {
        [SelectItem::Expr { expression, .. }] => *expression,
        _ => return Ok(None),
    };
    if select.set_body.is_some()
        || !core::ptr::eq(
            super::pullup::pull_up_subqueries(select, storage, txid, arena, Some(outer))?,
            select,
        )
    {
        return Ok(None);
    }
    count_subquery_analysis();
    if super::expr_has_window(item)
        || select
            .order_by
            .iter()
            .any(|key| super::expr_has_window(key.expression))
        || super::srf::has_project_set(select.items, storage, txid)
        || needs_row_source(select, storage, txid, arena)?
    {
        let own_scope = select
            .from
            .as_ref()
            .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, Some(outer)))
            .transpose()?;
        let witness = spooled_column_witness(
            select,
            storage,
            txid,
            own_scope.as_ref(),
            arena,
            item,
            Some(outer),
        )?;
        return Ok(Some(SubqueryBinding {
            select,
            row_source: true,
            witness,
            aggregates: None,
            row_witness: None,
            collations: &[],
            column_types: &[],
        }));
    }
    let Some(from) = &select.from else {
        let witness = subquery_witness_with_outer(storage, txid, item, None, Some(outer), arena)?;
        return Ok(Some(SubqueryBinding {
            select,
            row_source: false,
            witness,
            aggregates: None,
            row_witness: None,
            collations: &[],
            column_types: &[],
        }));
    };
    let scope = QueryScope::resolve_schema(storage, from, txid, arena, Some(outer))?;
    let witness = spooled_column_witness(
        select,
        storage,
        txid,
        Some(&scope),
        arena,
        item,
        Some(outer),
    )?;
    let columns = SubqueryColumns::of_scope(&scope, Some(outer), storage, txid, arena);
    let mut nodes = ArenaList::new(arena);
    collect_aggs(item, &mut nodes, storage, txid, &columns)?;
    let nodes = nodes.as_slice();
    let aggregates = if nodes.is_empty() {
        None
    } else {
        let states = arena
            .alloc_slice_with(nodes.len(), |_| AggState::default())
            .map_err(|_| arena_full())?;
        for (state, (_, node)) in states.iter_mut().zip(nodes) {
            state.init(node, storage, txid, &columns, arena)?;
        }
        Some(BoundAggregates {
            nodes,
            states: states.as_ptr().cast::<AggState<'static>>(),
        })
    };
    Ok(Some(SubqueryBinding {
        select,
        row_source: false,
        witness,
        aggregates,
        row_witness: None,
        collations: &[],
        column_types: &[],
    }))
}
