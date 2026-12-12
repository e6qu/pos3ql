//! A correlated `EXISTS` subquery as PostgreSQL's planner runs it
//! (`make_subplan`): when its condition equates expressions of the
//! enclosing query with expressions of its own rows by hashable equality,
//! the planner also builds the equivalent hashed `ANY` subplan
//! (`convert_EXISTS_to_ANY`) and keeps whichever the costs of the node
//! evaluating it prefer (`fix_alternative_subplan`). The hashed form reads
//! its whole input when first evaluated, the per-row form stops at its
//! first match, which decides which rows a volatile function or a `WITH`
//! query computes.
//!
//! <https://github.com/postgres/postgres/blob/REL_18_6/src/backend/optimizer/plan/subselect.c>

use core::cell::Cell;

use crate::mem::arena::{Arena, ArenaList};
use crate::sql::ast::{BinaryOp, CallKind, Expr, FromClause, Select, SelectItem, SourcePosition};
use crate::sql::eval::{ColumnLookup, SqlError};
use crate::sql::types::ColType;
use crate::storage::Storage;

use super::{CatalogScopeCols, OuterColumnTypes, QueryScope, ScopeTypes, arena_full};

thread_local! {
    /// Set while the planner costs a query level's alternatives: the
    /// levels it plans then keep their `EXISTS` subqueries as written.
    static COSTING: Cell<bool> = const { Cell::new(false) };
}

/// Whether the planner is costing a query level's alternatives.
pub(crate) fn costing() -> bool {
    COSTING.with(Cell::get)
}

/// Runs `cost` with conversions off, as the planner prices a level's
/// alternatives.
pub(crate) fn while_costing<T>(cost: impl FnOnce() -> T) -> T {
    let prior = COSTING.with(|costing| costing.replace(true));
    let result = cost();
    COSTING.with(|costing| costing.set(prior));
    result
}

/// `simplify_EXISTS_query`: the `EXISTS` subquery without what cannot
/// change whether it returns a row (its select list, grouping without
/// aggregates, `DISTINCT`, ordering, windows and a positive constant
/// `LIMIT`), or `None` when it has a part that can.
pub(crate) fn simplified_exists<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<&'a Select<'a>>, SqlError> {
    if select.set_body.is_some()
        || !select.grouping_sets.is_empty()
        || select.having.is_some()
        || select.offset.is_some()
        || !select.locking.is_empty()
        || select.with.iter().any(|cte| cte.dml.is_some())
    {
        return Ok(None);
    }
    match select.limit {
        None | Some(Expr::Null) => {}
        Some(Expr::Int(count)) if *count > 0 => {}
        Some(_) => return Ok(None),
    }
    let expressions = || {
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
    };
    let columns = crate::sql::exec::CatalogCols {
        remote_ctid: false,
        definition: None,
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    for expression in expressions() {
        // An expression whose calls do not resolve here keeps the query.
        if super::expr_has_aggregate(expression, storage, txid, &columns).unwrap_or(true)
            || calls_window(expression)
        {
            return Ok(None);
        }
    }
    if super::has_set_returning_items(select.items, storage, txid) {
        return Ok(None);
    }
    Ok(Some(
        &*arena
            .alloc(Select {
                items: &[],
                distinct: false,
                distinct_on: &[],
                windows: &[],
                group_by: &[],
                order_by: &[],
                limit: None,
                with_ties: false,
                ..*select
            })
            .map_err(|_| arena_full())?,
    ))
}

fn calls_window(expression: &Expr<'_>) -> bool {
    if matches!(expression, Expr::Call { over: Some(_), .. }) {
        return true;
    }
    let mut found = false;
    let _ = super::walk_children(expression, &mut |child| {
        found |= calls_window(child);
        Ok(())
    });
    found
}

/// The query levels an expression of the `EXISTS` subquery reads.
#[derive(Default)]
struct Reads {
    /// A column of the subquery's own FROM items.
    own: bool,
    /// A column or aggregate of the query holding the `EXISTS`.
    enclosing: bool,
    /// A subquery.
    sublink: bool,
    /// A name this analysis does not place.
    unplaced: bool,
}

fn reads<'a>(
    expression: &'a Expr<'a>,
    own: Option<&QueryScope<'a>>,
    enclosing: &QueryScope<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    found: &mut Reads,
) {
    match expression {
        Expr::Column { qualifier, name } => {
            if own.is_some_and(|scope| scope.find_column(*qualifier, name).is_ok()) {
                found.own = true;
            } else if enclosing.find_column(*qualifier, name).is_ok() {
                found.enclosing = true;
            } else if own.is_some_and(|scope| {
                qualifier.is_some_and(|qualifier| scope.source(qualifier).is_ok())
            }) || qualifier.is_some_and(|qualifier| enclosing.source(qualifier).is_ok())
            {
                found.unplaced = true;
            }
        }
        Expr::OuterAggregate { levels_up: 1, .. } => found.enclosing = true,
        Expr::OuterAggregate { .. } | Expr::WholeRow(_) | Expr::SchemaColumn { .. } => {
            found.unplaced = true;
        }
        Expr::Subquery(select)
        | Expr::RowSubquery { select, .. }
        | Expr::ArraySubquery(select)
        | Expr::Exists(select)
        | Expr::InSubquery { select, .. }
        | Expr::QuantifiedSubquery { select, .. } => {
            found.sublink = true;
            // A correlated one could read either level.
            if !matches!(
                super::select_correlated(select, storage, txid, arena),
                Ok(false)
            ) {
                found.unplaced = true;
            }
            if let Expr::InSubquery { operand, .. } | Expr::QuantifiedSubquery { operand, .. } =
                expression
            {
                reads(operand, own, enclosing, storage, txid, arena, found);
            }
        }
        Expr::HashedExists { .. } => found.unplaced = true,
        _ => {
            let _ = super::walk_children(expression, &mut |child| {
                reads(child, own, enclosing, storage, txid, arena, found);
                Ok(())
            });
        }
    }
}

/// `expression` read one level further out: an aggregate of the
/// enclosing query becomes that query's own call.
fn lifted<'a>(expression: &'a Expr<'a>, arena: &'a Arena) -> Result<&'a Expr<'a>, SqlError> {
    crate::sql::ast::rewrite_expression(expression, arena, &mut |node| {
        Ok::<_, Failed>(match node {
            Expr::OuterAggregate { call, levels_up: 1 } => Some(*call),
            _ => None,
        })
    })
    .map_err(|Failed(error)| error)
}

/// `expression` with a query of its own for each subquery it holds: the
/// hashed query plans its subqueries again, as `make_subplan` plans the
/// converted copy, and numbers them after the per-row plan's.
fn fresh_sublinks<'a>(
    expression: &'a Expr<'a>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    fn copy<'a>(select: &'a Select<'a>, arena: &'a Arena) -> Result<&'a Select<'a>, Failed> {
        Ok(&*arena.alloc(*select)?)
    }
    let mut replace = |node: &'a Expr<'a>| -> Result<Option<&'a Expr<'a>>, Failed> {
        let fresh = match *node {
            Expr::Subquery(select) => Expr::Subquery(copy(select, arena)?),
            Expr::Exists(select) => Expr::Exists(copy(select, arena)?),
            Expr::ArraySubquery(select) => Expr::ArraySubquery(copy(select, arena)?),
            Expr::RowSubquery { select, arity } => Expr::RowSubquery {
                select: copy(select, arena)?,
                arity,
            },
            Expr::InSubquery {
                operand,
                select,
                negated,
            } => Expr::InSubquery {
                operand: fresh_sublinks(operand, arena).map_err(Failed)?,
                select: copy(select, arena)?,
                negated,
            },
            Expr::QuantifiedSubquery {
                operand,
                operator,
                all,
                select,
            } => Expr::QuantifiedSubquery {
                operand: fresh_sublinks(operand, arena).map_err(Failed)?,
                operator,
                all,
                select: copy(select, arena)?,
            },
            _ => return Ok(None),
        };
        Ok(Some(&*arena.alloc(fresh)?))
    };
    crate::sql::ast::rewrite_expression(expression, arena, &mut replace)
        .map_err(|Failed(error)| error)
}

/// A rewrite's failure: the arena filled, or the replacement's error.
struct Failed(SqlError);

impl From<crate::mem::arena::ArenaFull> for Failed {
    fn from(_: crate::mem::arena::ArenaFull) -> Self {
        Self(arena_full())
    }
}

/// Which side of an equality PostgreSQL coerces to the other's type to
/// find its operator.
#[derive(Clone, Copy)]
enum Coerced {
    Neither,
    Left(ColType),
    Right(ColType),
}

/// `hash_ok_operator` for `=` between values of `left` and `right`: the
/// operator PostgreSQL resolves can hash, and for a container type its
/// elements can. `None` when it cannot.
fn hashed_equality(left: ColType, right: ColType) -> Option<Coerced> {
    use super::join_exec::key_type_hashable as hashable;
    let unknown = |ctype: ColType| ctype.try_oid() == Some(crate::sql::types::oid::UNKNOWN);
    let (left, right) = match (unknown(left), unknown(right)) {
        (true, false) => (right, right),
        (false, true) => (left, left),
        _ => (left, right),
    };
    match (left, right) {
        (ColType::Array(_), ColType::Array(_))
        | (ColType::Range(_), ColType::Range(_))
        | (ColType::Multirange(_), ColType::Multirange(_)) => {
            (left == right && hashable(left)).then_some(Coerced::Neither)
        }
        (ColType::Enum(_), ColType::Enum(_)) => (left == right).then_some(Coerced::Neither),
        (ColType::Record | ColType::Composite(_), _)
        | (_, ColType::Record | ColType::Composite(_)) => None,
        _ => {
            let (left_oid, right_oid) = (left.try_oid()?, right.try_oid()?);
            // Without an operator of both types, the side whose type
            // implicitly casts to the other's is coerced.
            let (first, second) = if coerces_to(left, right) {
                (
                    (right_oid, right_oid, Coerced::Left(right)),
                    (left_oid, left_oid, Coerced::Right(left)),
                )
            } else {
                (
                    (left_oid, left_oid, Coerced::Right(left)),
                    (right_oid, right_oid, Coerced::Left(right)),
                )
            };
            [(left_oid, right_oid, Coerced::Neither), first, second]
                .into_iter()
                .find_map(|(one, two, coerced)| {
                    crate::sql::catalog::builtin_equality_hashes(one, two)
                        .map(|hashes| (hashes, coerced))
                })
                .and_then(|(hashes, coerced)| hashes.then_some(coerced))
        }
    }
}

/// Whether a value of type `from` implicitly casts to `to` among the
/// numeric and string types, whose casts go toward the more general type
/// (`int4` to `numeric`, `varchar` to `text`).
fn coerces_to(from: ColType, to: ColType) -> bool {
    let rank = |ctype: ColType| match ctype {
        ColType::Int2 => Some(0),
        ColType::Int4 => Some(1),
        ColType::Int8 => Some(2),
        ColType::Numeric => Some(3),
        ColType::Float4 => Some(4),
        ColType::Float8 => Some(5),
        ColType::Varchar | ColType::Bpchar | ColType::Name => Some(10),
        ColType::Text => Some(11),
        _ => None,
    };
    matches!((rank(from), rank(to)), (Some(from), Some(to)) if from < to && (from < 10) == (to < 10))
}

/// `expression` coerced to `target`, as the parser coerces an operator's
/// argument.
fn coerced<'a>(
    expression: &'a Expr<'a>,
    target: ColType,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    Ok(&*arena
        .alloc(Expr::Cast {
            source_position: SourcePosition::UNKNOWN,
            operand: expression,
            type_name: target.internal_name(),
            type_mod: -1,
            binding: crate::sql::ast::CastBinding::Resolve,
            context: crate::sql::ast::CastContext::Implicit,
        })
        .map_err(|_| arena_full())?)
}

/// An `EXISTS` subquery as the hashed `ANY` subplan of its keys.
#[derive(Clone, Copy)]
pub(crate) struct ExistsAny<'a> {
    /// `compared IN (SELECT keys FROM ... WHERE rest)`.
    pub(crate) any: &'a Expr<'a>,
    /// What testing one row of the enclosing query costs
    /// (`cost_qual_eval` of the test expression), in half operators.
    pub(crate) test_cost: f64,
}

/// `convert_EXISTS_to_ANY` of the `EXISTS` subquery `select` read by the
/// query level whose FROM items are `level` (inside the levels `outer`):
/// `compared IN (SELECT keys FROM ... WHERE rest)`, whose query reads no
/// column outside it, or `None` when the subquery has no such form.
pub(crate) fn exists_as_any<'a>(
    select: &'a Select<'a>,
    level: Option<&QueryScope<'a>>,
    outer: Option<&dyn ColumnLookup<'_>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<ExistsAny<'a>>, SqlError> {
    let Some(level) = level else {
        return Ok(None);
    };
    let Some(simplified) = simplified_exists(select, storage, txid, arena)? else {
        return Ok(None);
    };
    let Some(condition) = simplified.where_clause else {
        return Ok(None);
    };
    // The rest of the subquery reads nothing around it.
    let rest = &*arena
        .alloc(Select {
            where_clause: None,
            ..*simplified
        })
        .map_err(|_| arena_full())?;
    if super::select_correlated(rest, storage, txid, arena)?
        || super::expression_contains_volatile(condition, storage, txid, false)
    {
        return Ok(None);
    }
    let outer_types = outer.map(OuterColumnTypes);
    let level_types = ScopeTypes(level);
    let chained = super::Chained {
        inner: &level_types,
        outer: outer_types
            .as_ref()
            .map(|types| types as &dyn ColumnLookup<'_>),
    };
    // A subquery with its own `WITH` list stays as written: its names
    // resolve only once the list is bound.
    if !simplified.with.is_empty() {
        return Ok(None);
    }
    let own = match simplified.from.as_ref() {
        Some(from) => Some(QueryScope::resolve_schema(
            storage,
            from,
            txid,
            arena,
            Some(&chained),
        )?),
        None => None,
    };
    let types_scope = own.as_ref().unwrap_or(level);
    let types_outer: &dyn ColumnLookup<'_> = match own {
        Some(_) => &chained,
        None => match outer_types.as_ref() {
            Some(types) => types,
            None => &crate::sql::eval::NoColumns,
        },
    };
    let columns = CatalogScopeCols {
        scope: types_scope,
        outer: Some(types_outer),
        storage,
        txid,
        arena,
    };
    let type_of = |expression: &Expr<'_>| -> Option<ColType> {
        let (oid, _) = crate::sql::exec::infer_type_res(expression, &columns).ok()?;
        crate::sql::exec::coltype_of_oid(oid)
            .or_else(|| crate::sql::exec::ColTypeResolver::domain_base_type(&columns, oid))
    };
    let mut conjuncts = ArenaList::new(arena);
    flatten_and(condition, &mut conjuncts, arena)?;
    let mut compared = ArenaList::new(arena);
    let mut keys = ArenaList::new(arena);
    let mut rest = None;
    let mut test_cost = 0.0;
    for &conjunct in conjuncts.as_slice() {
        if let Expr::Binary {
            operator: BinaryOp::Eq,
            left,
            right,
            ..
        } = conjunct
            && let (Some(left_type), Some(right_type)) = (type_of(left), type_of(right))
            && let Some(coercion) = hashed_equality(left_type, right_type)
        {
            let place = |side| {
                let mut found = Reads::default();
                reads(side, own.as_ref(), level, storage, txid, arena, &mut found);
                found
            };
            let (left_reads, right_reads) = (place(left), place(right));
            if left_reads.unplaced || right_reads.unplaced {
                return Ok(None);
            }
            // The side reading the enclosing query is compared with the
            // other side's values; `=` commutes.
            let (left, right) = match coercion {
                Coerced::Neither => (*left, *right),
                Coerced::Left(target) => (coerced(left, target, arena)?, *right),
                Coerced::Right(target) => (*left, coerced(right, target, arena)?),
            };
            let pair = if left_reads.enclosing {
                Some((left, left_reads, right))
            } else if right_reads.enclosing {
                Some((right, right_reads, left))
            } else {
                None
            };
            if let Some((outside, outside_reads, inside)) = pair {
                if outside_reads.own || outside_reads.sublink {
                    return Ok(None);
                }
                // The comparison and the outer side, with its coercion; the
                // inner side is the hashed query's output.
                test_cost += super::qual_cost(conjunct, &columns, storage, txid, arena)
                    - super::qual_cost(inside, &columns, storage, txid, arena);
                compared
                    .push(lifted(outside, arena)?)
                    .map_err(|_| arena_full())?;
                keys.push(SelectItem::Expr {
                    expression: fresh_sublinks(inside, arena)?,
                    alias: None,
                })
                .map_err(|_| arena_full())?;
                continue;
            }
        }
        rest = super::and_where(rest, Some(fresh_sublinks(conjunct, arena)?), arena)?;
    }
    if compared.is_empty() {
        return Ok(None);
    }
    let any_select = &*arena
        .alloc(Select {
            items: keys.into_mut_slice().map_err(|_| arena_full())?,
            where_clause: rest,
            ..*simplified
        })
        .map_err(|_| arena_full())?;
    // The hashed query runs once: it reads nothing around it.
    if super::select_correlated(any_select, storage, txid, arena)? {
        return Ok(None);
    }
    let compared = compared.into_mut_slice().map_err(|_| arena_full())?;
    let operand = match compared {
        [single] => *single,
        _ => &*arena
            .alloc(Expr::Call {
                kind: CallKind::SqlSyntax,
                name: "row",
                bound_oid: None,
                bound_strict: None,
                source_position: SourcePosition::UNKNOWN,
                args: compared,
                argument_names: &[],
                variadic: false,
                star: false,
                distinct: false,
                order_by: &[],
                over: None,
                filter: None,
            })
            .map_err(|_| arena_full())?,
    };
    let any = &*arena
        .alloc(Expr::InSubquery {
            operand,
            select: any_select,
            negated: false,
        })
        .map_err(|_| arena_full())?;
    Ok(Some(ExistsAny { any, test_cost }))
}

fn flatten_and<'a>(
    condition: &'a Expr<'a>,
    out: &mut ArenaList<'a, &'a Expr<'a>>,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    match condition {
        Expr::Binary {
            operator: BinaryOp::And,
            left,
            right,
            ..
        } => {
            flatten_and(left, out, arena)?;
            flatten_and(right, out, arena)
        }
        // A row equality compares its fields, each its own conjunct
        // (`make_row_comparison_op`).
        Expr::Binary {
            operator: BinaryOp::Eq,
            left: left @ Expr::Call { args: lefts, .. },
            right: right @ Expr::Call { args: rights, .. },
            source_position,
        } if left.is_row_constructor()
            && right.is_row_constructor()
            && lefts.len() == rights.len() =>
        {
            for (&left, &right) in lefts.iter().zip(rights.iter()) {
                let field = arena
                    .alloc(Expr::Binary {
                        source_position: *source_position,
                        operator: BinaryOp::Eq,
                        left,
                        right,
                    })
                    .map_err(|_| arena_full())?;
                flatten_and(field, out, arena)?;
            }
            Ok(())
        }
        _ => out.push(condition).map_err(|_| arena_full()),
    }
}

/// Calls `visit` with each `EXISTS` of `expression` outside other
/// subqueries.
fn visit_exists<'a>(expression: &'a Expr<'a>, visit: &mut dyn FnMut(&'a Expr<'a>)) {
    match expression {
        Expr::Exists(_) => visit(expression),
        Expr::Subquery(_)
        | Expr::RowSubquery { .. }
        | Expr::ArraySubquery(_)
        | Expr::HashedExists { .. } => {}
        Expr::InSubquery { operand, .. } | Expr::QuantifiedSubquery { operand, .. } => {
            visit_exists(operand, visit);
        }
        _ => {
            let _ = super::walk_children(expression, &mut |child| {
                visit_exists(child, visit);
                Ok(())
            });
        }
    }
}

/// The `EXISTS` subqueries of the query level `select` that the planner
/// may keep as subplans: in the select list, `HAVING`, and the `WHERE` and
/// join `ON` conditions except their top-level `EXISTS` and `NOT EXISTS`
/// conjuncts over plain tables, which `pull_up_sublinks` turns into semi
/// and anti joins and execution runs as joins (a semi join's locked row is
/// rechecked against the row it first matched).
fn level_exists<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    visit: &mut dyn FnMut(&'a Expr<'a>),
) {
    let joined = |exists: &Select<'_>| super::materialize::semi_join_exists(exists, storage, txid);
    let visit_qual_exists = |condition, visit: &mut dyn FnMut(&'a Expr<'a>)| {
        visit_qual_exists(condition, &joined, visit);
    };
    for item in select.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
            visit_exists(expression, visit);
        }
    }
    // A parenthesized join's conditions keep their subqueries as written.
    for join in select.from.iter().flat_map(|from| from.joins.iter()) {
        if let Some(on) = join.on {
            visit_qual_exists(on, visit);
        }
    }
    if let Some(condition) = select.where_clause {
        visit_qual_exists(condition, visit);
    }
    if let Some(having) = select.having {
        visit_exists(having, visit);
    }
}

/// [`visit_exists`] of a join condition, past its top-level `EXISTS` and
/// `NOT EXISTS` conjuncts whose query `joined` holds of.
fn visit_qual_exists<'a>(
    condition: &'a Expr<'a>,
    joined: &dyn Fn(&Select<'_>) -> bool,
    visit: &mut dyn FnMut(&'a Expr<'a>),
) {
    match condition {
        Expr::Binary {
            operator: BinaryOp::And,
            left,
            right,
            ..
        } => {
            visit_qual_exists(left, joined, visit);
            visit_qual_exists(right, joined, visit);
        }
        Expr::Exists(select)
        | Expr::Unary {
            operator: crate::sql::ast::UnaryOp::Not,
            operand: Expr::Exists(select),
            ..
        } if joined(select) => {}
        _ => visit_exists(condition, visit),
    }
}

/// The query level `select` with each `EXISTS` subquery the planner runs
/// as a hashed `ANY` subplan rewritten to that form.
pub(super) fn convert_exists_sublinks<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<&'a Select<'a>, SqlError> {
    if COSTING.with(Cell::get) || select.set_body.is_some() {
        return Ok(select);
    }
    let Some(from) = select.from.as_ref() else {
        return Ok(select);
    };
    let mut found = ArenaList::new(arena);
    let mut full = false;
    level_exists(select, storage, txid, &mut |node| {
        full |= found.push(node).is_err();
    });
    if full {
        return Err(arena_full());
    }
    if found.is_empty() {
        return Ok(select);
    }
    let outer_types = outer.map(OuterColumnTypes);
    let outer_types = outer_types
        .as_ref()
        .map(|types| types as &dyn ColumnLookup<'_>);
    let level = QueryScope::resolve_schema(storage, from, txid, arena, outer_types)?;
    let mut converted = ArenaList::new(arena);
    for &node in found.as_slice() {
        let Expr::Exists(exists) = node else {
            continue;
        };
        if let Some(found) = exists_as_any(exists, Some(&level), outer, storage, txid, arena)? {
            converted
                .push((node, *exists, found.any))
                .map_err(|_| arena_full())?;
        }
    }
    if converted.is_empty() {
        return Ok(select);
    }
    let hashed = crate::sql::explain::hashed_exists(storage, txid, select, outer, arena)?;
    let mut replace = |node: &'a Expr<'a>| -> Result<Option<&'a Expr<'a>>, Failed> {
        let Some(&(_, exists, any)) = converted
            .as_slice()
            .iter()
            .find(|(held, ..)| core::ptr::eq(*held, node))
        else {
            return Ok(None);
        };
        if !hashed.contains(&(core::ptr::from_ref(exists) as usize)) {
            return Ok(None);
        }
        Ok(Some(&*arena.alloc(Expr::HashedExists { exists, any })?))
    };
    rewrite_level(select, arena, &mut replace).map_err(|Failed(error)| error)
}

/// `select` with `replace` applied to its select list and conditions.
fn rewrite_level<'a>(
    select: &'a Select<'a>,
    arena: &'a Arena,
    replace: &mut dyn FnMut(&'a Expr<'a>) -> Result<Option<&'a Expr<'a>>, Failed>,
) -> Result<&'a Select<'a>, Failed> {
    let mut rewrite = |expression: &'a Expr<'a>| {
        crate::sql::ast::rewrite_expression(expression, arena, &mut *replace)
    };
    let mut items = ArenaList::new(arena);
    for item in select.items {
        let item = match *item {
            SelectItem::Expr { expression, alias } => SelectItem::Expr {
                expression: rewrite(expression)?,
                alias,
            },
            SelectItem::RecordStar(expression) => SelectItem::RecordStar(rewrite(expression)?),
            other => other,
        };
        items.push(item).map_err(|_| Failed(arena_full()))?;
    }
    let from = match select.from.as_ref() {
        Some(from) => Some(rewrite_joins(from, arena, &mut rewrite)?),
        None => None,
    };
    let where_clause = select.where_clause.map(&mut rewrite).transpose()?;
    let having = select.having.map(&mut rewrite).transpose()?;
    Ok(&*arena
        .alloc(Select {
            items: items.into_mut_slice().map_err(|_| Failed(arena_full()))?,
            from,
            where_clause,
            having,
            ..*select
        })
        .map_err(|_| Failed(arena_full()))?)
}

fn rewrite_joins<'a>(
    from: &'a FromClause<'a>,
    arena: &'a Arena,
    rewrite: &mut dyn FnMut(&'a Expr<'a>) -> Result<&'a Expr<'a>, Failed>,
) -> Result<FromClause<'a>, Failed> {
    let mut joins = ArenaList::new(arena);
    for join in from.joins {
        let mut join = *join;
        join.on = join.on.map(&mut *rewrite).transpose()?;
        joins.push(join).map_err(|_| Failed(arena_full()))?;
    }
    Ok(FromClause {
        base: from.base,
        joins: joins.into_mut_slice().map_err(|_| Failed(arena_full()))?,
    })
}
