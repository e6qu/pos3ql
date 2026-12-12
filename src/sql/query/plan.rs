//! Qualification planning: what a WHERE clause is rewritten to, in what order
//! its conjuncts run, and which of them can be pushed down.
//!
//! PostgreSQL's observable behaviour here is not only which rows come back but
//! *which errors do*: a qualification's conjuncts run in its cost order, so a
//! cheap filtering conjunct can exclude a row before a costlier one on the same
//! row would have errored. The canonicalization (`A AND FALSE` folded away,
//! common terms factored out of an OR) and the cost model that orders the
//! conjuncts both exist to reproduce that.

use crate::mem::arena::Arena;
use crate::sql::ast::Expr;
use crate::sql::eval::{ColumnLookup, EvalHooks, SqlError, eval_full, sqlstate};
use crate::sql::exec::ColTypeResolver;
use crate::sql::types::Datum;
use crate::sql_err;
use crate::storage::Storage;

use super::{MAX_OPTIMIZED_JOIN_TABLES, QueryScope, ResolvedColumn, arena_full};

/// Top-level qualification terms retained for cost ordering and join
/// pushdown. A full 64-relation equality chain has 63 terms; leave another
/// full chain of headroom for independent filters and BETWEEN expansion.
pub(crate) const MAX_CONJUNCTS: usize = 128;

/// The set of table indices (as a bitmask) an expression references. `None` if
/// it contains a construct not analyzable for pushdown (subquery, aggregate, …).
pub(super) fn expr_tables(expression: &Expr, scope: &QueryScope) -> Option<u64> {
    expr_tables_with(expression, scope, &|_| false)
}

/// [`expr_tables`] where a column the scope does not resolve, a routine
/// parameter, or a subquery that `constant` answers for (a routine
/// variable or parameter, or a subquery whose value is fixed for the
/// statement) reads no table; such an `IN` or `ANY` subquery reads its
/// operand's.
pub(super) fn expr_tables_with(
    expression: &Expr,
    scope: &QueryScope,
    constant: &dyn Fn(&Expr) -> bool,
) -> Option<u64> {
    if scope.n > MAX_OPTIMIZED_JOIN_TABLES {
        return None;
    }
    use Expr::*;
    match expression {
        Null
        | Bool(_)
        | Int(_)
        | Float(_)
        | NumericLit(_)
        | Str(_)
        | BitLit(_)
        | Param(_)
        | BoundLiteral { .. } => Some(0),
        RoutineParam { .. } if constant(expression) => Some(0),
        Subquery(_) | Exists(_) | ArraySubquery(_) | RowSubquery { .. } if constant(expression) => {
            Some(0)
        }
        InSubquery { operand, .. } | QuantifiedSubquery { operand, .. } if constant(expression) => {
            expr_tables_with(operand, scope, constant)
        }
        Column { qualifier, name } => match scope.find_column(*qualifier, name) {
            Err(_) if constant(expression) => Some(0),
            Err(_) => None,
            Ok(resolved) => match resolved {
                ResolvedColumn::Table(t, _) | ResolvedColumn::TableOid(t) => Some(1 << t),
                // Merged USING/NATURAL column: reads every contributing table.
                ResolvedColumn::Merged(m) => {
                    let mc = &scope.merged[m];
                    Some(mc.parts.iter().fold(0u64, |mask, &(t, _)| mask | (1 << t)))
                }
            },
        },
        Unary { operand, .. }
        | IsNull { operand, .. }
        | Cast { operand, .. }
        | Collate { operand, .. } => expr_tables_with(operand, scope, constant),
        Binary { left, right, .. } => Some(
            expr_tables_with(left, scope, constant)? | expr_tables_with(right, scope, constant)?,
        ),
        Like {
            operand, pattern, ..
        }
        | Match {
            operand, pattern, ..
        } => Some(
            expr_tables_with(operand, scope, constant)?
                | expr_tables_with(pattern, scope, constant)?,
        ),
        InList { operand, list, .. } => {
            let mut m = expr_tables_with(operand, scope, constant)?;
            for e in *list {
                m |= expr_tables_with(e, scope, constant)?;
            }
            Some(m)
        }
        Array(elements) => {
            let mut mask = 0;
            for element in *elements {
                mask |= expr_tables_with(element, scope, constant)?;
            }
            Some(mask)
        }
        Subscript { base, index } => Some(
            expr_tables_with(base, scope, constant)? | expr_tables_with(index, scope, constant)?,
        ),
        Slice { base, lower, upper } => Some(
            expr_tables_with(base, scope, constant)?
                | lower.map_or(Some(0), |bound| expr_tables_with(bound, scope, constant))?
                | upper.map_or(Some(0), |bound| expr_tables_with(bound, scope, constant))?,
        ),
        Field { base, .. } | RecordFieldIndex { base, .. } => {
            expr_tables_with(base, scope, constant)
        }
        AnyAll { operand, array, .. } => Some(
            expr_tables_with(operand, scope, constant)? | expr_tables_with(array, scope, constant)?,
        ),
        // A possible aggregate conservatively disables this optimization;
        // typed query analysis alone decides whether a call groups rows.
        Call {
            args, over: None, ..
        } if !expression.is_aggregate() => {
            let mut m = 0;
            for a in *args {
                m |= expr_tables_with(a, scope, constant)?;
            }
            Some(m)
        }
        _ => None,
    }
}

/// A cost-based execution order for a cross-join's tables (an identity order is
/// returned when reordering does not apply). PostgreSQL reorders joins by
/// selectivity; pos3ql's nested loop otherwise follows FROM order, so a table
/// with no predicate binding it to the already-joined tables (e.g. an
/// unconstrained table in the middle of the FROM list) multiplies the
/// intermediate product and turns a k-way join O(N^k). The greedy heuristic
/// picks, at each step, the remaining table that "unlocks" the most WHERE
/// conjuncts (its columns, together with the already-chosen tables, fully bind a
/// conjunct so pushdown can prune there). Predicates carry a bounded
/// selectivity estimate: equality joins and exact filters establish their
/// connected component before broad `IN` lists multiply it. This keeps the
/// plan stable across equivalent FROM permutations without stored statistics,
/// and pushes unconstrained tables last. Results do not change because join
/// order is free for inner/cross joins.
pub(crate) fn join_order<'a>(
    storage: &Storage,
    scope: &QueryScope,
    where_clause: Option<&Expr>,
    arena: &'a Arena,
) -> Result<&'a [usize], SqlError> {
    let order = arena
        .alloc_slice_with(scope.n, |index| index)
        .map_err(|_| arena_full())?;
    fill_join_order(storage, scope, where_clause, order);
    Ok(order)
}

pub(crate) fn fill_join_order(
    storage: &Storage,
    scope: &QueryScope,
    where_clause: Option<&Expr>,
    order: &mut [usize],
) {
    let n = scope.n;
    if !(2..=MAX_OPTIMIZED_JOIN_TABLES).contains(&n) {
        return;
    }
    // Collect analyzable WHERE conjuncts and their static selectivity.
    // Predicate shape distinguishes one equality from a broad list; analyzed
    // table cardinality then breaks ties between otherwise-equivalent choices.
    let mut masks = [0u64; MAX_CONJUNCTS];
    let mut strengths = [0u32; MAX_CONJUNCTS];
    let mut n_masks = 0;
    if let Some(w) = where_clause {
        let mut conjunct: [&Expr; MAX_CONJUNCTS] = [w; MAX_CONJUNCTS];
        let mut nc = 0;
        let conjuncts: &[&Expr] = if flatten_and(w, &mut conjunct, &mut nc) {
            &conjunct[..nc]
        } else {
            core::slice::from_ref(&w)
        };
        for &c in conjuncts {
            if let Some(m) = expr_tables(c, scope)
                && n_masks < MAX_CONJUNCTS
            {
                masks[n_masks] = m;
                strengths[n_masks] = predicate_strength(c);
                n_masks += 1;
            }
        }
    }
    let mut chosen_mask = 0u64;
    for slot in order.iter_mut().take(n) {
        // A table earns the strength of every predicate component it starts or
        // extends, and twice the strength when it completes a multi-table
        // predicate. This makes the second side of a selective equality follow
        // the first instead of postponing the pair until after independent
        // filters have multiplied the outer loop.
        let mut best = usize::MAX;
        let mut best_score = 0u32;
        let mut best_rows = u64::MAX;
        for t in 0..n {
            if chosen_mask & (1 << t) != 0 {
                continue;
            }
            let after = chosen_mask | (1 << t);
            let mut score = 0u32;
            for (&mask, &strength) in masks[..n_masks].iter().zip(&strengths[..n_masks]) {
                if mask & (1 << t) == 0 {
                    continue;
                }
                score = score.saturating_add(strength);
                if mask.count_ones() > 1 && mask & !after == 0 {
                    score = score.saturating_add(strength);
                }
            }
            let base_rows = scope.external_runs[t].map_or_else(
                || {
                    scope.derived[t].map_or_else(
                        || storage.planning_row_estimate(scope.slots[t]),
                        |rows| rows.len() as u64,
                    )
                },
                crate::sql::external::ExternalRun::rows,
            );
            let local_strength = masks[..n_masks]
                .iter()
                .zip(&strengths[..n_masks])
                .filter(|(mask, _)| **mask == 1 << t)
                .fold(0u32, |sum, (_, strength)| sum.saturating_add(*strength));
            let divisor = match local_strength {
                1024.. => 100,
                256..=1023 => 4,
                32..=255 => 3,
                _ => 1,
            };
            let estimated_rows = base_rows.div_ceil(divisor);
            if best == usize::MAX
                || score > best_score
                || (score == best_score && estimated_rows < best_rows)
            {
                best_score = score;
                best_rows = estimated_rows;
                best = t;
            }
        }
        *slot = best;
        chosen_mask |= 1 << best;
    }
}

/// Static selectivity signal used only to order freely-reorderable cross joins.
/// Larger means the predicate is expected to discard more candidates.
fn predicate_strength(expression: &Expr) -> u32 {
    use crate::sql::ast::BinaryOp;

    const EXACT: u32 = 1024;

    fn equality_alternatives(expression: &Expr) -> Option<u32> {
        match expression {
            Expr::Binary {
                operator: BinaryOp::Or,
                left,
                right,
                ..
            } => equality_alternatives(left)?.checked_add(equality_alternatives(right)?),
            Expr::Binary {
                operator: BinaryOp::Eq,
                left,
                right,
                ..
            } if left.is_constant(false) != right.is_constant(false) => Some(1),
            _ => None,
        }
    }

    if let Some(alternatives) = equality_alternatives(expression) {
        return EXACT / alternatives.max(1);
    }
    match expression {
        Expr::Binary {
            operator: BinaryOp::Eq,
            ..
        } => EXACT,
        Expr::InList {
            list,
            negated: false,
            ..
        } if list.iter().all(|item| item.is_constant(false)) => EXACT / (list.len() as u32).max(1),
        Expr::IsNull { .. } => EXACT / 4,
        Expr::Binary {
            operator: BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq,
            ..
        } => EXACT / 16,
        Expr::Like { .. } | Expr::Match { .. } => EXACT / 32,
        _ => 1,
    }
}

/// Evaluates one WHERE conjunct to a filter decision (NULL and FALSE both
/// exclude the row; a non-boolean is a type error).
pub(super) fn conjunct_passes<'a>(
    e: &Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<bool, SqlError> {
    filter_passes(e, "WHERE", arena, params, row, hooks)
}

/// [`conjunct_passes`] for an operand of the `AND` chain `context` names:
/// PostgreSQL rejects a non-boolean operand as an argument of AND, not of
/// the WHERE clause the chain forms.
fn filter_passes<'a>(
    e: &Expr<'a>,
    context: &str,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<bool, SqlError> {
    match crate::sql::eval::boolean_argument(eval_full(e, arena, params, row, hooks)?, context)
        .map_err(|error| crate::sql::error_position::at_expression(error, e))?
    {
        Datum::Bool(true) => Ok(true),
        Datum::Bool(false) | Datum::Null => Ok(false),
        _ => Err(sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "argument of WHERE must be type boolean"
        )),
    }
}

/// Flattens a top-level `AND` chain into `out`, returning the count, or `None`
/// if it would overflow (caller then evaluates the predicate whole).
/// PostgreSQL plans a FULL JOIN only as a merge or hash join: once constant
/// conditions fold away, any condition left must include an equality between
/// an expression of the tables to its left and one of its right table
/// (`right`, a scope index), else its planner reports 0A000.
pub(crate) fn check_full_join_condition(
    on: &Expr<'_>,
    scope: &QueryScope<'_>,
    right: usize,
) -> Result<(), SqlError> {
    // Table masks cover 64 tables; a wider FROM list runs its nested loop.
    if scope.n > MAX_OPTIMIZED_JOIN_TABLES {
        return Ok(());
    }
    let mut buffer = [on; MAX_CONJUNCTS];
    let mut count = 0;
    let conjuncts: &[&Expr] = if flatten_and(on, &mut buffer, &mut count) {
        &buffer[..count]
    } else {
        core::slice::from_ref(&on)
    };
    let right_bit = 1u64 << right;
    let left_mask = right_bit - 1;
    let left_only = |mask: u64| mask != 0 && mask & !left_mask == 0;
    let mut conditions = false;
    let mut mergeable = false;
    for &conjunct in conjuncts {
        if expr_tables(conjunct, scope) == Some(0)
            && conjunct.contains_volatile_function().is_none()
        {
            continue;
        }
        conditions = true;
        if let Expr::Binary {
            operator: crate::sql::ast::BinaryOp::Eq,
            left,
            right: other,
            ..
        } = conjunct
            && let (Some(first), Some(second)) =
                (expr_tables(left, scope), expr_tables(other, scope))
            && (left_only(first) && second == right_bit || left_only(second) && first == right_bit)
        {
            mergeable = true;
        }
    }
    if conditions && !mergeable {
        return Err(crate::sql_err!(
            crate::sql::eval::sqlstate::FEATURE_NOT_SUPPORTED,
            "FULL JOIN is only supported with merge-joinable or hash-joinable join conditions"
        ));
    }
    Ok(())
}

pub(crate) fn flatten_and<'e, 'a>(
    e: &'e Expr<'a>,
    out: &mut [&'e Expr<'a>],
    n: &mut usize,
) -> bool {
    if let Expr::Binary {
        operator: crate::sql::ast::BinaryOp::And,
        left,
        right,
        ..
    } = e
    {
        return flatten_and(left, out, n) && flatten_and(right, out, n);
    }
    if *n == out.len() {
        return false;
    }
    out[*n] = e;
    *n += 1;
    true
}

/// Whether an expression cannot raise a runtime error (so evaluating it early
/// as a WHERE filter is always safe). Conservative: any arithmetic (which can
/// divide by zero or overflow), cast, function call, CASE, or subquery counts
/// as potentially-erroring.
pub(super) fn is_error_safe(e: &Expr) -> bool {
    is_error_safe_with(e, &|_| false)
}

/// [`is_error_safe`] where a subquery `fixed` answers for has a value fixed
/// for the statement (an InitPlan's, or a hashed SubPlan's set): it raises
/// nothing per row, so testing it at a scan only moves its one evaluation
/// to the scan, where PostgreSQL places it.
pub(super) fn is_error_safe_with(e: &Expr, fixed: &dyn Fn(&Expr) -> bool) -> bool {
    use crate::sql::ast::{BinaryOp::*, UnaryOp};
    // A constant subexpression cannot raise a *runtime* error: PostgreSQL folds
    // it at plan time and `check_constant_errors` surfaces any error eagerly
    // there, so by the time a row is filtered it is known good. This lets a
    // constant-false conjunct (e.g. `-2.25 <> -2.25`, whose unary minus would
    // otherwise mark it unsafe) filter the row before an erroring sibling runs.
    if e.is_constant(false) {
        return true;
    }
    match e {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::NumericLit(_)
        | Expr::Str(_)
        | Expr::BoundLiteral { .. }
        | Expr::Column { .. }
        | Expr::Param(_)
        | Expr::DefaultMarker => true,
        Expr::Binary {
            operator,
            left,
            right,
            ..
        } => match operator {
            Add | Sub | Mul | Div | Mod => false,
            _ => is_error_safe_with(left, fixed) && is_error_safe_with(right, fixed),
        },
        Expr::Unary {
            operator, operand, ..
        } => matches!(operator, UnaryOp::Not) && is_error_safe_with(operand, fixed),
        Expr::IsNull { operand, .. } => is_error_safe_with(operand, fixed),
        Expr::InList { operand, list, .. } => {
            is_error_safe_with(operand, fixed) && list.iter().all(|e| is_error_safe_with(e, fixed))
        }
        Expr::Like {
            operand, pattern, ..
        }
        | Expr::Match {
            operand, pattern, ..
        } => is_error_safe_with(operand, fixed) && is_error_safe_with(pattern, fixed),
        Expr::Subquery(_) | Expr::Exists(_) => fixed(e),
        Expr::InSubquery { operand, .. } => fixed(e) && is_error_safe_with(operand, fixed),
        Expr::QuantifiedSubquery {
            operand, operator, ..
        } => {
            fixed(e)
                && !matches!(operator, Add | Sub | Mul | Div | Mod)
                && is_error_safe_with(operand, fixed)
        }
        _ => false,
    }
}

/// Evaluates a WHERE or HAVING predicate against a row — NULL and FALSE both
/// filter it out, a non-boolean is a type error — short-circuiting a top-level
/// AND chain left-to-right. The conjuncts are already in PostgreSQL's cost
/// order — the scan reorders them once via [`reorder_qual`] before iterating
/// rows — so a cheap filtering conjunct runs before a costlier erroring one
/// (and a cheap erroring conjunct before a costlier filtering one),
/// reproducing PostgreSQL's error timing without re-sorting per row.
pub(super) fn where_passes<'e, 'a>(
    predicate: &'e Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<bool, SqlError> {
    let mut conjuncts: [&'e Expr<'a>; MAX_CONJUNCTS] = [predicate; MAX_CONJUNCTS];
    let mut n = 0;
    if !flatten_and(predicate, &mut conjuncts, &mut n) || n <= 1 {
        return conjunct_passes(predicate, arena, params, row, hooks);
    }
    for &c in &conjuncts[..n] {
        if !filter_passes(c, "AND", arena, params, row, hooks)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Reduces NullTests on NOT NULL columns exactly as far as PostgreSQL's
/// planner does (verified against 18 with `EXPLAIN (VERBOSE)`): a top-level
/// conjunct that *is* the bare test folds (`IS NULL` → FALSE, `IS NOT NULL`
/// → TRUE), and a top-level conjunct that is an OR folds to TRUE when any
/// arm of its (recursively flattened) OR spine is an `IS NOT NULL` on such
/// a column — a constant-true arm makes the whole disjunction true. Nothing
/// deeper is rewritten: a test inside a nested AND, or under NOT, stays for
/// execution's left-to-right short circuit, because folding it changes
/// which side effects fire — PostgreSQL keeps `ts IS NULL OR (x/0 = 1 AND
/// id IS NULL)` erroring on the division, and so must we (a fuzzer caught
/// the over-eager rewrite as a missing 22012).
pub(super) fn fold_null<'a>(
    e: &'a Expr<'a>,
    scope: &QueryScope<'a>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    use crate::sql::ast::BinaryOp;

    fn not_null_test<'a>(e: &Expr<'a>, scope: &QueryScope<'a>) -> Option<bool> {
        // Some(negated) when `e` is a NullTest on a provably NOT NULL plain
        // column. A merged USING/NATURAL column can be null even over
        // NOT NULL parts (outer-join null rows) — never a candidate.
        if let Expr::IsNull {
            operand: Expr::Column { qualifier, name },
            negated,
        } = e
            && scope
                .find_column(*qualifier, name)
                .ok()
                .and_then(|entry| match entry {
                    ResolvedColumn::Table(t, c) => {
                        scope.defs.get(t).map(|d| d.columns[c].proven_not_null())
                    }
                    ResolvedColumn::Merged(_) | ResolvedColumn::TableOid(_) => None,
                })
                .unwrap_or(false)
        {
            return Some(*negated);
        }
        None
    }

    fn or_spine_has_true<'a>(e: &Expr<'a>, scope: &QueryScope<'a>) -> bool {
        match e {
            Expr::Binary {
                operator: BinaryOp::Or,
                left,
                right,
                ..
            } => or_spine_has_true(left, scope) || or_spine_has_true(right, scope),
            other => not_null_test(other, scope) == Some(true),
        }
    }

    fn fold_conjunct<'a>(e: &'a Expr<'a>, scope: &QueryScope<'a>) -> Option<bool> {
        if let Some(negated) = not_null_test(e, scope) {
            return Some(negated); // IS NOT NULL → TRUE, IS NULL → FALSE
        }
        if matches!(
            e,
            Expr::Binary {
                operator: BinaryOp::Or,
                ..
            }
        ) && or_spine_has_true(e, scope)
        {
            return Some(true);
        }
        None
    }

    // Walk the top-level AND spine only.
    let mut conjuncts: [&Expr; MAX_CONJUNCTS] = [e; MAX_CONJUNCTS];
    let mut n = 0;
    if !flatten_and(e, &mut conjuncts, &mut n) {
        return Ok(e);
    }
    let mut changed = false;
    let mut kept: [&Expr; MAX_CONJUNCTS] = [e; MAX_CONJUNCTS];
    let mut n_kept = 0;
    for &c in &conjuncts[..n] {
        match fold_conjunct(c, scope) {
            Some(false) => {
                // One constant-false conjunct falsifies the predicate.
                return Ok(&*arena.alloc(Expr::Bool(false)).map_err(|_| arena_full())?);
            }
            Some(true) => changed = true, // dropped
            None => {
                kept[n_kept] = c;
                n_kept += 1;
            }
        }
    }
    if !changed {
        return Ok(e);
    }
    if n_kept == 0 {
        return Ok(&*arena.alloc(Expr::Bool(true)).map_err(|_| arena_full())?);
    }
    let mut acc = kept[0];
    for &c in &kept[1..n_kept] {
        acc = arena
            .alloc(Expr::Binary {
                source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                operator: BinaryOp::And,
                left: acc,
                right: c,
            })
            .map_err(|_| arena_full())?;
    }
    Ok(acc)
}

/// Reorders a WHERE predicate's top-level AND conjuncts by PostgreSQL's
/// `order_qual_clauses` cost (cheapest first, stably), returning a rebuilt
/// left-deep AND. Done once per scan (not per row), so it can afford the
/// type-aware `qual_cost`. Constants and non-AND predicates pass through
/// unchanged.
pub(super) fn reorder_qual<'a>(
    pred: &'a Expr<'a>,
    scope: &QueryScope<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    let columns = super::CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    order_qual(pred, &columns, storage, txid, arena)
}

/// [`reorder_qual`] with the conjuncts' columns typed by `columns`.
pub(crate) fn order_qual<'a>(
    pred: &'a Expr<'a>,
    columns: &dyn ColTypeResolver,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    let mut conjunct: [&Expr; MAX_CONJUNCTS] = [pred; MAX_CONJUNCTS];
    let mut n = 0;
    if !flatten_and(pred, &mut conjunct, &mut n) || n == 0 {
        return Ok(pred);
    }
    if n <= 1 {
        return Ok(conjunct[0]);
    }
    // PostgreSQL routes top-level *equality* conjuncts through its
    // equivalence-class machinery, which re-appends them to the qual list
    // AFTER every other conjunct; only then does `order_qual_clauses` run its
    // stable per-tuple-cost insertion sort (verified against the PostgreSQL 18
    // source and pinned empirically — `(a%a)=a AND (…OR…)` evaluates the OR
    // first on an exact cost tie, while `0 <> (…) AND (…OR…)` keeps written
    // order). The same calibrated cost model drives projection postponement.
    let is_equality = |c: &Expr| -> bool {
        matches!(
            c,
            Expr::Binary {
                operator: crate::sql::ast::BinaryOp::Eq,
                ..
            }
        ) || matches!(c, Expr::InList { list, negated: false, .. } if list.len() == 1)
    };
    let mut order = [0usize; MAX_CONJUNCTS];
    let mut at = 0usize;
    for (i, c) in conjunct[..n].iter().enumerate() {
        if !is_equality(c) {
            order[at] = i;
            at += 1;
        }
    }
    for (i, c) in conjunct[..n].iter().enumerate() {
        if is_equality(c) {
            order[at] = i;
            at += 1;
        }
    }
    let mut cost = [0.0f64; MAX_CONJUNCTS];
    for (i, c) in conjunct[..n].iter().enumerate() {
        // A top-level `IN` or `= ANY` subquery becomes a semi-join, which
        // runs after the relation's own conditions.
        cost[i] = if matches!(
            c,
            Expr::InSubquery { negated: false, .. }
                | Expr::QuantifiedSubquery {
                    operator: crate::sql::ast::BinaryOp::Eq,
                    all: false,
                    ..
                }
        ) {
            1000.0
        } else {
            qual_cost(c, columns, storage, txid, arena)
        };
    }
    for i in 1..n {
        let mut j = i;
        while j > 0 && cost[order[j - 1]] > cost[order[j]] {
            order.swap(j - 1, j);
            j -= 1;
        }
    }
    // Rebuild a left-deep AND in cost order.
    let mut acc = conjunct[order[0]];
    for &i in &order[1..n] {
        acc = arena
            .alloc(Expr::Binary {
                source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                operator: crate::sql::ast::BinaryOp::And,
                left: acc,
                right: conjunct[i],
            })
            .map_err(|_| arena_full())?;
    }
    Ok(acc)
}

/// PostgreSQL's `find_duplicate_ors` canonicalization: AND terms common to
/// every arm of an OR are factored out in front — `(A AND B) OR (A AND C)`
/// becomes `A AND (B OR C)`, and when an arm consists *only* of common terms
/// the whole OR collapses to them (`(A AND B) OR A` ≡ `A`), so the dropped
/// arms' other conjuncts are never evaluated.
pub(super) fn factor_common_or_terms<'a>(
    e: &'a Expr<'a>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    use crate::sql::ast::BinaryOp;
    const MAX_PARTS: usize = 16;
    fn flatten_or<'a>(x: &'a Expr<'a>, out: &mut [&'a Expr<'a>; MAX_PARTS], n: &mut usize) -> bool {
        if let Expr::Binary {
            operator: BinaryOp::Or,
            left,
            right,
            ..
        } = x
        {
            return flatten_or(left, out, n) && flatten_or(right, out, n);
        }
        if *n == MAX_PARTS {
            return false;
        }
        out[*n] = x;
        *n += 1;
        true
    }
    fn and_terms<'a>(x: &'a Expr<'a>, out: &mut [&'a Expr<'a>; MAX_PARTS], n: &mut usize) -> bool {
        if let Expr::Binary {
            operator: BinaryOp::And,
            left,
            right,
            ..
        } = x
        {
            return and_terms(left, out, n) && and_terms(right, out, n);
        }
        if *n == MAX_PARTS {
            return false;
        }
        out[*n] = x;
        *n += 1;
        true
    }
    let dummy = e;
    let mut arms: [&Expr; MAX_PARTS] = [dummy; MAX_PARTS];
    let mut n_arms = 0;
    if !flatten_or(e, &mut arms, &mut n_arms) || n_arms < 2 {
        return Ok(e);
    }
    // Terms of the first arm that appear in every other arm.
    let mut common: [&Expr; MAX_PARTS] = [dummy; MAX_PARTS];
    let mut n_common = 0;
    if !and_terms(arms[0], &mut common, &mut n_common) {
        return Ok(e);
    }
    let mut kept = 0usize;
    'term: for i in 0..n_common {
        for arm in &arms[1..n_arms] {
            let mut terms: [&Expr; MAX_PARTS] = [dummy; MAX_PARTS];
            let mut nt = 0;
            if !and_terms(arm, &mut terms, &mut nt) {
                return Ok(e);
            }
            if !terms[..nt].iter().any(|t| **t == *common[i]) {
                continue 'term;
            }
        }
        common[kept] = common[i];
        kept += 1;
    }
    if kept == 0 {
        return Ok(e);
    }
    // Residue of each arm (its terms minus the common ones). An empty residue
    // means that arm is implied by the common terms: the OR collapses.
    let mut residues: [&Expr; MAX_PARTS] = [dummy; MAX_PARTS];
    let mut n_res = 0;
    for arm in &arms[..n_arms] {
        let mut terms: [&Expr; MAX_PARTS] = [dummy; MAX_PARTS];
        let mut nt = 0;
        let _ = and_terms(arm, &mut terms, &mut nt);
        let mut residue: Option<&Expr> = None;
        for &t in &terms[..nt] {
            if common[..kept].iter().any(|c| **c == *t) {
                continue;
            }
            residue = Some(match residue {
                None => t,
                Some(acc) => arena
                    .alloc(Expr::Binary {
                        source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                        operator: BinaryOp::And,
                        left: acc,
                        right: t,
                    })
                    .map_err(|_| arena_full())?,
            });
        }
        match residue {
            None => {
                // This arm is exactly the common terms: OR collapses to them.
                let mut acc = common[0];
                for &c in &common[1..kept] {
                    acc = arena
                        .alloc(Expr::Binary {
                            source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                            operator: BinaryOp::And,
                            left: acc,
                            right: c,
                        })
                        .map_err(|_| arena_full())?;
                }
                return Ok(acc);
            }
            Some(x) => {
                residues[n_res] = x;
                n_res += 1;
            }
        }
    }
    // AND(common..., OR(residues...)).
    let mut or_acc = residues[0];
    for &x in &residues[1..n_res] {
        or_acc = arena
            .alloc(Expr::Binary {
                source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                operator: BinaryOp::Or,
                left: or_acc,
                right: x,
            })
            .map_err(|_| arena_full())?;
    }
    let mut acc = common[0];
    for &c in &common[1..kept] {
        acc = arena
            .alloc(Expr::Binary {
                source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                operator: BinaryOp::And,
                left: acc,
                right: c,
            })
            .map_err(|_| arena_full())?;
    }
    Ok(&*arena
        .alloc(Expr::Binary {
            source_position: crate::sql::ast::SourcePosition::UNKNOWN,
            operator: BinaryOp::And,
            left: acc,
            right: or_acc,
        })
        .map_err(|_| arena_full())?)
}

/// The plan-time boolean value of a condition, when PostgreSQL's
/// `eval_const_expressions` can decide it: a constant subtree, or an AND/OR
/// settled by one constant side. `None` = not decidable at plan time.
pub(crate) fn plan_time_bool(e: &Expr, arena: &Arena) -> Option<bool> {
    use crate::sql::ast::BinaryOp;
    if e.is_constant(false) {
        return match crate::sql::eval::eval(
            e,
            arena,
            crate::sql::eval::NO_PARAMS,
            &crate::sql::eval::NoColumns,
        ) {
            Ok(Datum::Bool(b)) => Some(b),
            _ => None,
        };
    }
    match e {
        Expr::Binary {
            operator: BinaryOp::And,
            left,
            right,
            ..
        } => {
            if plan_time_bool(left, arena) == Some(false)
                || plan_time_bool(right, arena) == Some(false)
            {
                Some(false)
            } else {
                None
            }
        }
        Expr::Binary {
            operator: BinaryOp::Or,
            left,
            right,
            ..
        } => {
            if plan_time_bool(left, arena) == Some(true)
                || plan_time_bool(right, arena) == Some(true)
            {
                Some(true)
            } else {
                None
            }
        }
        Expr::Unary {
            operator: crate::sql::ast::UnaryOp::Not,
            operand,
            ..
        } => plan_time_bool(operand, arena).map(|b| !b),
        _ => None,
    }
}

/// PostgreSQL's plan-time boolean simplification applied to a qual: an AND arm
/// folding TRUE (or an OR arm folding FALSE) is dropped, and a decided
/// connective collapses to its constant. This exposes a nested AND to the
/// top-level conjunct ordering — `(a AND b) OR const-false` orders `a`/`b` by
/// cost just as PostgreSQL does after simplifying the OR away.
pub(super) fn simplify_qual<'a>(
    e: &'a Expr<'a>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    use crate::sql::ast::BinaryOp;
    if let Some(b) = plan_time_bool(e, arena) {
        return Ok(if b {
            &Expr::Bool(true)
        } else {
            &Expr::Bool(false)
        });
    }
    match e {
        Expr::Binary {
            operator: operator @ (BinaryOp::And | BinaryOp::Or),
            left,
            right,
            ..
        } => {
            let keep_true = matches!(operator, BinaryOp::And);
            let l = simplify_qual(left, arena)?;
            let r = simplify_qual(right, arena)?;
            // The decided-connective cases returned above, so at most one side
            // is the droppable constant here.
            if *l == Expr::Bool(keep_true) {
                return Ok(r);
            }
            if *r == Expr::Bool(keep_true) {
                return Ok(l);
            }
            let rebuilt: &Expr = if core::ptr::eq(l, *left) && core::ptr::eq(r, *right) {
                e
            } else {
                arena
                    .alloc(Expr::Binary {
                        source_position: e.source_position(),
                        operator: *operator,
                        left: l,
                        right: r,
                    })
                    .map_err(|_| arena_full())?
            };
            if matches!(operator, BinaryOp::Or) {
                return factor_common_or_terms(rebuilt, arena);
            }
            Ok(rebuilt)
        }
        // NOT pushes through the connectives (De Morgan), exposing the pieces
        // to top-level conjunct ordering exactly as PostgreSQL's
        // `canonicalize_qual` does: `NOT (x OR y IS NOT NULL)` becomes
        // `NOT x AND y IS NULL`, so the cheap null test can filter first.
        Expr::Unary {
            operator: crate::sql::ast::UnaryOp::Not,
            operand,
            ..
        } => {
            let negated: &Expr = match *operand {
                Expr::Binary {
                    operator: BinaryOp::Or,
                    left,
                    right,
                    ..
                } => {
                    let nl = arena
                        .alloc(Expr::Unary {
                            source_position: e.source_position(),
                            operator: crate::sql::ast::UnaryOp::Not,
                            operand: left,
                        })
                        .map_err(|_| arena_full())?;
                    let nr = arena
                        .alloc(Expr::Unary {
                            source_position: e.source_position(),
                            operator: crate::sql::ast::UnaryOp::Not,
                            operand: right,
                        })
                        .map_err(|_| arena_full())?;
                    arena
                        .alloc(Expr::Binary {
                            source_position: e.source_position(),
                            operator: BinaryOp::And,
                            left: nl,
                            right: nr,
                        })
                        .map_err(|_| arena_full())?
                }
                Expr::Binary {
                    operator: BinaryOp::And,
                    left,
                    right,
                    ..
                } => {
                    let nl = arena
                        .alloc(Expr::Unary {
                            source_position: e.source_position(),
                            operator: crate::sql::ast::UnaryOp::Not,
                            operand: left,
                        })
                        .map_err(|_| arena_full())?;
                    let nr = arena
                        .alloc(Expr::Unary {
                            source_position: e.source_position(),
                            operator: crate::sql::ast::UnaryOp::Not,
                            operand: right,
                        })
                        .map_err(|_| arena_full())?;
                    arena
                        .alloc(Expr::Binary {
                            source_position: e.source_position(),
                            operator: BinaryOp::Or,
                            left: nl,
                            right: nr,
                        })
                        .map_err(|_| arena_full())?
                }
                Expr::Unary {
                    operator: crate::sql::ast::UnaryOp::Not,
                    operand: inner,
                    ..
                } => inner,
                // A null test of a row differs from its negation's
                // (`ROW(1, NULL)` is neither null nor not null); constant
                // folding flips one whose operand it types as a scalar.
                // A comparison flips to its negator, as PostgreSQL's
                // `negate_clause` does (exact under three-valued logic:
                // both sides yield NULL together). This is load-bearing for
                // conjunct order: `NOT (x <> c)` becomes the equality
                // `x = c`, which the equivalence-class routing re-appends
                // after other conjuncts — a fuzzer caught the difference as
                // an error firing on the wrong side of a reorder.
                Expr::Binary {
                    operator:
                        operator @ (BinaryOp::Eq
                        | BinaryOp::NotEq
                        | BinaryOp::Lt
                        | BinaryOp::LtEq
                        | BinaryOp::Gt
                        | BinaryOp::GtEq),
                    left,
                    right,
                    ..
                } => {
                    let negator = match operator {
                        BinaryOp::Eq => BinaryOp::NotEq,
                        BinaryOp::NotEq => BinaryOp::Eq,
                        BinaryOp::Lt => BinaryOp::GtEq,
                        BinaryOp::LtEq => BinaryOp::Gt,
                        BinaryOp::Gt => BinaryOp::LtEq,
                        BinaryOp::GtEq => BinaryOp::Lt,
                        _ => unreachable!("matched comparisons only"),
                    };
                    arena
                        .alloc(Expr::Binary {
                            source_position: e.source_position(),
                            operator: negator,
                            left,
                            right,
                        })
                        .map_err(|_| arena_full())?
                }
                _ => return Ok(e),
            };
            simplify_qual(negated, arena)
        }
        _ => Ok(e),
    }
}

/// A routine's `procost`: a user routine's declared cost (PostgreSQL's
/// default for a routine not written in C is 100), a built-in's catalog
/// cost.
fn procedure_cost(storage: &Storage, txid: u32, oid: i32) -> f64 {
    if let Some(slot) = storage.routine_slot_by_oid(oid, txid) {
        return storage
            .routine_for(slot, txid)
            .attributes
            .cost_bits
            .map_or(100.0, f64::from_bits);
    }
    crate::sql::catalog::builtin_planner_procedure(oid).map_or(1.0, |routine| routine.cost)
}

/// The `procost` of the routine a function call runs, which PostgreSQL's
/// `cost_qual_eval` charges per call in units of `cpu_operator_cost`; 1 when
/// the call names no catalog routine.
fn routine_cost(e: &Expr, columns: &dyn ColTypeResolver, storage: &Storage, txid: u32) -> f64 {
    let Expr::Call {
        name,
        bound_oid,
        args,
        argument_names,
        variadic,
        ..
    } = e
    else {
        return 1.0;
    };
    if let Some(oid) = bound_oid {
        return procedure_cost(storage, txid, *oid);
    }
    let mut types = [0; crate::storage::MAX_ROUTINE_ARGUMENTS];
    if args.len() > types.len() {
        return 1.0;
    }
    for (slot, argument) in types.iter_mut().zip(*args) {
        match crate::sql::exec::infer_routine_argument_oid(argument, columns) {
            Ok(oid) => *slot = oid,
            Err(_) => return 1.0,
        }
    }
    match storage.select_routine_call(
        name,
        argument_names,
        &types[..args.len()],
        *variadic,
        txid,
        crate::storage::RoutineCallKind::Function,
    ) {
        crate::storage::RoutineCallSelection::Stored(slot) => storage
            .routine_for(slot, txid)
            .attributes
            .cost_bits
            .map_or(100.0, f64::from_bits),
        crate::storage::RoutineCallSelection::Builtin { oid, .. } => {
            procedure_cost(storage, txid, oid)
        }
        _ => 1.0,
    }
}

/// Whether the routine a function call runs is strict (`func_strict`):
/// `None` when the call names no catalog routine.
pub(crate) fn routine_strict(
    e: &Expr,
    columns: &dyn ColTypeResolver,
    storage: &Storage,
    txid: u32,
) -> Option<bool> {
    let Expr::Call {
        name,
        bound_oid,
        args,
        argument_names,
        variadic,
        ..
    } = e
    else {
        return None;
    };
    let builtin = |oid: i32| {
        if let Some(slot) = storage.routine_slot_by_oid(oid, txid) {
            return Some(storage.routine_for(slot, txid).attributes.strict);
        }
        crate::sql::catalog::builtin_planner_procedure(oid).map(|routine| routine.strict)
    };
    if let Some(oid) = bound_oid {
        return builtin(*oid);
    }
    let mut types = [0; crate::storage::MAX_ROUTINE_ARGUMENTS];
    if args.len() > types.len() {
        return None;
    }
    for (slot, argument) in types.iter_mut().zip(*args) {
        *slot = crate::sql::exec::infer_routine_argument_oid(argument, columns).ok()?;
    }
    match storage.select_routine_call(
        name,
        argument_names,
        &types[..args.len()],
        *variadic,
        txid,
        crate::storage::RoutineCallKind::Function,
    ) {
        crate::storage::RoutineCallSelection::Stored(slot) => {
            Some(storage.routine_for(slot, txid).attributes.strict)
        }
        crate::storage::RoutineCallSelection::Builtin { oid, .. } => builtin(oid),
        _ => None,
    }
}

/// The argument types of the built-in function a call runs, when it runs
/// one.
fn builtin_arguments(
    e: &Expr,
    columns: &dyn ColTypeResolver,
    storage: &Storage,
    txid: u32,
) -> Option<&'static [i32]> {
    let Expr::Call {
        name,
        bound_oid,
        args,
        argument_names,
        variadic,
        ..
    } = e
    else {
        return None;
    };
    if !argument_names.is_empty() || *variadic {
        return None;
    }
    let oid = match bound_oid {
        Some(oid) => *oid,
        None => {
            let mut types = [0; crate::storage::MAX_ROUTINE_ARGUMENTS];
            if args.len() > types.len() {
                return None;
            }
            for (slot, argument) in types.iter_mut().zip(*args) {
                *slot = crate::sql::exec::infer_routine_argument_oid(argument, columns).ok()?;
            }
            match storage.select_routine_call(
                name,
                argument_names,
                &types[..args.len()],
                *variadic,
                txid,
                crate::storage::RoutineCallKind::Function,
            ) {
                crate::storage::RoutineCallSelection::Builtin { oid, .. } => oid,
                _ => return None,
            }
        }
    };
    let signature = crate::sql::catalog::builtin_callable_by_oid(oid)?;
    (signature.kind == b'f'
        && signature.variadic_element.is_none()
        && signature.arguments.len() == args.len())
    .then_some(signature.arguments)
}

/// A pseudo-type a function declares to accept arguments of several types.
fn polymorphic(oid: i32) -> bool {
    matches!(
        oid,
        2276 | 2277
            | 2283
            | 2776
            | 3500
            | 3831
            | 4537
            | 4538
            | 5077
            | 5078
            | 5079
            | 5080
            | 2249
            | 2275
    )
}

/// The `procost` of a user-defined operator's function; built-in operators
/// cost 1.
fn operator_cost(e: &Expr, columns: &dyn ColTypeResolver, storage: &Storage, txid: u32) -> f64 {
    let (name, left, right) = match e {
        Expr::Binary {
            operator,
            left,
            right,
            ..
        } => (operator.operator_name(), Some(*left), *right),
        Expr::Unary {
            operator: crate::sql::ast::UnaryOp::Neg,
            operand,
            ..
        } => (Some("-"), None, *operand),
        _ => return 1.0,
    };
    let Some(name) = name else {
        return 1.0;
    };
    let type_of = |x: &Expr| crate::sql::exec::infer_routine_argument_oid(x, columns);
    let Ok(right) = type_of(right) else {
        return 1.0;
    };
    let left = match left.map(type_of).transpose() {
        Ok(left) => left,
        Err(_) => return 1.0,
    };
    match storage.operator_slot_for_oids(None, name, left, Some(right), txid) {
        Ok(Some(slot)) => storage
            .operator_for(slot, txid)
            .implementation
            .routine()
            .map_or(1.0, |function| procedure_cost(storage, txid, function)),
        _ => 1.0,
    }
}

/// Evaluation cost of a select-list expression in half-operator units,
/// approximating PostgreSQL's `cost_qual_eval`: each operator or function
/// application costs 2, an implicit numeric-family coercion costs 2, an IN
/// list costs 1 per element (PostgreSQL charges half an operator per element),
/// and AND/OR/IS NULL cost nothing. Used for the sort/limit projection
/// postponement decision (threshold empirically pinned against PostgreSQL 18.4:
/// items costing more than 10 operators are projected above the Sort + Limit).
/// Whether `make_sort_input_target` counts output as volatile, given the
/// runtime analysis's `volatile`: PostgreSQL's `contain_volatile_functions`
/// looks inside a subquery, which is volatile only when it calls a volatile
/// function.
pub(super) fn volatile_output(e: &Expr<'_>, volatile: bool, storage: &Storage, txid: u32) -> bool {
    volatile
        && (!e.contains_subquery() || super::expression_contains_volatile(e, storage, txid, false))
}

/// Whether `make_sort_input_target` runs a costly output item after the
/// sort: only under a `LIMIT`, when it costs more than 10 operators.
pub(super) fn sorted_expensive(
    statement: &crate::sql::ast::Select<'_>,
    e: &Expr<'_>,
    scope: &QueryScope<'_>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> bool {
    statement.limit.is_some() && postpone_cost(e, scope, storage, txid, arena) > 20.0
}

pub(super) fn postpone_cost(
    e: &Expr<'_>,
    scope: &QueryScope<'_>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> f64 {
    let columns = super::CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    expression_cost(e, &columns, storage, txid, arena, CostUse::Projection)
}

/// Where an expression's cost is weighed. PostgreSQL turns an uncorrelated
/// subquery in a condition into an initPlan, whose value costs nothing per
/// row, or (`IN`, `ANY`, `ALL`) a hashed subPlan, which costs its comparisons;
/// a projection keeps postponing every subquery.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CostUse {
    Qual,
    Projection,
}

/// A condition's per-row cost for `order_qual_clauses`, with its columns
/// typed by `columns`.
pub(crate) fn qual_cost(
    e: &Expr<'_>,
    columns: &dyn ColTypeResolver,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> f64 {
    expression_cost(e, columns, storage, txid, arena, CostUse::Qual)
}

/// [`postpone_cost`] with the expression's columns typed by `columns`.
fn expression_cost(
    e: &Expr<'_>,
    columns: &dyn ColTypeResolver,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    use_: CostUse,
) -> f64 {
    use Expr::*;
    // PostgreSQL costs the *plan-time-folded* expression: a fully-constant
    // subtree has become a Const by then and costs nothing. A user routine
    // that is not immutable is not folded.
    if e.is_constant(false)
        && e.find_function(&|name, arity| {
            storage.has_nonimmutable_function_routine_candidate(name, arity, txid)
        })
        .is_none()
    {
        return 0.0;
    }
    let oid_of = |x: &Expr| -> Option<i32> {
        crate::sql::exec::infer_type_res(x, columns)
            .ok()
            .map(|t| t.0)
    };
    // Numeric-family promotion rank: the lower-ranked operand is the one
    // PostgreSQL casts (int → numeric → float8).
    let rank = |o: i32| -> Option<u32> {
        use crate::sql::types::oid;
        Some(match o {
            oid::INT2 => 0,
            oid::INT4 => 1,
            oid::INT8 => 2,
            oid::NUMERIC => 3,
            oid::FLOAT4 => 4,
            oid::FLOAT8 => 5,
            _ => return None,
        })
    };
    // One implicit cast (2 half-ops) when a numeric-family pair mixes types —
    // free when the coerced side is a constant, which PostgreSQL folds into a
    // pre-cast Const at plan time.
    // PostgreSQL has cross-type operators among the integer types and
    // between `real` and `double precision`, which cast nothing.
    let family = |rank: u32| match rank {
        0..=2 => 0,
        3 => 1,
        _ => 2,
    };
    let coercion = |l: &Expr, r: &Expr| -> f64 {
        match (oid_of(l).and_then(rank), oid_of(r).and_then(rank)) {
            (Some(a), Some(b)) if family(a) != family(b) => {
                let coerced = if a < b { l } else { r };
                if coerced.is_constant(false) { 0.0 } else { 2.0 }
            }
            _ => 0.0,
        }
    };
    match e {
        Null
        | Bool(_)
        | Int(_)
        | Float(_)
        | NumericLit(_)
        | Str(_)
        | BitLit(_)
        | BoundLiteral { .. }
        | Param(_)
        | OuterAggregate { .. }
        | RoutineParam { .. }
        | DefaultMarker
        | Column { .. }
        | WholeRow(_)
        | SchemaColumn { .. } => 0.0,
        Unary {
            operator: crate::sql::ast::UnaryOp::Not,
            operand,
            ..
        } => expression_cost(operand, columns, storage, txid, arena, use_),
        Unary { operand, .. } => {
            expression_cost(operand, columns, storage, txid, arena, use_)
                + 2.0 * operator_cost(e, columns, storage, txid)
        }
        IsNull { operand, .. } => expression_cost(operand, columns, storage, txid, arena, use_),
        BoundDefault { expression, .. } => {
            expression_cost(expression, columns, storage, txid, arena, use_)
        }
        // A cast to the operand's own type is no node and a binary-coercible
        // one a relabeling, neither costing anything; another calls its
        // function.
        Cast {
            operand, type_mod, ..
        } => {
            let types = (oid_of(operand), oid_of(e));
            let free = *type_mod < 0
                && match types {
                    (Some(source), Some(target)) => {
                        source == target || crate::sql::catalog::builtin_binary_cast(source, target)
                    }
                    _ => false,
                };
            // `CoerceViaIO` calls the source's output and the target's
            // input function.
            let io = matches!(types, (Some(source), Some(target))
                if crate::sql::catalog::builtin_io_cast(source, target));
            expression_cost(operand, columns, storage, txid, arena, use_)
                + if free {
                    0.0
                } else if io {
                    4.0
                } else {
                    2.0
                }
        }
        Collate { operand, .. } => expression_cost(operand, columns, storage, txid, arena, use_),
        Binary {
            operator: crate::sql::ast::BinaryOp::And | crate::sql::ast::BinaryOp::Or,
            left,
            right,
            ..
        } => {
            expression_cost(left, columns, storage, txid, arena, use_)
                + expression_cost(right, columns, storage, txid, arena, use_)
        }
        // `simplify_boolean_equality`: a comparison with a boolean constant
        // is its other side or that side's `NOT`.
        Binary {
            operator: crate::sql::ast::BinaryOp::Eq | crate::sql::ast::BinaryOp::NotEq,
            left,
            right: Bool(_),
            ..
        }
        | Binary {
            operator: crate::sql::ast::BinaryOp::Eq | crate::sql::ast::BinaryOp::NotEq,
            left: Bool(_),
            right: left,
            ..
        } => expression_cost(left, columns, storage, txid, arena, use_),
        // A row comparison compares its fields, each with its own operator
        // (`make_row_comparison_op`).
        Binary {
            operator:
                operator @ (crate::sql::ast::BinaryOp::Eq
                | crate::sql::ast::BinaryOp::NotEq
                | crate::sql::ast::BinaryOp::Lt
                | crate::sql::ast::BinaryOp::LtEq
                | crate::sql::ast::BinaryOp::Gt
                | crate::sql::ast::BinaryOp::GtEq),
            left: left @ Call { args: lefts, .. },
            right: right @ Call { args: rights, .. },
            source_position,
        } if left.is_row_constructor()
            && right.is_row_constructor()
            && lefts.len() == rights.len() =>
        {
            lefts
                .iter()
                .zip(rights.iter())
                .map(|(left, right)| {
                    let field = Binary {
                        operator: *operator,
                        left,
                        right,
                        source_position: *source_position,
                    };
                    expression_cost(&field, columns, storage, txid, arena, use_)
                })
                .sum()
        }
        Binary { left, right, .. } => {
            expression_cost(left, columns, storage, txid, arena, use_)
                + expression_cost(right, columns, storage, txid, arena, use_)
                + 2.0 * operator_cost(e, columns, storage, txid)
                + coercion(left, right)
        }
        InList { operand, list, .. } => {
            // PostgreSQL rewrites a one-element IN to plain `=` (one operator);
            // longer lists cost half an operator per element (= ANY(array)).
            let applications = if list.len() <= 1 {
                2.0
            } else {
                list.len() as f64
            };
            expression_cost(operand, columns, storage, txid, arena, use_)
                + list
                    .iter()
                    .map(|x| expression_cost(x, columns, storage, txid, arena, use_))
                    .sum::<f64>()
                + applications
        }
        Like {
            operand, pattern, ..
        }
        | Match {
            operand, pattern, ..
        } => {
            expression_cost(operand, columns, storage, txid, arena, use_)
                + expression_cost(pattern, columns, storage, txid, arena, use_)
                + 2.0
        }
        // An aggregate's value costs what a column does: its transition and
        // final functions are charged to the aggregation.
        Call { .. } if e.is_aggregate_use() => 0.0,
        Call {
            name,
            bound_oid,
            args,
            ..
        } => {
            // GREATEST/LEAST/COALESCE unify their arguments' types, and
            // PostgreSQL charges one operator for each argument it has to cast
            // (a constant is pre-cast at plan time, as in the CASE arm below).
            // GREATEST and LEAST are a MinMaxExpr, which costs one operator of
            // its own; COALESCE is a CoalesceExpr, which like CASE costs
            // nothing beyond its casts.
            let unifying = name.eq_ignore_ascii_case("greatest")
                || name.eq_ignore_ascii_case("least")
                || name.eq_ignore_ascii_case("coalesce");
            let json_constructor = bound_oid.is_none()
                && matches!(
                    super::predicate_safety::sql_constructor(name),
                    Some(
                        super::predicate_safety::SqlConstructor::JsonArray
                            | super::predicate_safety::SqlConstructor::JsonObject
                    )
                );
            // PostgreSQL charges ROW and JSON constructors for children only.
            let row_constructor = bound_oid.is_none() && *name == "row";
            let node =
                if name.eq_ignore_ascii_case("coalesce") || json_constructor || row_constructor {
                    0.0
                } else {
                    2.0 * routine_cost(e, columns, storage, txid)
                };
            let mut c = args
                .iter()
                .map(|a| expression_cost(a, columns, storage, txid, arena, use_))
                .sum::<f64>()
                + node;
            // An argument of another type than the built-in function
            // declares is coerced by a cast function (`length(name)` reads
            // `text(name)`), unless the types are binary coercible or the
            // argument is a constant the planner folds.
            if node > 0.0
                && let Some(declared) = builtin_arguments(e, columns, storage, txid)
            {
                for (argument, &target) in args.iter().zip(declared) {
                    if argument.is_constant(false) || polymorphic(target) {
                        continue;
                    }
                    // A user type (a domain) relabels to its base type.
                    if let Some(source) = oid_of(argument)
                        && source < 16384
                        && source != target
                        && !crate::sql::catalog::builtin_binary_cast(source, target)
                    {
                        c += 2.0;
                    }
                }
            }
            if unifying {
                let unified = oid_of(e).and_then(rank);
                for a in *args {
                    if a.is_constant(false) {
                        continue;
                    }
                    match (oid_of(a).and_then(rank), unified) {
                        (Some(x), Some(y)) if x != y => c += 2.0,
                        _ => {}
                    }
                }
            }
            c
        }
        Case {
            operand,
            whens,
            otherwise,
            ..
        } => {
            let mut c = operand.map_or(0.0, |o| {
                expression_cost(o, columns, storage, txid, arena, use_)
            });
            // Non-constant branch results whose type differs from the CASE's
            // unified result type carry an implicit cast, which PostgreSQL
            // counts (a constant result is pre-cast at plan time).
            let case_rank = oid_of(e).and_then(rank);
            let result_cast = |result: &Expr| -> f64 {
                if result.is_constant(false) {
                    return 0.0;
                }
                match (oid_of(result).and_then(rank), case_rank) {
                    (Some(a), Some(b)) if a != b => 2.0,
                    _ => 0.0,
                }
            };
            for (cond, result) in whens.iter() {
                // PostgreSQL's plan-time simplification drops a WHEN whose
                // condition folds to constant FALSE, and truncates the CASE at
                // one folding to constant TRUE.
                match plan_time_bool(cond, arena) {
                    Some(false) => continue,
                    Some(true) => {
                        c += expression_cost(result, columns, storage, txid, arena, use_)
                            + result_cast(result);
                        return c;
                    }
                    None => {}
                }
                c += expression_cost(cond, columns, storage, txid, arena, use_)
                    + expression_cost(result, columns, storage, txid, arena, use_);
                c += result_cast(result);
                // The simple form compares the operand per WHEN.
                if operand.is_some() {
                    c += 2.0;
                }
            }
            if let Some(o) = otherwise {
                c += expression_cost(o, columns, storage, txid, arena, use_) + result_cast(o);
            }
            c
        }
        Array(items) => items
            .iter()
            .map(|x| expression_cost(x, columns, storage, txid, arena, use_))
            .sum(),
        Subscript { base, index } => {
            expression_cost(base, columns, storage, txid, arena, use_)
                + expression_cost(index, columns, storage, txid, arena, use_)
        }
        Slice { base, lower, upper } => {
            expression_cost(base, columns, storage, txid, arena, use_)
                + lower.map_or(0.0, |e| {
                    expression_cost(e, columns, storage, txid, arena, use_)
                })
                + upper.map_or(0.0, |e| {
                    expression_cost(e, columns, storage, txid, arena, use_)
                })
        }
        Field { base, .. } | RecordFieldIndex { base, .. } => {
            expression_cost(base, columns, storage, txid, arena, use_)
        }
        AnyAll { operand, array, .. } => {
            let elements = if let Array(items) = array {
                items.len() as f64
            } else {
                20.0
            };
            expression_cost(operand, columns, storage, txid, arena, use_)
                + expression_cost(array, columns, storage, txid, arena, use_)
                + elements
        }
        // Subqueries carry a subplan's cost in PostgreSQL and are postponed.
        Subquery(_) | RowSubquery { .. } | Exists(_) | ArraySubquery(_)
            if use_ == CostUse::Qual
                && matches!(
                    super::subquery::subquery_node_correlated(e, storage, txid, arena),
                    Ok(false)
                ) =>
        {
            0.0
        }
        InSubquery { operand, .. } | QuantifiedSubquery { operand, .. }
            if use_ == CostUse::Qual
                && matches!(
                    super::subquery::subquery_node_correlated(e, storage, txid, arena),
                    Ok(false)
                ) =>
        {
            expression_cost(operand, columns, storage, txid, arena, use_) + 2.0
        }
        // A scalar subquery with no FROM is a Result subplan: a tuple's
        // cost (`cpu_tuple_cost`, 8 half-operators) and its output's.
        Subquery(select) if use_ == CostUse::Projection && fromless_result(select) => {
            8.0 + select
                .items
                .iter()
                .map(|item| match item {
                    crate::sql::ast::SelectItem::Expr { expression, .. } => {
                        expression_cost(expression, columns, storage, txid, arena, use_)
                    }
                    _ => 0.0,
                })
                .sum::<f64>()
        }
        // The hashed set's test, which a condition reads as an `IN`.
        HashedExists { any, .. } => expression_cost(any, columns, storage, txid, arena, use_),
        Subquery(_)
        | RowSubquery { .. }
        | Exists(_)
        | ArraySubquery(_)
        | InSubquery { .. }
        | QuantifiedSubquery { .. } => 1000.0,
        RecursiveState { .. } => 0.0,
    }
}

/// Whether a subquery is planned as a bare Result node: one row of
/// expressions, with nothing to scan, filter, group, sort or limit.
fn fromless_result(select: &crate::sql::ast::Select<'_>) -> bool {
    select.from.is_none()
        && select.with.is_empty()
        && select.set_body.is_none()
        && select.where_clause.is_none()
        && !select.groups_rows()
        && !select.distinct
        && select.order_by.is_empty()
        && select.limit.is_none()
        && select.offset.is_none()
        && select.windows.is_empty()
}

/// PostgreSQL's parser converts a string literal cast to a catalog
/// reference type (`'f()'::regprocedure`) once, with the type's input
/// function, so a filter compares each row with the resulting constant.
/// Converting it here keeps the catalog lookup from running per row.
pub(super) fn fold_catalog_inputs<'a>(
    expression: &'a Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
) -> Result<&'a Expr<'a>, SqlError> {
    let alloc = |expression: Expr<'a>| {
        arena
            .alloc(expression)
            .map(|expression| &*expression)
            .map_err(|_| arena_full())
    };
    match expression {
        Expr::Cast {
            operand: Expr::Str(_),
            type_name,
            ..
        } if crate::sql::types::ColType::from_sql_name(type_name)
            .is_some_and(crate::sql::types::ColType::is_reg_object) =>
        {
            let value = crate::sql::eval::eval_full(
                expression,
                arena,
                params,
                &crate::sql::eval::NoColumns,
                hooks,
            )?;
            alloc(Expr::BoundLiteral {
                value: crate::sql::ast::BoundLiteralValue::CachedDefault(
                    crate::sql::exec::encode_projected_pub(&[value], arena)?,
                ),
                type_oid: value.type_oid(),
                type_mod: -1,
                collation: None,
                source: expression,
            })
        }
        Expr::Binary {
            source_position,
            operator,
            left,
            right,
        } => {
            let (folded_left, folded_right) = (
                fold_catalog_inputs(left, arena, params, hooks)?,
                fold_catalog_inputs(right, arena, params, hooks)?,
            );
            if core::ptr::eq(folded_left, *left) && core::ptr::eq(folded_right, *right) {
                return Ok(expression);
            }
            alloc(Expr::Binary {
                source_position: *source_position,
                operator: *operator,
                left: folded_left,
                right: folded_right,
            })
        }
        Expr::Unary {
            source_position,
            operator,
            operand,
        } => {
            let folded = fold_catalog_inputs(operand, arena, params, hooks)?;
            if core::ptr::eq(folded, *operand) {
                return Ok(expression);
            }
            alloc(Expr::Unary {
                source_position: *source_position,
                operator: *operator,
                operand: folded,
            })
        }
        Expr::InList {
            source_position,
            operand,
            list,
            negated,
        } => {
            let folded_operand = fold_catalog_inputs(operand, arena, params, hooks)?;
            let mut changed = !core::ptr::eq(folded_operand, *operand);
            let items = arena.alloc_slice_copy(list).map_err(|_| arena_full())?;
            for item in items.iter_mut() {
                let folded = fold_catalog_inputs(item, arena, params, hooks)?;
                changed |= !core::ptr::eq(folded, *item);
                *item = folded;
            }
            if !changed {
                return Ok(expression);
            }
            alloc(Expr::InList {
                source_position: *source_position,
                operand: folded_operand,
                list: items,
                negated: *negated,
            })
        }
        _ => Ok(expression),
    }
}

/// The most subplans one explained statement records costs for.
const MAX_SUBPLAN_COSTS: usize = 64;

/// Recorded subplan costs: (query address, startup, per-row cost) each,
/// and how many are held.
pub(crate) type SubplanCosts = ([(usize, f64, f64); MAX_SUBPLAN_COSTS], usize);

thread_local! {
    /// Per subquery the statement being explained runs as a subplan, by
    /// the address of its query: what `cost_qual_eval` charges a condition
    /// reading it (`cost_subplan`, its test expression included), as
    /// startup and per-row cost. An InitPlan's output costs nothing to read.
    static SUBPLAN_COSTS: core::cell::RefCell<SubplanCosts> =
        const { core::cell::RefCell::new(([(0, 0.0, 0.0); MAX_SUBPLAN_COSTS], 0)) };
}

/// Forgets the subplan costs of the statement explained before.
pub(crate) fn reset_subplan_costs() {
    SUBPLAN_COSTS.with(|costs| costs.borrow_mut().1 = 0);
}

/// The recorded subplan costs, which are forgotten until
/// [`restore_subplan_costs`] puts them back.
pub(crate) fn take_subplan_costs() -> SubplanCosts {
    SUBPLAN_COSTS.with(|costs| {
        let mut costs = costs.borrow_mut();
        let held = *costs;
        costs.1 = 0;
        held
    })
}

/// Puts back the subplan costs [`take_subplan_costs`] took.
pub(crate) fn restore_subplan_costs(held: SubplanCosts) {
    SUBPLAN_COSTS.with(|costs| *costs.borrow_mut() = held);
}

/// How many subplan costs are recorded.
pub(crate) fn subplan_costs_mark() -> usize {
    SUBPLAN_COSTS.with(|costs| costs.borrow().1)
}

/// Forgets the subplan costs recorded after `mark`.
pub(crate) fn rewind_subplan_costs(mark: usize) {
    SUBPLAN_COSTS.with(|costs| {
        let mut costs = costs.borrow_mut();
        costs.1 = costs.1.min(mark);
    });
}

/// Records what a condition reading the subplan of `select` costs.
pub(crate) fn record_subplan_cost(
    select: *const (),
    startup: f64,
    per_tuple: f64,
) -> Result<(), SqlError> {
    SUBPLAN_COSTS.with(|costs| {
        let mut costs = costs.borrow_mut();
        let count = costs.1;
        if count == MAX_SUBPLAN_COSTS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "EXPLAIN subplans exceed {}",
                MAX_SUBPLAN_COSTS
            ));
        }
        costs.0[count] = (select as usize, startup, per_tuple);
        costs.1 = count + 1;
        Ok(())
    })
}

/// The startup and per-row cost the subplans `expression` reads (outside
/// other subqueries) add to it; `None` when it reads a subquery no subplan
/// was recorded for, or none.
pub(crate) fn subplan_qual_cost(expression: &Expr<'_>) -> Option<(f64, f64)> {
    fn visit(expression: &Expr<'_>, total: &mut Option<(f64, f64)>, known: &mut bool) {
        let select = match expression {
            Expr::Subquery(select)
            | Expr::RowSubquery { select, .. }
            | Expr::InSubquery { select, .. }
            | Expr::QuantifiedSubquery { select, .. }
            | Expr::Exists(select)
            | Expr::ArraySubquery(select) => Some(core::ptr::from_ref(*select) as usize),
            _ => None,
        };
        if let Some(select) = select {
            let found = SUBPLAN_COSTS.with(|costs| {
                let costs = costs.borrow();
                costs.0[..costs.1]
                    .iter()
                    .find(|(held, ..)| *held == select)
                    .map(|&(_, startup, per_tuple)| (startup, per_tuple))
            });
            match found {
                Some((startup, per_tuple)) => {
                    let (s, p) = total.unwrap_or((0.0, 0.0));
                    *total = Some((s + startup, p + per_tuple));
                }
                None => *known = false,
            }
            if let Expr::InSubquery { operand, .. } | Expr::QuantifiedSubquery { operand, .. } =
                expression
            {
                visit(operand, total, known);
            }
            return;
        }
        let _ = super::walk_children(expression, &mut |child| {
            visit(child, total, known);
            Ok(())
        });
    }
    let mut total = None;
    let mut known = true;
    visit(expression, &mut total, &mut known);
    total.filter(|_| known)
}
