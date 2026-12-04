//! Window-function execution: frame computation and per-row projection.
//!
//! Materializes a query's partitioned/ordered rows, computes each row's frame
//! bounds (ROWS/RANGE/GROUPS, with EXCLUDE), evaluates the window aggregates
//! and value functions over that frame, and projects the final rows. The entry
//! points `rewrite_grouped_windows`, `project_window_rows`, `window_select`,
//! and `cmp_key_rows` are called from the query pipeline.

use crate::mem::arena::{Arena, ArenaList};
use crate::pg::respond::Responder;
use crate::sql::ast::{
    BinaryOp, Collation, Expr, FrameBound, FrameUnits, FromClause, OrderBy, Select, SelectItem,
    TableRef, WindowFrame, WindowSpec,
};
use crate::sql::eval::{
    ColumnLookup, EvalHooks, SqlError, SubqueryValues, compare_datums, compare_datums_collated,
    eval_full, sqlstate,
};
use crate::sql::exec::MAX_PROJ;
use crate::sql::types::Datum;
use crate::storage::Storage;
use crate::{sql_err, stack_format};

use super::group::InputFilter;
use super::subquery::correlated_scan_conjuncts;
use super::{
    AggState, GroupedRewrite, Outcome, QueryScope, arena_full, collect_grouped_aggs,
    collect_grouped_sublinks, instrument, pax_column_demand, record_star_width,
    rewrite_grouped_expr, scan_source_recycling_with_pax_columns, sql_fail, sql_ok, window_row,
};

fn window_pax_columns<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    win_nodes: &[&'a Expr<'a>],
    filter: &InputFilter<'a>,
    arena: &'a Arena,
) -> Result<super::PaxReadDemand, SqlError> {
    if statement
        .items
        .iter()
        .any(|item| !matches!(item, SelectItem::Expr { .. }))
    {
        return Ok(super::PaxReadDemand::full_row(
            super::scan::PaxFullRowReason::WildcardProjection,
        ));
    }
    let n_expressions = statement.items.len()
        + win_nodes.len()
        + statement.order_by.len()
        + statement.distinct_on.len()
        + 5;
    let expressions: &mut [&Expr] = arena
        .alloc_slice_with(n_expressions, |_| &Expr::Null)
        .map_err(|_| arena_full())?;
    let mut count = 0usize;
    for item in statement.items {
        let SelectItem::Expr { expression, .. } = item else {
            unreachable!("wildcards returned above");
        };
        expressions[count] = expression;
        count += 1;
    }
    for expression in win_nodes {
        expressions[count] = expression;
        count += 1;
    }
    for expression in [statement.where_clause, filter.calls()]
        .into_iter()
        .flatten()
    {
        expressions[count] = expression;
        count += 1;
    }
    for order in statement.order_by {
        expressions[count] = order.expression;
        count += 1;
    }
    for expression in statement.distinct_on {
        expressions[count] = expression;
        count += 1;
    }
    if let Some(expression) = statement.limit {
        expressions[count] = expression;
        count += 1;
    }
    if let Some(expression) = statement.offset {
        expressions[count] = expression;
        count += 1;
    }
    Ok(pax_column_demand(scope, from, &expressions[..count]))
}

/// Windows over a grouped query: PostgreSQL evaluates window functions after
/// GROUP BY / HAVING, over the grouped rows. Rewrites the statement into the
/// equivalent two-level form — an inner grouped select exposing every
/// grouping key and aggregate as a named column, and an outer select (window
/// calls, DISTINCT, ORDER BY, LIMIT) over it as a derived table — so the
/// existing grouped and window executors compose.
pub(crate) fn rewrite_grouped_windows<'a>(
    statement: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    scope: Option<&QueryScope<'a>>,
    columns: &dyn crate::sql::exec::ColTypeResolver,
) -> Result<&'a Select<'a>, SqlError> {
    let mut agg_nodes = ArenaList::new(arena);
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
            collect_grouped_aggs(expression, &mut agg_nodes, storage, txid, columns)?;
        }
    }
    for ob in statement.order_by {
        collect_grouped_aggs(ob.expression, &mut agg_nodes, storage, txid, columns)?;
    }
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
            collect_grouped_sublinks(expression, &mut agg_nodes)?;
        }
    }
    for ob in statement.order_by {
        collect_grouped_sublinks(ob.expression, &mut agg_nodes)?;
    }
    let agg_nodes = agg_nodes.as_slice();
    let n_aggs = agg_nodes.len();

    // The inner select: one named column per grouping key and per aggregate.
    let n_keys = statement.group_by.len();
    if n_keys + n_aggs > MAX_PROJ {
        return Err(sql_err!(sqlstate::TOO_MANY_COLUMNS, "too many columns"));
    }
    let mut inner_items =
        [SelectItem::Wildcard(crate::sql::ast::SourcePosition::UNKNOWN); MAX_PROJ];
    let mut group_names: [&str; MAX_PROJ] = [""; MAX_PROJ];
    let agg_names = arena
        .alloc_slice_with(n_aggs, |_| "")
        .map_err(|_| arena_full())?;
    for (i, g) in statement.group_by.iter().enumerate() {
        let name = arena
            .alloc_str(stack_format!(16, "?g{}", i).as_str())
            .map_err(|_| arena_full())?;
        group_names[i] = name;
        inner_items[i] = SelectItem::Expr {
            expression: g,
            alias: Some(name),
        };
    }
    for i in 0..n_aggs {
        let name = arena
            .alloc_str(stack_format!(16, "?a{}", i).as_str())
            .map_err(|_| arena_full())?;
        agg_names[i] = name;
        inner_items[n_keys + i] = SelectItem::Expr {
            expression: agg_nodes[i].1,
            alias: Some(name),
        };
    }
    let inner = Select {
        items: arena
            .alloc_slice_copy(&inner_items[..n_keys + n_aggs])
            .map_err(|_| arena_full())?,
        distinct: false,
        distinct_on: &[],
        windows: &[],
        from: statement.from,
        where_clause: statement.where_clause,
        group_by: statement.group_by,
        grouping_set_quantifier: statement.grouping_set_quantifier,
        grouping_sets: statement.grouping_sets,
        having: statement.having,
        order_by: &[],
        limit: None,
        offset: None,
        with_ties: false,
        with: &[],
        set_body: None,
        locking: &[],
        written: crate::sql::ast::WrittenQuery::PLAIN,
        minmax_subquery: None,
        instrument_origin: None,
        cursor_fraction: crate::sql::ast::CursorFraction::ALL,
    };
    let inner = arena.alloc(inner).map_err(|_| arena_full())?;

    let group_names: &[&str] = arena
        .alloc_slice_copy(&group_names[..n_keys])
        .map_err(|_| arena_full())?;
    let agg_names: &[&str] = agg_names;
    let context = GroupedRewrite {
        group_by: statement.group_by,
        group_names,
        aggs: agg_nodes,
        agg_names,
        scope,
    };
    let mut outer_items =
        [SelectItem::Wildcard(crate::sql::ast::SourcePosition::UNKNOWN); MAX_PROJ];
    for (i, item) in statement.items.iter().enumerate() {
        outer_items[i] = match item {
            SelectItem::Expr { expression, alias } => SelectItem::Expr {
                expression: rewrite_grouped_expr(expression, &context, arena)?,
                // The rewritten expression would otherwise rename the output
                // column (`?g0`); pin the original name.
                alias: Some(alias.unwrap_or(crate::sql::exec::derived_name(expression))),
            },
            SelectItem::RecordStar(expression) => {
                SelectItem::RecordStar(rewrite_grouped_expr(expression, &context, arena)?)
            }
            other => *other,
        };
    }
    let mut outer_order = [OrderBy {
        expression: &Expr::Null,
        descending: false,
        nulls_first: false,
    }; MAX_PROJ];
    for (i, ob) in statement.order_by.iter().enumerate() {
        // Ordinals resolve against the (unchanged) select list; expressions
        // rewrite like the items.
        let expression = if matches!(ob.expression, Expr::Int(_)) {
            ob.expression
        } else {
            rewrite_grouped_expr(ob.expression, &context, arena)?
        };
        outer_order[i] = OrderBy { expression, ..*ob };
    }
    let from = FromClause {
        base: TableRef {
            schema: None,
            table: "",
            alias: Some(super::GROUPED_WINDOW_SOURCE),
            subquery: Some(inner),
            func_args: None,
            func_argument_names: &[],
            func_variadic: false,
            func_source_position: crate::sql::ast::SourcePosition::UNKNOWN,
            rows_from: None,
            col_alias: None,
            inheritance: crate::sql::ast::RelationInheritance::Descendants,
            sample: None,
            cte: None,
            with_ordinality: false,
            lateral: false,
            authorization_role: None,
            bound_table: None,
            view_access: None,
            join_members: None,
        },
        joins: &[],
    };
    let outer = Select {
        items: arena
            .alloc_slice_copy(&outer_items[..statement.items.len()])
            .map_err(|_| arena_full())?,
        distinct: statement.distinct,
        distinct_on: &[],
        windows: &[],
        from: Some(from),
        where_clause: None,
        group_by: &[],
        grouping_set_quantifier: crate::sql::ast::GroupingSetQuantifier::All,
        grouping_sets: &[],
        having: None,
        order_by: arena
            .alloc_slice_copy(&outer_order[..statement.order_by.len()])
            .map_err(|_| arena_full())?,
        limit: statement.limit,
        offset: statement.offset,
        with_ties: statement.with_ties,
        with: &[],
        set_body: None,
        locking: &[],
        written: crate::sql::ast::WrittenQuery::PLAIN,
        minmax_subquery: None,
        instrument_origin: None,
        cursor_fraction: statement.cursor_fraction,
    };
    Ok(&*arena.alloc(outer).map_err(|_| arena_full())?)
}

/// Evaluates a ROWS/GROUPS frame offset to a non-negative count.
#[allow(clippy::too_many_arguments)]
fn frame_offset_count<'a>(
    e: &'a Expr<'a>,
    scope: &QueryScope<'a>,
    rows: &[&'a [Datum<'a>]],
    offs: &[usize],
    row_index: usize,
    starting: bool,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
) -> Result<usize, SqlError> {
    let r = window_row(scope, rows[row_index], offs);
    let v = eval_full(e, arena, params, &r, hooks)?;
    let n = match v {
        Datum::Int4(x) => x as i64,
        Datum::Int8(x) => x,
        _ => {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "frame offset must be an integer"
            ));
        }
    };
    if n < 0 {
        return Err(sql_err!(
            crate::sql::eval::sqlstate::INVALID_PRECEDING_OR_FOLLOWING_SIZE,
            "frame {} offset must not be negative",
            if starting { "starting" } else { "ending" }
        ));
    }
    Ok(n as usize)
}

/// Whether a RANGE offset value is negative (PostgreSQL rejects it with
/// 22013, "invalid preceding or following size in window function").
fn range_offset_negative(v: &Datum) -> bool {
    match v {
        Datum::Int4(x) => *x < 0,
        Datum::Int8(x) => *x < 0,
        Datum::Float4(x) => *x < 0.0,
        Datum::Float8(x) => *x < 0.0,
        Datum::Numeric(n) => n.is_negative(),
        Datum::Interval(iv) => iv.months < 0 || iv.days < 0 || iv.micros < 0,
        _ => false,
    }
}

/// The inclusive row-index range (into the sorted partition `p[..m]`) an
/// explicit frame selects for the row at sorted position `j`; None when the
/// frame is empty. Bound semantics verified against PostgreSQL 18.4.
#[allow(clippy::too_many_arguments)]
fn frame_range<'a>(
    storage: &Storage,
    txid: u32,
    frame: &WindowFrame<'a>,
    ord: &[OrderBy<'a>],
    scope: &QueryScope<'a>,
    rows: &[&'a [Datum<'a>]],
    offs: &[usize],
    p: &[usize],
    j: usize,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Option<(usize, usize)>, SqlError> {
    let m = p.len();
    // Peers under the window ORDER BY (every row is a peer with no ORDER BY).
    let is_peer = |a: usize, b: usize| -> Result<bool, SqlError> {
        ord.iter().try_fold(true, |acc, o| {
            Ok::<bool, SqlError>(
                acc && {
                    let ra = window_row(scope, rows[p[a]], offs);
                    let va = eval_full(o.expression, arena, params, &ra, hooks)?;
                    let rb = window_row(scope, rows[p[b]], offs);
                    let vb = eval_full(o.expression, arena, params, &rb, hooks)?;
                    match (va.is_null(), vb.is_null()) {
                        (true, true) => true,
                        (true, false) | (false, true) => false,
                        (false, false) => compare_datums_collated(
                            storage,
                            txid,
                            scope.expression_collation(storage, arena, o.expression)?,
                            &va,
                            &vb,
                        )?
                        .is_eq(),
                    }
                },
            )
        })
    };
    let peer_start = |from: usize| -> Result<usize, SqlError> {
        let mut s = from;
        while s > 0 && is_peer(s - 1, from)? {
            s -= 1;
        }
        Ok(s)
    };
    let peer_end = |from: usize| -> Result<usize, SqlError> {
        let mut e = from;
        while e + 1 < m && is_peer(e + 1, from)? {
            e += 1;
        }
        Ok(e)
    };

    // RANGE with a value offset compares the single ORDER BY key.
    let range_edge = |bound: &FrameBound<'a>, starting: bool| -> Result<isize, SqlError> {
        let (offset_expr, preceding) = match bound {
            FrameBound::UnboundedPreceding => return Ok(0),
            FrameBound::UnboundedFollowing => return Ok(m as isize - 1),
            FrameBound::CurrentRow => {
                return Ok(if starting {
                    peer_start(j)? as isize
                } else {
                    peer_end(j)? as isize
                });
            }
            FrameBound::Preceding(e) => (*e, true),
            FrameBound::Following(e) => (*e, false),
        };
        if ord.len() != 1 {
            return Err(sql_err!(
                sqlstate::WINDOWING_ERROR,
                "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column"
            ));
        }
        let o = &ord[0];
        let key_of = |i: usize| -> Result<Datum<'a>, SqlError> {
            let r = window_row(scope, rows[p[i]], offs);
            eval_full(o.expression, arena, params, &r, hooks)
        };
        let r = window_row(scope, rows[p[j]], offs);
        let off = eval_full(offset_expr, arena, params, &r, hooks)?;
        if range_offset_negative(&off) {
            return Err(sql_err!(
                crate::sql::eval::sqlstate::INVALID_PRECEDING_OR_FOLLOWING_SIZE,
                "invalid preceding or following size in window function"
            ));
        }
        let key_j = key_of(j)?;
        // A NULL current key frames its peer group (nulls are peers).
        if key_j.is_null() {
            return Ok(if starting {
                peer_start(j)? as isize
            } else {
                peer_end(j)? as isize
            });
        }
        // The frame edge value: preceding moves against the sort direction.
        let towards_smaller = preceding != o.descending;
        let op = if towards_smaller {
            BinaryOp::Sub
        } else {
            BinaryOp::Add
        };
        let edge = crate::sql::eval::arithmetic(op, key_j, off, false, false, arena)?;
        // In-frame: key between edge and key_j (inclusive), in sort order.
        let in_frame = |i: usize| -> Result<bool, SqlError> {
            let k = key_of(i)?;
            if k.is_null() {
                return Ok(false);
            }
            let c = compare_datums_collated(
                storage,
                txid,
                scope.expression_collation(storage, arena, o.expression)?,
                &k,
                &edge,
            )?;
            Ok(if towards_smaller {
                c.is_ge()
            } else {
                c.is_le()
            })
        };
        if starting {
            // First row (scanning forward) inside the frame edge.
            for i in 0..m {
                let k = key_of(i)?;
                if k.is_null() {
                    continue;
                }
                let c = compare_datums_collated(
                    storage,
                    txid,
                    scope.expression_collation(storage, arena, o.expression)?,
                    &k,
                    &edge,
                )?;
                let inside = if preceding {
                    in_frame(i)?
                } else {
                    // Starting FOLLOWING: first row at/after the edge in sort
                    // direction.
                    if o.descending { c.is_le() } else { c.is_ge() }
                };
                let _ = c;
                if inside {
                    return Ok(i as isize);
                }
            }
            Ok(m as isize)
        } else {
            // Last row (scanning backward) inside the frame edge.
            for i in (0..m).rev() {
                let k = key_of(i)?;
                if k.is_null() {
                    continue;
                }
                let c = compare_datums_collated(
                    storage,
                    txid,
                    scope.expression_collation(storage, arena, o.expression)?,
                    &k,
                    &edge,
                )?;
                let inside = if preceding {
                    // Ending PRECEDING: last row at/before the edge.
                    if o.descending { c.is_ge() } else { c.is_le() }
                } else {
                    in_frame(i)?
                };
                let _ = c;
                if inside {
                    return Ok(i as isize);
                }
            }
            Ok(-1)
        }
    };

    let (start, end): (isize, isize) = match frame.units {
        FrameUnits::Rows => {
            let s: isize = match &frame.start {
                FrameBound::UnboundedPreceding => 0,
                FrameBound::Preceding(e) => {
                    j as isize
                        - frame_offset_count(
                            e, scope, rows, offs, p[j], true, arena, params, hooks,
                        )? as isize
                }
                FrameBound::CurrentRow => j as isize,
                FrameBound::Following(e) => {
                    j as isize
                        + frame_offset_count(
                            e, scope, rows, offs, p[j], true, arena, params, hooks,
                        )? as isize
                }
                FrameBound::UnboundedFollowing => unreachable!("rejected at parse"),
            };
            let e: isize = match &frame.end {
                FrameBound::UnboundedPreceding => unreachable!("rejected at parse"),
                FrameBound::Preceding(e) => {
                    j as isize
                        - frame_offset_count(
                            e, scope, rows, offs, p[j], false, arena, params, hooks,
                        )? as isize
                }
                FrameBound::CurrentRow => j as isize,
                FrameBound::Following(e) => {
                    j as isize
                        + frame_offset_count(
                            e, scope, rows, offs, p[j], false, arena, params, hooks,
                        )? as isize
                }
                FrameBound::UnboundedFollowing => m as isize - 1,
            };
            (s, e)
        }
        FrameUnits::Groups => {
            if ord.is_empty() {
                return Err(sql_err!(
                    sqlstate::WINDOWING_ERROR,
                    "GROUPS mode requires an ORDER BY clause"
                ));
            }
            // This row's peer-group index (groups counted from the front).
            let gj = {
                let mut g = 0usize;
                let mut i = 0usize;
                while i < j {
                    if !is_peer(i, i + 1)? {
                        g += 1;
                    }
                    i += 1;
                }
                g
            };
            let group_start = |target: isize| -> Result<Option<usize>, SqlError> {
                if target < 0 {
                    return Ok(Some(0));
                }
                let mut g = 0usize;
                let mut i = 0usize;
                loop {
                    if g == target as usize {
                        return Ok(Some(i));
                    }
                    // advance to next group
                    let e = peer_end(i)?;
                    if e + 1 >= m {
                        return Ok(None);
                    }
                    i = e + 1;
                    g += 1;
                }
            };
            let group_end = |target: isize| -> Result<Option<usize>, SqlError> {
                if target < 0 {
                    return Ok(None);
                }
                match group_start(target)? {
                    Some(i) => Ok(Some(peer_end(i)?)),
                    None => Ok(Some(m - 1)),
                }
            };
            let s: isize = match &frame.start {
                FrameBound::UnboundedPreceding => 0,
                FrameBound::Preceding(e) => {
                    let k =
                        frame_offset_count(e, scope, rows, offs, p[j], true, arena, params, hooks)?;
                    group_start(gj as isize - k as isize)?.unwrap_or(0) as isize
                }
                FrameBound::CurrentRow => peer_start(j)? as isize,
                FrameBound::Following(e) => {
                    let k =
                        frame_offset_count(e, scope, rows, offs, p[j], true, arena, params, hooks)?;
                    match group_start(gj as isize + k as isize)? {
                        Some(x) => x as isize,
                        None => m as isize, // past the last group: empty
                    }
                }
                FrameBound::UnboundedFollowing => unreachable!("rejected at parse"),
            };
            let e: isize = match &frame.end {
                FrameBound::UnboundedPreceding => unreachable!("rejected at parse"),
                FrameBound::Preceding(e) => {
                    let k = frame_offset_count(
                        e, scope, rows, offs, p[j], false, arena, params, hooks,
                    )?;
                    match group_end(gj as isize - k as isize)? {
                        Some(x) => x as isize,
                        None => -1, // before the first group: empty
                    }
                }
                FrameBound::CurrentRow => peer_end(j)? as isize,
                FrameBound::Following(e) => {
                    let k = frame_offset_count(
                        e, scope, rows, offs, p[j], false, arena, params, hooks,
                    )?;
                    group_end(gj as isize + k as isize)?.map_or(m as isize - 1, |x| x as isize)
                }
                FrameBound::UnboundedFollowing => m as isize - 1,
            };
            (s, e)
        }
        FrameUnits::Range => {
            let uses_offset = matches!(
                (&frame.start, &frame.end),
                (FrameBound::Preceding(_) | FrameBound::Following(_), _)
                    | (_, FrameBound::Preceding(_) | FrameBound::Following(_))
            );
            if uses_offset && ord.is_empty() {
                return Err(sql_err!(
                    sqlstate::WINDOWING_ERROR,
                    "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column"
                ));
            }
            (
                range_edge(&frame.start, true)?,
                range_edge(&frame.end, false)?,
            )
        }
    };
    let start = start.max(0);
    let end = end.min(m as isize - 1);
    if start > end || start >= m as isize || end < 0 {
        return Ok(None);
    }
    Ok(Some((start as usize, end as usize)))
}

#[allow(clippy::too_many_arguments)]
fn window_keys_equal<'a>(
    storage: &Storage,
    txid: u32,
    expressions: &[&Expr<'a>],
    scope: &QueryScope<'a>,
    rows: &[&'a [Datum<'a>]],
    offsets: &[usize],
    left: usize,
    right: usize,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
) -> Result<bool, SqlError> {
    // The key values a comparison computes die with it.
    let mark = arena.mark();
    let equal = (|| {
        for expression in expressions {
            let left_row = window_row(scope, rows[left], offsets);
            let left_value = eval_full(expression, arena, params, &left_row, hooks)?;
            let right_row = window_row(scope, rows[right], offsets);
            let right_value = eval_full(expression, arena, params, &right_row, hooks)?;
            if !matches!((left_value.is_null(), right_value.is_null()), (true, true))
                && (left_value.is_null()
                    || right_value.is_null()
                    || !compare_datums_collated(
                        storage,
                        txid,
                        scope.expression_collation(storage, arena, expression)?,
                        &left_value,
                        &right_value,
                    )?
                    .is_eq())
            {
                return Ok(false);
            }
        }
        Ok(true)
    })();
    // SAFETY: only the boolean escapes the values allocated since `mark`.
    unsafe { arena.rewind_to(mark) };
    equal
}

/// The current row's peer-group bounds (sorted-partition indices) under the
/// window ORDER BY; the row alone when there is no ORDER BY.
#[allow(clippy::too_many_arguments)]
fn peer_bounds<'a>(
    storage: &Storage,
    txid: u32,
    ord: &[OrderBy<'a>],
    scope: &QueryScope<'a>,
    rows: &[&'a [Datum<'a>]],
    offs: &[usize],
    p: &[usize],
    j: usize,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(usize, usize), SqlError> {
    if ord.is_empty() {
        // No ORDER BY: every partition row is a peer.
        return Ok((0, p.len() - 1));
    }
    let is_peer = |a: usize, b: usize| -> Result<bool, SqlError> {
        ord.iter().try_fold(true, |acc, o| {
            Ok::<bool, SqlError>(
                acc && {
                    let ra = window_row(scope, rows[p[a]], offs);
                    let va = eval_full(o.expression, arena, params, &ra, hooks)?;
                    let rb = window_row(scope, rows[p[b]], offs);
                    let vb = eval_full(o.expression, arena, params, &rb, hooks)?;
                    match (va.is_null(), vb.is_null()) {
                        (true, true) => true,
                        (true, false) | (false, true) => false,
                        (false, false) => compare_datums_collated(
                            storage,
                            txid,
                            scope.expression_collation(storage, arena, o.expression)?,
                            &va,
                            &vb,
                        )?
                        .is_eq(),
                    }
                },
            )
        })
    };
    let mut s = j;
    while s > 0 && is_peer(s - 1, j)? {
        s -= 1;
    }
    let mut e = j;
    while e + 1 < p.len() && is_peer(e + 1, j)? {
        e += 1;
    }
    Ok((s, e))
}

/// Whether sorted-partition index `i` is removed from row `j`'s frame by the
/// frame's EXCLUDE clause (`peers` = row `j`'s peer-group bounds).
fn frame_excludes(
    exclusion: crate::sql::ast::FrameExclusion,
    j: usize,
    peers: (usize, usize),
    i: usize,
) -> bool {
    use crate::sql::ast::FrameExclusion::*;
    match exclusion {
        NoOthers => false,
        CurrentRow => i == j,
        Group => i >= peers.0 && i <= peers.1,
        Ties => i != j && i >= peers.0 && i <= peers.1,
    }
}

/// Computes one window function's value for every materialized row, returned as
/// a slice indexed by materialized-row order.
#[allow(clippy::too_many_arguments, clippy::needless_range_loop)]
fn compute_window<'a>(
    storage: &Storage,
    txid: u32,
    node: &'a Expr<'a>,
    rows: &[&'a [Datum<'a>]],
    scope: &QueryScope<'a>,
    offs: &[usize],
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
    // The rows in the order the window's sort returned them, ties as
    // PostgreSQL's tuplesort left them; without it the rows are in the
    // window's order only by their keys.
    sequence: Option<&[usize]>,
) -> Result<&'a [Datum<'a>], SqlError> {
    // Outer references, such as PL/pgSQL variables, read the caller's row.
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
    let Expr::Call {
        name,
        args,
        over: Some(spec),
        ..
    } = node
    else {
        return Err(sql_err!(sqlstate::INTERNAL_ERROR, "not a window function"));
    };
    let builtin_name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    let name = &builtin_name;
    let n = rows.len();
    let out = arena
        .alloc_slice_with(n, |_| Datum::Null)
        .map_err(|_| arena_full())?;

    // Assign each row a partition id by comparing PARTITION BY keys.
    let group_of = arena
        .alloc_slice_with(n, |_| 0usize)
        .map_err(|_| arena_full())?;
    let reps = arena
        .alloc_slice_with(n, |_| 0usize)
        .map_err(|_| arena_full())?;
    let mut n_groups = 0usize;
    for i in 0..n {
        let mut gid = None;
        for g in 0..n_groups {
            if window_keys_equal(
                storage,
                txid,
                spec.partition_by,
                scope,
                rows,
                offs,
                i,
                reps[g],
                arena,
                params,
                hooks,
            )? {
                gid = Some(g);
                break;
            }
        }
        match gid {
            Some(g) => group_of[i] = g,
            None => {
                reps[n_groups] = i;
                group_of[i] = n_groups;
                n_groups += 1;
            }
        }
    }

    let is_ranking = matches!(
        *name,
        "row_number" | "rank" | "dense_rank" | "percent_rank" | "cume_dist"
    );
    let is_offset = matches!(*name, "lag" | "lead");

    let part = arena
        .alloc_slice_with(n, |_| 0usize)
        .map_err(|_| arena_full())?;
    for g in 0..n_groups {
        // Collect this partition's row indices, then sort by ORDER BY.
        let mut m = 0usize;
        for k in 0..n {
            let i = sequence.map_or(k, |sequence| sequence[k]);
            if group_of[i] == g {
                part[m] = i;
                m += 1;
            }
        }
        let ord = &spec.order_by;
        if !ord.is_empty() && sequence.is_none() {
            // Insertion sort (stable) by the ORDER BY keys — partitions are
            // small and this avoids a fallible comparator.
            for x in 1..m {
                let mut y = x;
                while y > 0 {
                    let c = cmp_order(
                        ord,
                        scope,
                        rows,
                        offs,
                        part[y - 1],
                        part[y],
                        arena,
                        params,
                        hooks,
                        storage,
                        txid,
                    )?;
                    if c == core::cmp::Ordering::Greater {
                        part.swap(y - 1, y);
                        y -= 1;
                    } else {
                        break;
                    }
                }
            }
        }
        let p = &part[..m];

        if is_ranking {
            // Peer flags on the sorted partition: `same[j]` means row `p[j]`
            // ties `p[j-1]` on the ORDER BY keys (with no ORDER BY the whole
            // partition is one peer group). `rank`/`percent_rank`/`cume_dist`
            // all read from these boundaries.
            let same = arena
                .alloc_slice_with(m, |_| false)
                .map_err(|_| arena_full())?;
            for j in 1..m {
                same[j] = spec.order_by.iter().try_fold(true, |acc, o| {
                    Ok::<bool, SqlError>(
                        acc && {
                            let ra = window_row(scope, rows[p[j - 1]], offs);
                            let va = eval_full(
                                o.expression,
                                arena,
                                params,
                                &super::Chained { inner: &ra, outer },
                                hooks,
                            )?;
                            let rb = window_row(scope, rows[p[j]], offs);
                            let vb = eval_full(
                                o.expression,
                                arena,
                                params,
                                &super::Chained { inner: &rb, outer },
                                hooks,
                            )?;
                            match (va.is_null(), vb.is_null()) {
                                (true, true) => true,
                                (true, false) | (false, true) => false,
                                (false, false) => compare_datums_collated(
                                    storage,
                                    txid,
                                    scope.expression_collation(storage, arena, o.expression)?,
                                    &va,
                                    &vb,
                                )?
                                .is_eq(),
                            }
                        },
                    )
                })?;
            }
            let mut rank = 1i64;
            let mut dense = 1i64;
            for j in 0..m {
                if j > 0 && !same[j] {
                    rank = j as i64 + 1;
                    dense += 1;
                }
                out[p[j]] = match *name {
                    "row_number" => Datum::Int8(j as i64 + 1),
                    "rank" => Datum::Int8(rank),
                    "dense_rank" => Datum::Int8(dense),
                    // percent_rank: (rank - 1) / (rows - 1); a lone row is 0.
                    "percent_rank" => Datum::Float8(if m <= 1 {
                        0.0
                    } else {
                        (rank - 1) as f64 / (m as f64 - 1.0)
                    }),
                    // cume_dist: fraction of rows at or before this peer group
                    // (the peer group's last index, one-based, over the count).
                    _ => {
                        let mut end = j;
                        while end + 1 < m && same[end + 1] {
                            end += 1;
                        }
                        Datum::Float8((end + 1) as f64 / m as f64)
                    }
                };
            }
        } else if is_offset {
            let sign: isize = if *name == "lag" { -1 } else { 1 };
            let offset: isize = if args.len() >= 2 {
                let r = window_row(scope, rows[p[0]], offs);
                match eval_full(
                    args[1],
                    arena,
                    params,
                    &super::Chained { inner: &r, outer },
                    hooks,
                )? {
                    Datum::Int4(v) => v as isize,
                    Datum::Int8(v) => v as isize,
                    _ => 1,
                }
            } else {
                1
            };
            for j in 0..m {
                let src = j as isize + sign * offset;
                out[p[j]] = if src >= 0 && (src as usize) < m {
                    let r = window_row(scope, rows[p[src as usize]], offs);
                    eval_full(
                        args[0],
                        arena,
                        params,
                        &super::Chained { inner: &r, outer },
                        hooks,
                    )?
                } else if args.len() >= 3 {
                    let r = window_row(scope, rows[p[j]], offs);
                    eval_full(
                        args[2],
                        arena,
                        params,
                        &super::Chained { inner: &r, outer },
                        hooks,
                    )?
                } else {
                    Datum::Null
                };
            }
        } else if let Some(frame) = &spec.frame
            && matches!(*name, "first_value" | "last_value" | "nth_value")
        {
            // Value functions over an explicit frame: per row, the value at
            // the frame's start / end / nth position (NULL on an empty or
            // too-short frame).
            for j in 0..m {
                let range = frame_range(
                    storage,
                    txid,
                    frame,
                    spec.order_by,
                    scope,
                    rows,
                    offs,
                    p,
                    j,
                    arena,
                    params,
                    hooks,
                )?;
                let peers = if frame.exclusion == crate::sql::ast::FrameExclusion::NoOthers {
                    (j, j)
                } else {
                    peer_bounds(
                        storage,
                        txid,
                        spec.order_by,
                        scope,
                        rows,
                        offs,
                        p,
                        j,
                        arena,
                        params,
                        hooks,
                    )?
                };
                let excluded = |i: usize| frame_excludes(frame.exclusion, j, peers, i);
                out[p[j]] = match (range, *name) {
                    (None, _) => Datum::Null,
                    (Some((fs, fe)), "first_value") => match (fs..=fe).find(|&i| !excluded(i)) {
                        Some(i) => {
                            let r = window_row(scope, rows[p[i]], offs);
                            eval_full(
                                args[0],
                                arena,
                                params,
                                &super::Chained { inner: &r, outer },
                                hooks,
                            )?
                        }
                        None => Datum::Null,
                    },
                    (Some((fs, fe)), "last_value") => {
                        match (fs..=fe).rev().find(|&i| !excluded(i)) {
                            Some(i) => {
                                let r = window_row(scope, rows[p[i]], offs);
                                eval_full(
                                    args[0],
                                    arena,
                                    params,
                                    &super::Chained { inner: &r, outer },
                                    hooks,
                                )?
                            }
                            None => Datum::Null,
                        }
                    }
                    (Some((fs, fe)), _) => {
                        let r = window_row(scope, rows[p[j]], offs);
                        let nth = match eval_full(
                            args[1],
                            arena,
                            params,
                            &super::Chained { inner: &r, outer },
                            hooks,
                        )? {
                            Datum::Int4(v) => v as i64,
                            Datum::Int8(v) => v,
                            _ => 1,
                        };
                        let target = if nth >= 1 {
                            (fs..=fe).filter(|&i| !excluded(i)).nth(nth as usize - 1)
                        } else {
                            None
                        };
                        match target {
                            Some(i) => {
                                let r = window_row(scope, rows[p[i]], offs);
                                eval_full(
                                    args[0],
                                    arena,
                                    params,
                                    &super::Chained { inner: &r, outer },
                                    hooks,
                                )?
                            }
                            None => Datum::Null,
                        }
                    }
                };
            }
        } else if matches!(*name, "first_value" | "last_value" | "nth_value" | "ntile") {
            // Value/positional window functions over the default frame
            // (UNBOUNDED PRECEDING TO CURRENT ROW when there is an ORDER BY,
            // else the whole partition).
            let peer_end = |from: usize| -> Result<usize, SqlError> {
                // Index of the last row peered with `from` under the ORDER BY
                // (itself when there is no ORDER BY).
                if spec.order_by.is_empty() {
                    return Ok(m - 1);
                }
                let mut e = from;
                while e + 1 < m {
                    let same = spec.order_by.iter().try_fold(true, |acc, o| {
                        Ok::<bool, SqlError>(
                            acc && {
                                let ra = window_row(scope, rows[p[e]], offs);
                                let va = eval_full(
                                    o.expression,
                                    arena,
                                    params,
                                    &super::Chained { inner: &ra, outer },
                                    hooks,
                                )?;
                                let rb = window_row(scope, rows[p[e + 1]], offs);
                                let vb = eval_full(
                                    o.expression,
                                    arena,
                                    params,
                                    &super::Chained { inner: &rb, outer },
                                    hooks,
                                )?;
                                match (va.is_null(), vb.is_null()) {
                                    (true, true) => true,
                                    (true, false) | (false, true) => false,
                                    (false, false) => compare_datums_collated(
                                        storage,
                                        txid,
                                        scope.expression_collation(storage, arena, o.expression)?,
                                        &va,
                                        &vb,
                                    )?
                                    .is_eq(),
                                }
                            },
                        )
                    })?;
                    if same {
                        e += 1;
                    } else {
                        break;
                    }
                }
                Ok(e)
            };
            match *name {
                "ntile" => {
                    let buckets = {
                        let r = window_row(scope, rows[p[0]], offs);
                        match eval_full(
                            args[0],
                            arena,
                            params,
                            &super::Chained { inner: &r, outer },
                            hooks,
                        )? {
                            Datum::Int4(v) => v as i64,
                            Datum::Int8(v) => v,
                            _ => 1,
                        }
                    }
                    .max(1);
                    let base = m as i64 / buckets;
                    let larger = m as i64 % buckets; // first `larger` buckets get one extra row
                    let mut index = 0usize;
                    for bucket in 1..=buckets {
                        let size = base + if bucket <= larger { 1 } else { 0 };
                        for _ in 0..size {
                            out[p[index]] = Datum::Int8(bucket);
                            index += 1;
                        }
                    }
                }
                "first_value" => {
                    // Frame start is always the partition start.
                    let r = window_row(scope, rows[p[0]], offs);
                    let value = eval_full(
                        args[0],
                        arena,
                        params,
                        &super::Chained { inner: &r, outer },
                        hooks,
                    )?;
                    for &row_index in p {
                        out[row_index] = value;
                    }
                }
                "last_value" => {
                    // Frame end is the current row's peer-group end.
                    let mut j = 0usize;
                    while j < m {
                        let end = peer_end(j)?;
                        let r = window_row(scope, rows[p[end]], offs);
                        let value = eval_full(
                            args[0],
                            arena,
                            params,
                            &super::Chained { inner: &r, outer },
                            hooks,
                        )?;
                        for &row_index in &p[j..=end] {
                            out[row_index] = value;
                        }
                        j = end + 1;
                    }
                }
                _ => {
                    // nth_value(expr, n): the nth row of the frame (1-based from
                    // the frame start); NULL until the frame has reached it.
                    let nth = {
                        let r = window_row(scope, rows[p[0]], offs);
                        match eval_full(
                            args[1],
                            arena,
                            params,
                            &super::Chained { inner: &r, outer },
                            hooks,
                        )? {
                            Datum::Int4(v) => v as usize,
                            Datum::Int8(v) => v as usize,
                            _ => 1,
                        }
                    };
                    let nth_value = if nth >= 1 && nth <= m {
                        let r = window_row(scope, rows[p[nth - 1]], offs);
                        Some(eval_full(
                            args[0],
                            arena,
                            params,
                            &super::Chained { inner: &r, outer },
                            hooks,
                        )?)
                    } else {
                        None
                    };
                    let mut j = 0usize;
                    while j < m {
                        let end = peer_end(j)?;
                        // The frame includes rows p[0..=end]; nth is present iff
                        // nth-1 <= end.
                        let value = match nth_value {
                            Some(v) if nth >= 1 && nth - 1 <= end => v,
                            _ => Datum::Null,
                        };
                        for &row_index in &p[j..=end] {
                            out[row_index] = value;
                        }
                        j = end + 1;
                    }
                }
            }
        } else if let Some(frame) = &spec.frame {
            // Aggregate over an explicit frame: computed per row (an empty
            // frame aggregates zero rows — count 0, sum NULL).
            if frame.exclusion == crate::sql::ast::FrameExclusion::NoOthers {
                let mut moving_state = AggState::default();
                if moving_state.init_moving(node, storage, txid, aggregate_columns, arena)? {
                    let mut active: Option<(usize, usize)> = None;
                    for j in 0..m {
                        let range = frame_range(
                            storage,
                            txid,
                            frame,
                            spec.order_by,
                            scope,
                            rows,
                            offs,
                            p,
                            j,
                            arena,
                            params,
                            hooks,
                        )?;
                        let Some((start, end)) = range else {
                            moving_state = AggState::default();
                            let selected = moving_state.init_moving(
                                node,
                                storage,
                                txid,
                                aggregate_columns,
                                arena,
                            )?;
                            debug_assert!(selected);
                            active = None;
                            out[p[j]] = moving_state.finish(arena, hooks.catalog)?;
                            continue;
                        };
                        let mut rebuild = false;
                        if let Some((old_start, old_end)) = active {
                            if start < old_start || end < old_end {
                                rebuild = true;
                            } else {
                                let remove_end = start.min(old_end.saturating_add(1));
                                for index in old_start..remove_end {
                                    let row = window_row(scope, rows[p[index]], offs);
                                    if !moving_state.remove_moving(
                                        node,
                                        arena,
                                        params,
                                        &super::Chained { inner: &row, outer },
                                        hooks,
                                    )? {
                                        rebuild = true;
                                        break;
                                    }
                                }
                                if !rebuild {
                                    let add_start = if start > old_end {
                                        start
                                    } else {
                                        old_end.saturating_add(1)
                                    };
                                    for index in add_start..=end {
                                        let row = window_row(scope, rows[p[index]], offs);
                                        moving_state.update(
                                            node,
                                            arena,
                                            params,
                                            &super::Chained { inner: &row, outer },
                                            hooks,
                                        )?;
                                    }
                                }
                            }
                        } else {
                            for index in start..=end {
                                let row = window_row(scope, rows[p[index]], offs);
                                moving_state.update(
                                    node,
                                    arena,
                                    params,
                                    &super::Chained { inner: &row, outer },
                                    hooks,
                                )?;
                            }
                        }
                        if rebuild {
                            moving_state = AggState::default();
                            let selected = moving_state.init_moving(
                                node,
                                storage,
                                txid,
                                aggregate_columns,
                                arena,
                            )?;
                            debug_assert!(selected);
                            for index in start..=end {
                                let row = window_row(scope, rows[p[index]], offs);
                                moving_state.update(
                                    node,
                                    arena,
                                    params,
                                    &super::Chained { inner: &row, outer },
                                    hooks,
                                )?;
                            }
                        }
                        active = Some((start, end));
                        out[p[j]] = moving_state.finish(arena, hooks.catalog)?;
                    }
                    continue;
                }
            }
            for j in 0..m {
                let range = frame_range(
                    storage,
                    txid,
                    frame,
                    spec.order_by,
                    scope,
                    rows,
                    offs,
                    p,
                    j,
                    arena,
                    params,
                    hooks,
                )?;
                let peers = if frame.exclusion == crate::sql::ast::FrameExclusion::NoOthers {
                    (j, j)
                } else {
                    peer_bounds(
                        storage,
                        txid,
                        spec.order_by,
                        scope,
                        rows,
                        offs,
                        p,
                        j,
                        arena,
                        params,
                        hooks,
                    )?
                };
                let mut st = AggState::default();
                st.init(node, storage, txid, aggregate_columns, arena)?;
                if let Some((fs, fe)) = range {
                    for i in fs..=fe {
                        if frame_excludes(frame.exclusion, j, peers, i) {
                            continue;
                        }
                        let r = window_row(scope, rows[p[i]], offs);
                        st.update(
                            node,
                            arena,
                            params,
                            &super::Chained { inner: &r, outer },
                            hooks,
                        )?;
                    }
                }
                out[p[j]] = st.finish(arena, hooks.catalog)?;
            }
        } else {
            // Aggregate window function. Default frame:
            //  - no ORDER BY: the whole partition (same value for every row);
            //  - with ORDER BY: RANGE UNBOUNDED PRECEDING TO CURRENT ROW, i.e.
            //    a running aggregate where peers (equal ORDER BY keys) share the
            //    value at the end of their peer group.
            if spec.order_by.is_empty() {
                let mut st = AggState::default();
                st.init(node, storage, txid, aggregate_columns, arena)?;
                for &ri in p {
                    let r = window_row(scope, rows[ri], offs);
                    st.update(
                        node,
                        arena,
                        params,
                        &super::Chained { inner: &r, outer },
                        hooks,
                    )?;
                }
                let v = st.finish(arena, hooks.catalog)?;
                for &ri in p {
                    out[ri] = v;
                }
            } else {
                // Peer-group boundaries, then recompute the running aggregate at
                // each boundary and assign it to the whole peer group.
                let mut j = 0usize;
                while j < m {
                    let mut e = j;
                    while e + 1 < m {
                        let same = spec.order_by.iter().try_fold(true, |acc, o| {
                            Ok::<bool, SqlError>(
                                acc && {
                                    let ra = window_row(scope, rows[p[e]], offs);
                                    let va = eval_full(
                                        o.expression,
                                        arena,
                                        params,
                                        &super::Chained { inner: &ra, outer },
                                        hooks,
                                    )?;
                                    let rb = window_row(scope, rows[p[e + 1]], offs);
                                    let vb = eval_full(
                                        o.expression,
                                        arena,
                                        params,
                                        &super::Chained { inner: &rb, outer },
                                        hooks,
                                    )?;
                                    match (va.is_null(), vb.is_null()) {
                                        (true, true) => true,
                                        (true, false) | (false, true) => false,
                                        (false, false) => compare_datums_collated(
                                            storage,
                                            txid,
                                            scope.expression_collation(
                                                storage,
                                                arena,
                                                o.expression,
                                            )?,
                                            &va,
                                            &vb,
                                        )?
                                        .is_eq(),
                                    }
                                },
                            )
                        })?;
                        if same {
                            e += 1;
                        } else {
                            break;
                        }
                    }
                    // Frame is p[0..=e]; aggregate and assign to peers p[j..=e].
                    let mut st = AggState::default();
                    st.init(node, storage, txid, aggregate_columns, arena)?;
                    for &ri in &p[..=e] {
                        let r = window_row(scope, rows[ri], offs);
                        st.update(
                            node,
                            arena,
                            params,
                            &super::Chained { inner: &r, outer },
                            hooks,
                        )?;
                    }
                    let v = st.finish(arena, hooks.catalog)?;
                    for &ri in &p[j..=e] {
                        out[ri] = v;
                    }
                    j = e + 1;
                }
            }
        }
    }
    Ok(&*out)
}

/// Resolves one ORDER BY key's direction given both decoded values.
fn order_by_key<'a>(
    storage: &Storage,
    txid: u32,
    collation: Collation,
    va: &Datum<'a>,
    vb: &Datum<'a>,
    o: &OrderBy<'a>,
) -> Result<core::cmp::Ordering, SqlError> {
    use core::cmp::Ordering;
    let base = match (va.is_null(), vb.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => {
            if o.nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (false, true) => {
            if o.nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (false, false) => compare_datums_collated(storage, txid, collation, va, vb)?,
    };
    Ok(if o.descending && !va.is_null() && !vb.is_null() {
        base.reverse()
    } else {
        base
    })
}

/// Compares two rows by a window ORDER BY spec (ASC/DESC, NULLS FIRST/LAST).
#[allow(clippy::too_many_arguments)]
fn cmp_order<'a>(
    ord: &[OrderBy<'a>],
    scope: &QueryScope<'a>,
    rows: &[&'a [Datum<'a>]],
    offs: &[usize],
    a: usize,
    b: usize,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    storage: &Storage,
    txid: u32,
) -> Result<core::cmp::Ordering, SqlError> {
    use core::cmp::Ordering;
    // The key values a comparison computes die with it.
    let mark = arena.mark();
    let compared = (|| {
        for o in ord {
            let ra = window_row(scope, rows[a], offs);
            let va = eval_full(o.expression, arena, params, &ra, hooks)?;
            let rb = window_row(scope, rows[b], offs);
            let vb = eval_full(o.expression, arena, params, &rb, hooks)?;
            let c = order_by_key(
                storage,
                txid,
                scope.expression_collation(storage, arena, o.expression)?,
                &va,
                &vb,
                o,
            )?;
            if c != Ordering::Equal {
                return Ok(c);
            }
        }
        Ok(Ordering::Equal)
    })();
    // SAFETY: only the ordering escapes the values allocated since `mark`.
    unsafe { arena.rewind_to(mark) };
    compared
}

/// One window's row order: its PARTITION BY keys, then its ORDER BY keys, a
/// repeated key kept once. A partition key the window's `ORDER BY` also names
/// takes that key's direction (`transformGroupClause` reuses the ordering
/// clause), the others ascend with NULLs last.
pub(crate) fn window_sort_keys<'a>(
    spec: &WindowSpec<'a>,
    arena: &'a Arena,
) -> Result<&'a [OrderBy<'a>], SqlError> {
    let keys = arena
        .alloc_slice_with(spec.partition_by.len() + spec.order_by.len(), |_| OrderBy {
            expression: &Expr::Null,
            descending: false,
            nulls_first: false,
        })
        .map_err(|_| arena_full())?;
    let mut n = 0usize;
    let partition = spec.partition_by.iter().map(|&expression| {
        spec.order_by
            .iter()
            .find(|order| *order.expression == *expression)
            .copied()
            .unwrap_or(OrderBy {
                expression,
                descending: false,
                nulls_first: false,
            })
    });
    for key in partition.chain(spec.order_by.iter().copied()) {
        if !keys[..n].contains(&key) {
            keys[n] = key;
            n += 1;
        }
    }
    Ok(&keys[..n])
}

/// A window function whose support function frees its window clause's
/// frame (`SupportRequestOptimizeWindowClause`): the clause then runs `ROWS
/// UNBOUNDED PRECEDING` when every function of it is one.
pub(crate) fn frame_independent(node: &Expr<'_>) -> bool {
    let Expr::Call { name, .. } = node else {
        return false;
    };
    [
        "row_number",
        "rank",
        "dense_rank",
        "percent_rank",
        "cume_dist",
        "ntile",
    ]
    .iter()
    .any(|function| name.eq_ignore_ascii_case(function))
}

pub(crate) fn window_spec<'a>(node: &'a Expr<'a>) -> Result<&'a WindowSpec<'a>, SqlError> {
    match node {
        Expr::Call {
            over: Some(spec), ..
        } => Ok(spec),
        _ => Err(sql_err!(sqlstate::INTERNAL_ERROR, "not a window function")),
    }
}

/// The windows in the order PostgreSQL evaluates them, as indices into
/// `win_nodes`. Its planner numbers each distinct sort expression as the
/// query's ORDER BY, DISTINCT and then each window (ORDER BY before PARTITION
/// BY keys) first use it, and sorts the windows by their keys' numbers,
/// highest first, a descending key before an ascending one and NULLs first
/// before last, a longer key list before its prefix. Each window sorts its
/// input stably by [`window_sort_keys`], so without a query ORDER BY rows
/// leave in the last window's order, ties in the earlier windows' order.
/// The `WINDOW` clause's definitions are numbered first, then inline
/// specifications in select-list order.
pub(crate) fn window_sort_chain<'a>(
    statement: &'a Select<'a>,
    win_nodes: &[&'a Expr<'a>],
    arena: &'a Arena,
) -> Result<&'a [usize], SqlError> {
    let mut capacity = statement.order_by.len() + statement.items.len();
    capacity += statement.distinct_on.len();
    for &node in win_nodes {
        let spec = window_spec(node)?;
        capacity += spec.partition_by.len() + spec.order_by.len();
    }
    for spec in statement.windows {
        capacity += spec.partition_by.len() + spec.order_by.len();
    }
    let numbered = arena
        .alloc_slice_with(capacity, |_| &Expr::Null)
        .map_err(|_| arena_full())?;
    let mut count = 0usize;
    let mut number = |expression: &'a Expr<'a>| -> usize {
        match numbered[..count]
            .iter()
            .position(|&known| *known == *expression)
        {
            Some(index) => index,
            None => {
                numbered[count] = expression;
                count += 1;
                count - 1
            }
        }
    };
    let select_item = |expression: &'a Expr<'a>| -> &'a Expr<'a> {
        let item = match *expression {
            Expr::Int(ordinal) => usize::try_from(ordinal)
                .ok()
                .and_then(|ordinal| ordinal.checked_sub(1))
                .and_then(|index| statement.items.get(index)),
            Expr::Column {
                qualifier: None,
                name,
            } => statement.items.iter().find(|item| {
                matches!(item, SelectItem::Expr { alias: Some(alias), .. } if *alias == name)
            }),
            _ => None,
        };
        match item {
            Some(SelectItem::Expr { expression, .. }) => expression,
            _ => expression,
        }
    };
    for order in statement.order_by {
        number(select_item(order.expression));
    }
    if !statement.distinct_on.is_empty() {
        for &expression in statement.distinct_on {
            number(select_item(expression));
        }
    } else if statement.distinct {
        for item in statement.items {
            if let SelectItem::Expr { expression, .. } = item {
                number(expression);
            }
        }
    }
    let specs = statement
        .windows
        .iter()
        .copied()
        .map(Ok)
        .chain(win_nodes.iter().map(|&node| window_spec(node)));
    for spec in specs {
        let spec = spec?;
        for order in spec.order_by {
            number(order.expression);
        }
        for &expression in spec.partition_by {
            number(expression);
        }
    }
    let chain = arena
        .alloc_slice_with(win_nodes.len(), |index| index)
        .map_err(|_| arena_full())?;
    let numbers = arena
        .alloc_slice_with(win_nodes.len(), |_| &[] as &[(usize, bool, bool)])
        .map_err(|_| arena_full())?;
    for (index, &node) in win_nodes.iter().enumerate() {
        let keys = window_sort_keys(window_spec(node)?, arena)?;
        numbers[index] = arena
            .alloc_slice_with(keys.len(), |k| {
                let key = keys[k];
                (number(key.expression), key.descending, key.nulls_first)
            })
            .map_err(|_| arena_full())?;
    }
    let precedes = |a: &[(usize, bool, bool)], b: &[(usize, bool, bool)]| {
        for (x, y) in a.iter().zip(b) {
            if x != y {
                return (x.0, x.1, x.2) > (y.0, y.1, y.2);
            }
        }
        a.len() > b.len()
    };
    // A handful of windows: an allocation-free stable insertion sort.
    for i in 1..chain.len() {
        let mut j = i;
        while j > 0 && precedes(numbers[chain[j]], numbers[chain[j - 1]]) {
            chain.swap(j, j - 1);
            j -= 1;
        }
    }
    Ok(chain)
}

/// Counts the work of the window clauses below the last and of the sorts of
/// their inputs, each of which reads all `rows` once. Per window function,
/// `measured` gives how its rows were sorted and the bytes of rows its
/// window held; each clause reports its first function's.
fn count_window_clauses<'a>(
    statement: &'a Select<'a>,
    win_nodes: &[&'a Expr<'a>],
    rows: u64,
    measured: &[(instrument::SortSpace, usize, bool)],
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let windows = window_clauses(statement, win_nodes, arena)?;
    let last = windows.clauses.len().saturating_sub(1);
    for index in 0..windows.clauses.len() {
        let position = u16::try_from(index).unwrap_or(u16::MAX);
        let Some(&(sorted, held, disk)) = windows
            .of_node
            .iter()
            .position(|&clause| clause == index)
            .and_then(|node| measured.get(node))
        else {
            continue;
        };
        let sort = instrument::node(instrument::Role::WindowSort(position));
        {
            let _loop = sort.start();
            sort.rows(rows);
            sort.sorted(sorted);
        }
        let window = instrument::node(if index == last {
            instrument::Role::Window
        } else {
            instrument::Role::WindowAgg(position)
        });
        window.stored_space(disk, held);
        if index != last {
            let _loop = window.start();
            window.rows(rows);
        }
    }
    Ok(())
}

/// The windows of a query as PostgreSQL plans them: each window clause once,
/// in evaluation order (the bottom `WindowAgg` first).
pub(crate) struct WindowClauses<'a> {
    /// Per clause, its specification and its name: the `WINDOW` clause's,
    /// or none for an inline one.
    pub(crate) clauses: &'a [(&'a WindowSpec<'a>, Option<&'a str>)],
    /// Per window function of `win_nodes`, the clause computing it.
    pub(crate) of_node: &'a [usize],
}

/// Groups `win_nodes` into PostgreSQL's window clauses. A call `OVER name`
/// uses that `WINDOW` definition; an inline specification uses the first
/// earlier definition (the `WINDOW` clause's first, then inline ones) that
/// extends the same window and partitions, orders and frames rows alike.
pub(crate) fn window_clauses<'a>(
    statement: &'a Select<'a>,
    win_nodes: &[&'a Expr<'a>],
    arena: &'a Arena,
) -> Result<WindowClauses<'a>, SqlError> {
    let chain = window_sort_chain(statement, win_nodes, arena)?;
    // Every definition the parser keeps, in its order: the `WINDOW`
    // clause's, then each new inline one.
    let definitions = arena
        .alloc_slice_with(statement.windows.len() + win_nodes.len(), |_| {
            None::<(&WindowSpec<'a>, Option<&'a str>)>
        })
        .map_err(|_| arena_full())?;
    for (slot, &spec) in definitions.iter_mut().zip(statement.windows) {
        *slot = Some((spec, spec.name));
    }
    let mut defined = statement.windows.len();
    let definition_of = arena
        .alloc_slice_with(win_nodes.len(), |_| 0usize)
        .map_err(|_| arena_full())?;
    for (index, &node) in win_nodes.iter().enumerate() {
        let spec = window_spec(node)?;
        let found = definitions[..defined].iter().position(|definition| {
            let (held, name) = definition.expect("defined");
            match spec.name {
                Some(wanted) => name == Some(wanted),
                None => held.base == spec.base && *held == *spec,
            }
        });
        definition_of[index] = match found {
            Some(position) => position,
            None => {
                definitions[defined] = Some((spec, None));
                defined += 1;
                defined - 1
            }
        };
    }
    // The clauses in the order their first window function is evaluated.
    let clause_of_definition = arena
        .alloc_slice_with(defined, |_| None::<usize>)
        .map_err(|_| arena_full())?;
    let clauses = arena
        .alloc_slice_with(win_nodes.len(), |_| {
            None::<(&WindowSpec<'a>, Option<&'a str>)>
        })
        .map_err(|_| arena_full())?;
    let of_node = arena
        .alloc_slice_with(win_nodes.len(), |_| 0usize)
        .map_err(|_| arena_full())?;
    let mut count = 0usize;
    for &node in chain {
        let definition = definition_of[node];
        let clause = match clause_of_definition[definition] {
            Some(clause) => clause,
            None => {
                let (spec, name) = definitions[definition].expect("defined");
                // A `WINDOW` definition keeps its name; the call's own
                // specification holds the keys it was resolved with.
                clauses[count] = Some((window_spec(win_nodes[node])?, name.or(spec.name)));
                clause_of_definition[definition] = Some(count);
                count += 1;
                count - 1
            }
        };
        of_node[node] = clause;
    }
    let clauses = arena
        .alloc_slice_with(count, |index| clauses[index].expect("clause"))
        .map_err(|_| arena_full())?;
    Ok(WindowClauses { clauses, of_node })
}

/// The tuple of one window clause's input sort: the window input target and
/// the results of the clauses below it.
fn clause_input_tuple<'a>(
    clauses: &WindowClauses<'a>,
    target: &[super::window_figures::InputColumn<'a>],
    clause: usize,
    arena: &'a Arena,
) -> Result<&'a [super::window_figures::InputColumn<'a>], SqlError> {
    use super::window_figures::InputColumn;
    let below = clauses
        .of_node
        .iter()
        .filter(|&&held| held < clause)
        .count();
    let tuple = arena
        .alloc_slice_with(target.len() + below, |_| InputColumn::Result(0))
        .map_err(|_| arena_full())?;
    tuple[..target.len()].copy_from_slice(target);
    let mut at = target.len();
    for lower in 0..clause {
        for (node, _) in clauses
            .of_node
            .iter()
            .enumerate()
            .filter(|&(_, &held)| held == lower)
        {
            tuple[at] = InputColumn::Result(node);
            at += 1;
        }
    }
    Ok(tuple)
}

/// The accounting of the first window clause's input sort and the tuple it
/// holds, or `None` when that clause has no keys to sort by.
fn first_clause_sort<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    win_nodes: &[&'a Expr<'a>],
    arena: &'a Arena,
) -> Result<
    Option<(
        &'a [super::window_figures::InputColumn<'a>],
        super::window_figures::InputSort,
    )>,
    SqlError,
> {
    use super::window_figures as figures;
    let chain = window_sort_chain(statement, win_nodes, arena)?;
    let Some(&first) = chain.first() else {
        return Ok(None);
    };
    if window_sort_keys(window_spec(win_nodes[first])?, arena)?.is_empty() {
        return Ok(None);
    }
    let target = figures::input_target(scope, statement, win_nodes, arena)?;
    let clauses = window_clauses(statement, win_nodes, arena)?;
    let tuple = clause_input_tuple(&clauses, target, 0, arena)?;
    Ok(Some((tuple, figures::InputSort::new(tuple))))
}

/// Orders `order`, the rows in the order they reach a window clause's sort,
/// by `keys` with one `pg_qsort`.
#[allow(clippy::too_many_arguments)]
fn sort_clause_input<'a>(
    order: &mut [usize],
    keys: &[OrderBy<'a>],
    scope: &QueryScope<'a>,
    rows: &[&'a [Datum<'a>]],
    offs: &[usize],
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    storage: &Storage,
    txid: u32,
) -> Result<(), SqlError> {
    let start = arena.mark();
    let positions = arena
        .alloc_slice_with(order.len(), |at| order[at] as u32)
        .map_err(|_| arena_full())?;
    let mut compare = |left: u32, right: u32| {
        cmp_order(
            keys,
            scope,
            rows,
            offs,
            left as usize,
            right as usize,
            arena,
            params,
            hooks,
            storage,
            txid,
        )
    };
    crate::sql::pg_qsort::pg_tuplesort(positions, None, &mut compare)?;
    for (slot, &position) in order.iter_mut().zip(positions.iter()) {
        *slot = position as usize;
    }
    // SAFETY: nothing allocated since `start` outlives the sort.
    unsafe { arena.rewind_to(start) };
    Ok(())
}

/// PostgreSQL's figures for each window clause of the query, bottom first:
/// the sort of its input (which reads the rows in the order the clause below
/// returns them) and its partition buffer (which reads them sorted). Each
/// window function reports its clause's.
#[allow(clippy::too_many_arguments)]
fn window_figures<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    offs: &[usize],
    win_nodes: &[&'a Expr<'a>],
    rows: &[&'a [Datum<'a>]],
    win_vals: &[&'a [Datum<'a>]],
    sequences: &[&[usize]],
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
) -> Result<&'a [(instrument::SortSpace, usize, bool)], SqlError> {
    use super::window_figures as figures;
    let count = rows.len();
    let clauses = window_clauses(statement, win_nodes, arena)?;
    let target = figures::input_target(scope, statement, win_nodes, arena)?;
    let results = arena
        .alloc_slice_with(clauses.clauses.len(), |_| {
            (
                instrument::SortSpace {
                    method: instrument::SortMethod::Quicksort,
                    bytes: 0,
                },
                0usize,
                false,
            )
        })
        .map_err(|_| arena_full())?;
    // The rows in the order they reach the clause's sort.
    let order = arena
        .alloc_slice_with(count, |index| index)
        .map_err(|_| arena_full())?;
    let lengths = arena
        .alloc_slice_with(count, |_| 0usize)
        .map_err(|_| arena_full())?;
    let partition_lengths = arena
        .alloc_slice_with(count, |_| 0usize)
        .map_err(|_| arena_full())?;
    let partition_groups = arena
        .alloc_slice_with(count, |_| 0i64)
        .map_err(|_| arena_full())?;
    for (clause, &(spec, _)) in clauses.clauses.iter().enumerate() {
        let tuple = clause_input_tuple(&clauses, target, clause, arena)?;
        let mut members = ArenaList::new(arena);
        for (node, _) in clauses
            .of_node
            .iter()
            .enumerate()
            .filter(|&(_, &held)| held == clause)
        {
            members.push(win_nodes[node]).map_err(|_| arena_full())?;
        }
        let window = figures::shape(members.as_slice(), arena)?;
        let mut sort = figures::InputSort::new(tuple);
        for &row in order.iter() {
            let mark = arena.mark();
            let size = figures::row_size(
                super::postgres_memory::SizeSource { storage, txid },
                tuple,
                arena,
                |column| match *column {
                    figures::InputColumn::Column(table, index) => {
                        Ok(rows[row][offs[table] + index])
                    }
                    figures::InputColumn::Expression(expression) => {
                        let lookup = window_row(scope, rows[row], offs);
                        eval_full(expression, arena, params, &lookup, hooks)
                    }
                    figures::InputColumn::Result(node) => Ok(win_vals[node][row]),
                },
            );
            // SAFETY: only the sizes escape the values allocated since `mark`.
            unsafe { arena.rewind_to(mark) };
            let size = size?;
            sort.push(&size);
            lengths[row] = size.length;
        }
        // The order the clause's sort returned when the query ran.
        let sorted = clauses
            .of_node
            .iter()
            .position(|&held| held == clause)
            .expect("a clause has a window function");
        order.copy_from_slice(sequences[sorted]);
        let order_keys = arena
            .alloc_slice_with(spec.order_by.len(), |at| spec.order_by[at].expression)
            .map_err(|_| arena_full())?;
        let mut buffer = super::window_store::Buffer::new(window)?;
        let (mut held, mut group) = (0usize, 0i64);
        for position in 0..count {
            let row = order[position];
            if position > 0 {
                let previous = order[position - 1];
                if !window_keys_equal(
                    storage,
                    txid,
                    spec.partition_by,
                    scope,
                    rows,
                    offs,
                    previous,
                    row,
                    arena,
                    params,
                    hooks,
                )? {
                    buffer.run(super::window_store::Partition {
                        lengths: &partition_lengths[..held],
                        groups: &partition_groups[..held],
                    })?;
                    held = 0;
                    group = 0;
                } else if !window_keys_equal(
                    storage, txid, order_keys, scope, rows, offs, previous, row, arena, params,
                    hooks,
                )? {
                    group += 1;
                }
            }
            partition_lengths[held] = lengths[row];
            partition_groups[held] = group;
            held += 1;
        }
        buffer.run(super::window_store::Partition {
            lengths: &partition_lengths[..held],
            groups: &partition_groups[..held],
        })?;
        let (disk, stored) = buffer.finish();
        results[clause] = (sort.space(), stored, disk);
    }
    arena
        .alloc_slice_with(win_nodes.len(), |node| results[clauses.of_node[node]])
        .map_err(|_| arena_full())
        .map(|measured| &*measured)
}

/// Select-list items a window query forms as each row is returned rather
/// than for every row its windows compute. PostgreSQL's `WindowAgg`
/// projects each row it returns, so with no sort above the windows every
/// item but an `ORDER BY` key waits until `Limit` reads its row; under a
/// sort, `make_sort_input_target` postpones past it the items that call a
/// volatile function or, under a `LIMIT`, are expensive. A `DISTINCT` or
/// set-returning list is formed whole first.
#[derive(Clone, Copy)]
pub(crate) struct DeferredItems {
    items: [bool; MAX_PROJ],
    /// Each deferred item's output slot.
    slots: [usize; MAX_PROJ],
    any: bool,
}

impl DeferredItems {
    #[expect(clippy::too_many_arguments, reason = "window plan context")]
    fn plan<'a>(
        storage: &Storage,
        txid: u32,
        statement: &'a Select<'a>,
        scope: &QueryScope<'a>,
        win_nodes: &[&'a Expr<'a>],
        order_exprs: &[Option<super::ResolvedSortKey<'a>>],
        outer: Option<&dyn ColumnLookup<'a>>,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let mut deferred = Self {
            items: [false; MAX_PROJ],
            slots: [0; MAX_PROJ],
            any: false,
        };
        if statement.distinct
            || statement.items.len() > MAX_PROJ
            || super::has_project_set(statement.items, storage, txid)
        {
            return Ok(deferred);
        }
        let sorted_above =
            presorted_order_prefix(statement, win_nodes, arena)? < statement.order_by.len();
        let mut slot = 0usize;
        for (index, item) in statement.items.iter().enumerate() {
            let expression = match item {
                SelectItem::Wildcard(_) => {
                    slot += scope.star_columns();
                    continue;
                }
                SelectItem::TableWildcard(qualifier) => {
                    slot += scope.qualified_star_columns(qualifier)?;
                    continue;
                }
                SelectItem::RecordStar(base) => {
                    slot += record_star_width(base, Some(scope), outer, storage, txid, arena)?;
                    continue;
                }
                SelectItem::Expr { expression, .. } => expression,
            };
            let ordered_by = order_exprs
                .iter()
                .any(|key| key.is_some_and(|key| *key.expression == **expression));
            let deferred_item = !ordered_by
                && (!sorted_above
                    || super::plan::volatile_output(
                        expression,
                        super::expression_contains_volatile(expression, storage, txid, false),
                        storage,
                        txid,
                    )
                    || super::plan::sorted_expensive(
                        statement, expression, scope, storage, txid, arena,
                    ));
            if deferred_item {
                deferred.items[index] = true;
                deferred.slots[index] = slot;
                deferred.any = true;
            }
            slot += 1;
        }
        Ok(deferred)
    }

    /// The items the window rows are projected without.
    fn skipped(&self) -> Option<&[bool; MAX_PROJ]> {
        self.any.then_some(&self.items)
    }

    /// Forms the deferred items of a returned row into `out`, over its
    /// source row and window values (`hooks`).
    #[expect(clippy::too_many_arguments, reason = "window row context")]
    fn finish<'a: 'o, 'o>(
        &self,
        statement: &'a Select<'a>,
        row: &super::scan::JoinRow<'_, 'a, '_>,
        base: &SubqueryValues<'_, 'a>,
        hooks: &EvalHooks<'_, 'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        outer: Option<&dyn ColumnLookup<'a>>,
        out: &mut [Datum<'o>],
    ) -> Result<(), SqlError> {
        let _row_binding = super::subquery::bind_correlated_row(base, row, outer);
        let chained = super::Chained { inner: row, outer };
        for (index, item) in statement.items.iter().enumerate() {
            if let (true, SelectItem::Expr { expression, .. }) = (self.items[index], item) {
                out[self.slots[index]] = eval_full(expression, arena, params, &chained, hooks)?;
            }
        }
        Ok(())
    }
}

/// The hooks a window row's select list is evaluated with: its window
/// values, and no grouping.
fn window_hooks<'h, 'a>(
    hooks: &EvalHooks<'h, 'a>,
    win_ptrs: &'h [*const Expr<'h>],
    values: &'h [Datum<'a>],
) -> EvalHooks<'h, 'a> {
    EvalHooks {
        group: None,
        aggs: None,
        windows: Some((win_ptrs, values)),
        ..*hooks
    }
}

/// Value `index` of a source row in flat form: each table's stored columns
/// at `offs`, `total` in all, then each table's OID.
fn flat_value<'a>(
    scope: &QueryScope<'a>,
    offs: &[usize],
    total: usize,
    row: &super::scan::JoinRow<'_, 'a, '_>,
    index: usize,
) -> Result<Datum<'a>, SqlError> {
    if index >= total {
        return flat_table_oid(scope, row, index - total);
    }
    for (t, offset) in offs.iter().enumerate().take(scope.n) {
        if index < offset + scope.stored_width(t) {
            let values = row.table_values(t).expect("bound");
            return Ok(if values.is_empty() {
                Datum::Null
            } else {
                values[index - offset]
            });
        }
    }
    Err(sql_err!(
        sqlstate::INTERNAL_ERROR,
        "flat window column is out of scope"
    ))
}

/// Forms the deferred items of a row read from the spilled output run into
/// `out`, from the source row and window values it carries at `sources_at`.
#[expect(clippy::too_many_arguments, reason = "window row context")]
fn finish_deferred_run_row<'a: 'o, 'o>(
    deferred: &DeferredItems,
    encoded: &[u8],
    sources_at: usize,
    total: usize,
    offs: &'a [usize],
    win_ptrs: &'a [*const Expr<'a>],
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    hooks: &EvalHooks<'_, 'a>,
    base: &SubqueryValues<'_, 'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: Option<&dyn ColumnLookup<'a>>,
    out: &mut [Datum<'o>],
) -> Result<(), SqlError> {
    let flat_len = total + scope.n;
    let encoded = arena.alloc_slice_copy(encoded).map_err(|_| arena_full())?;
    let decode = |column: usize| {
        crate::sql::exec::decode_projected_col_record(encoded, sources_at + column, arena)
    };
    let flat = arena
        .alloc_slice_with(flat_len, |_| Datum::Null)
        .map_err(|_| arena_full())?;
    for (column, value) in flat.iter_mut().enumerate() {
        *value = decode(column)?;
    }
    let values = arena
        .alloc_slice_with(win_ptrs.len(), |_| Datum::Null)
        .map_err(|_| arena_full())?;
    for (window, value) in values.iter_mut().enumerate() {
        *value = decode(flat_len + window)?;
    }
    deferred.finish(
        statement,
        &window_row(scope, flat, offs),
        base,
        &window_hooks(hooks, win_ptrs, values),
        arena,
        params,
        outer,
        out,
    )
}

/// Materializes the post-WHERE source rows, computes each window function, and
/// projects every row with the window values in scope. Returns the (unsorted)
/// projected rows and their ORDER BY sort keys. Shared by the streaming
/// `window_select` and the derived-table / INSERT-source materializer.
#[allow(
    clippy::type_complexity,
    clippy::too_many_arguments,
    clippy::needless_range_loop
)]
pub(crate) fn project_window_rows<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    from: &'a FromClause<'a>,
    scope: &QueryScope<'a>,
    win_nodes: &[&'a Expr<'a>],
    hooks: &EvalHooks<'_, 'a>,
    filter: &InputFilter<'a>,
    base: &SubqueryValues<'_, 'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    // Enclosing query's row, when this window query is a correlated subquery's
    // body; its columns resolve after this query's own.
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<Option<WindowRows<'a>>, SqlError> {
    let start = arena.mark();
    let scan_where = correlated_scan_conjuncts(statement.where_clause, filter.correlated(), arena)?;
    let pax_columns = window_pax_columns(statement, scope, from, win_nodes, filter, arena)?;
    // Flat-row column offsets per table.
    let offs = arena
        .alloc_slice_with(scope.n, |_| 0usize)
        .map_err(|_| arena_full())?;
    let mut total = 0usize;
    for t in 0..scope.n {
        offs[t] = total;
        total += scope.stored_width(t);
    }

    // Pass 1: count source rows. Sizing the rows is not one of the plan's
    // scans; the materializing pass is.
    use super::window_figures as figures;
    let mut count = 0usize;
    let measured = instrument::active();
    let sizing = instrument::suspend();
    // A join PostgreSQL's join search plans runs that plan, so its rows
    // reach the windows in its order and `EXPLAIN ANALYZE` counts its nodes;
    // one relation's scan is the windows' own.
    let scan =
        |visit: &mut dyn FnMut(&super::scan::JoinRow<'_, 'a, '_>) -> Result<bool, SqlError>| {
            filter.start_pass();
            if scope.n > 1 {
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
                    pax_columns,
                    &super::index_paths::join_query::PlannedJoin::new(),
                    visit,
                )
            } else {
                super::scan_source_with_pax_columns(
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
                    visit,
                )
            }
        };
    // With a spill store attached, the first window clause's sort is sized
    // as the rows arrive, as `tuplesort.c` charges them: once its tuples
    // outgrow `work_mem` PostgreSQL moves to tapes, and the windows stream
    // through external runs instead of the arena.
    let mut first_sort = if storage.spill_attached() && !measured {
        first_clause_sort(statement, scope, win_nodes, arena)?
    } else {
        None
    };
    let mut spills = false;
    scan(&mut |row| {
        if !filter.passes(arena, params, hooks, row, outer)? {
            return Ok(true);
        }
        count += 1;
        if let Some((tuple, sort)) = first_sort.as_mut() {
            let mark = arena.mark();
            let size = figures::row_size(
                super::postgres_memory::SizeSource { storage, txid },
                tuple,
                arena,
                |column| match *column {
                    figures::InputColumn::Column(table, index) => {
                        let values = row.table_values(table).expect("bound");
                        Ok(if values.is_empty() {
                            Datum::Null
                        } else {
                            values[index]
                        })
                    }
                    // A key may read the enclosing query's columns.
                    figures::InputColumn::Expression(expression) => eval_full(
                        expression,
                        arena,
                        params,
                        &super::Chained { inner: row, outer },
                        hooks,
                    ),
                    figures::InputColumn::Result(_) => Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "the first window clause's sort holds no window result"
                    )),
                },
            );
            // SAFETY: only the size escapes the values allocated since `mark`.
            unsafe { arena.rewind_to(mark) };
            sort.push(&size?);
            if sort.spilled() {
                spills = true;
                return Ok(false);
            }
        }
        Ok(true)
    })?;
    drop(sizing);
    if spills {
        // SAFETY: nothing allocated since `start` outlives this return.
        unsafe { arena.rewind_to(start) };
        return Ok(None);
    }
    // Pass 2: materialize each row's columns flat in the arena.
    let empty: &[Datum] = &[];
    let rows: &mut [&[Datum]] = arena
        .alloc_slice_with(count, |_| empty)
        .map_err(|_| arena_full())?;
    let mut at = 0usize;
    scan(&mut |row| {
        if !filter.passes(arena, params, hooks, row, outer)? {
            return Ok(true);
        }
        let flat = arena
            .alloc_slice_with(total + scope.n, |_| Datum::Null)
            .map_err(|_| arena_full())?;
        for (t, offset) in offs.iter().enumerate().take(scope.n) {
            let vals = row.table_values(t).expect("bound");
            // A parenthesized join's entry also holds its members' columns.
            for c in 0..scope.stored_width(t) {
                flat[offset + c] = if vals.is_empty() {
                    Datum::Null
                } else {
                    vals[c]
                };
            }
            flat[total + t] = flat_table_oid(scope, row, t)?;
        }
        rows[at] = &flat[..total + scope.n];
        at += 1;
        Ok(true)
    })?;
    let rows: &[&[Datum]] = &rows[..count];

    // Compute each window function's per-row values.
    let win_vals: &mut [&[Datum]] = arena
        .alloc_slice_with(win_nodes.len(), |_| empty)
        .map_err(|_| arena_full())?;
    // Rows leave the windows in their evaluation order (see
    // `window_sort_chain`); each window computes over the rows as its sort
    // returned them, and a query ORDER BY sorts them from there as
    // tuplesort does.
    let row_order = arena
        .alloc_slice_with(count, |index| index)
        .map_err(|_| arena_full())?;
    let sequences: &mut [&[usize]] = arena
        .alloc_slice_with(win_nodes.len(), |_| &[][..])
        .map_err(|_| arena_full())?;
    let clauses = window_clauses(statement, win_nodes, arena)?;
    let clause_orders: &mut [Option<&[usize]>] = arena
        .alloc_slice_with(clauses.clauses.len(), |_| None)
        .map_err(|_| arena_full())?;
    // The keys the rows last left a sort in: a clause ordered by a prefix of
    // them needs no sort (`pathkeys_contained_in`).
    let mut ordered_by: &[OrderBy] = &[];
    for &window in window_sort_chain(statement, win_nodes, arena)? {
        let clause = clauses.of_node[window];
        sequences[window] = match clause_orders[clause] {
            Some(order) => order,
            None => {
                let keys = window_sort_keys(window_spec(win_nodes[window])?, arena)?;
                if !keys.is_empty() && !ordered_by.starts_with(keys) {
                    sort_clause_input(
                        row_order, keys, scope, rows, offs, arena, params, hooks, storage, txid,
                    )?;
                    ordered_by = keys;
                }
                let order = &*arena
                    .alloc_slice_copy(row_order)
                    .map_err(|_| arena_full())?;
                clause_orders[clause] = Some(order);
                order
            }
        };
        win_vals[window] = compute_window(
            storage,
            txid,
            win_nodes[window],
            rows,
            scope,
            offs,
            arena,
            params,
            hooks,
            outer,
            Some(sequences[window]),
        )?;
    }
    let win_ptrs: &[*const Expr] = arena
        .alloc_slice_with(win_nodes.len(), |i| win_nodes[i] as *const Expr)
        .map_err(|_| arena_full())?;
    if instrument::active() {
        let measured = window_figures(
            storage, txid, statement, scope, offs, win_nodes, rows, win_vals, sequences, arena,
            params, hooks,
        )?;
        count_window_clauses(statement, win_nodes, count as u64, measured, arena)?;
    }

    // Resolve ORDER BY (ordinals → select items).
    let n_order = statement.order_by.len();
    let order_exprs: &mut [Option<super::ResolvedSortKey<'a>>] = arena
        .alloc_slice_with(n_order, |_| None)
        .map_err(|_| arena_full())?;
    let collations = arena
        .alloc_slice_with(n_order, |_| Collation::None)
        .map_err(|_| arena_full())?;
    for (k, ob) in statement.order_by.iter().enumerate() {
        let key = super::resolve_sort_key(
            ob.expression,
            statement.items,
            scope,
            arena,
            storage,
            txid,
            &order_exprs[..k],
            outer,
        )?;
        collations[k] = scope.expression_collation(storage, arena, key.expression)?;
        order_exprs[k] = Some(key);
    }

    let deferred = DeferredItems::plan(
        storage,
        txid,
        statement,
        scope,
        win_nodes,
        order_exprs,
        outer,
        arena,
    )?;
    // Project each row (with the window hook) and compute its sort keys.
    let proj_rows: &mut [&[Datum]] = arena
        .alloc_slice_with(count, |_| empty)
        .map_err(|_| arena_full())?;
    let sort_keys: &mut [&[Datum]] = arena
        .alloc_slice_with(count, |_| empty)
        .map_err(|_| arena_full())?;
    let wv: &mut [Datum] = arena
        .alloc_slice_with(win_nodes.len(), |_| Datum::Null)
        .map_err(|_| arena_full())?;
    for (out, &i) in row_order.iter().enumerate() {
        for (w, wval) in win_vals.iter().enumerate().take(win_nodes.len()) {
            wv[w] = wval[i];
        }
        let jr = window_row(scope, rows[i], offs);
        // Correlated subqueries in the select list / ORDER BY re-evaluate per
        // output row (their outer references resolve to this window row).
        let _row_binding = super::subquery::bind_correlated_row(base, &jr, outer);
        let win_hooks = window_hooks(hooks, win_ptrs, &wv[..win_nodes.len()]);
        let mut projected = [Datum::Null; MAX_PROJ];
        let np = super::project_row_skipping(
            statement.items,
            deferred.skipped(),
            scope,
            &jr,
            arena,
            params,
            &win_hooks,
            &mut projected,
            outer,
        )?;
        proj_rows[out] = &*arena
            .alloc_slice_copy(&projected[..np])
            .map_err(|_| arena_full())?;
        let keys: &mut [Datum] = arena
            .alloc_slice_with(n_order, |_| Datum::Null)
            .map_err(|_| arena_full())?;
        for (k, oe) in order_exprs.iter().enumerate().take(n_order) {
            let value =
                oe.expect("set")
                    .value(&projected[..np], &keys[..k], arena, |expression| {
                        eval_full(
                            expression,
                            arena,
                            params,
                            &super::Chained { inner: &jr, outer },
                            &win_hooks,
                        )
                    })?;
            keys[k] = value;
        }
        sort_keys[out] = &*arena
            .alloc_slice_copy(&keys[..n_order])
            .map_err(|_| arena_full())?;
    }
    let width = proj_rows.first().map_or(0, |row| row.len());
    let mut tuple_columns = [0usize; MAX_PROJ];
    let tuple_count =
        super::postgres_sort_columns(width, statement.items, order_exprs, &mut tuple_columns);
    let tuple_columns = arena
        .alloc_slice_copy(&tuple_columns[..tuple_count])
        .map_err(|_| arena_full())?;
    let deferred = if deferred.any {
        Some(DeferredRows {
            items: arena.alloc(deferred).map_err(|_| arena_full())?,
            sources: rows,
            offs,
            row_order,
            win_vals,
            win_ptrs,
        })
    } else {
        None
    };
    Ok(Some(WindowRows {
        rows: proj_rows,
        sort_keys,
        collations,
        tuple_columns,
        sole_computed: super::sole_item_computed(statement.items),
        deferred,
    }))
}

/// Window-projected output rows with each row's ORDER BY key values and the
/// collation of each key.
/// PostgreSQL's sort of window rows as its model charged them.
struct ModeledRows<'a> {
    model: super::postgres_memory::TuplesortModel,
    copies: super::postgres_memory::SortTuples,
    lengths: &'a [usize],
}

pub(crate) struct WindowRows<'a> {
    pub(crate) rows: &'a [&'a [Datum<'a>]],
    sort_keys: &'a [&'a [Datum<'a>]],
    collations: &'a [Collation],
    /// The columns of the tuple PostgreSQL's sort holds: the output columns
    /// then each key it adds as a junk column, as positions in a row
    /// followed by its keys.
    tuple_columns: &'a [usize],
    /// The sort's one column is computed, not read from a stored row.
    sole_computed: bool,
    /// The items each returned row forms as it is read.
    deferred: Option<DeferredRows<'a>>,
}

/// What a window row's deferred items are formed from: its source row and
/// window values, by the row's position in projection order.
#[derive(Clone, Copy)]
struct DeferredRows<'a> {
    items: &'a DeferredItems,
    sources: &'a [&'a [Datum<'a>]],
    offs: &'a [usize],
    /// Each projected row's source row.
    row_order: &'a [usize],
    win_vals: &'a [&'a [Datum<'a>]],
    win_ptrs: &'a [*const Expr<'a>],
}

impl<'a> WindowRows<'a> {
    /// Projected row `index` as it is returned, with its deferred items
    /// formed now (see [`DeferredItems`]).
    #[expect(clippy::too_many_arguments, reason = "window row context")]
    pub(crate) fn returned_row(
        &self,
        index: usize,
        statement: &'a Select<'a>,
        scope: &QueryScope<'a>,
        hooks: &EvalHooks<'_, 'a>,
        base: &SubqueryValues<'_, 'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        outer: Option<&dyn ColumnLookup<'a>>,
    ) -> Result<&'a [Datum<'a>], SqlError> {
        let Some(deferred) = self.deferred else {
            return Ok(self.rows[index]);
        };
        let source = deferred.row_order[index];
        let values = arena
            .alloc_slice_with(deferred.win_vals.len(), |window| {
                deferred.win_vals[window][source]
            })
            .map_err(|_| arena_full())?;
        let row = arena
            .alloc_slice_copy(self.rows[index])
            .map_err(|_| arena_full())?;
        let window_row = window_row(scope, deferred.sources[source], deferred.offs);
        deferred.items.finish(
            statement,
            &window_row,
            base,
            &window_hooks(hooks, deferred.win_ptrs, values),
            arena,
            params,
            outer,
            row,
        )?;
        Ok(row)
    }

    /// SELECT DISTINCT: dedups on the projected values under SQL equality,
    /// each survivor keeping its sort keys.
    pub(crate) fn distinct(
        self,
        storage: &Storage,
        txid: u32,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let n = self.rows.len();
        let index = arena.alloc_slice_with(n, |i| i).map_err(|_| arena_full())?;
        let empty: &[u8] = &[];
        let encoded = arena
            .alloc_slice_with(n, |_| empty)
            .map_err(|_| arena_full())?;
        for (encoded, row) in encoded.iter_mut().zip(self.rows) {
            *encoded = crate::sql::exec::encode_projected_pub(row, arena)?;
        }
        let width = self.rows.first().map_or(0, |row| row.len());
        crate::util::try_sort_unstable_by(index, |&a, &b| {
            crate::sql::exec::compare_projected_prefix(storage, txid, encoded[a], encoded[b], width)
        })?;
        let mut unique = 0usize;
        for k in 0..n {
            let same = k > 0
                && crate::sql::exec::compare_projected_prefix(
                    storage,
                    txid,
                    encoded[index[k]],
                    encoded[index[unique - 1]],
                    width,
                )?
                .is_eq();
            if !same {
                index[unique] = index[k];
                unique += 1;
            }
        }
        let rows = arena
            .alloc_slice_with(unique, |k| self.rows[index[k]])
            .map_err(|_| arena_full())?;
        let sort_keys = arena
            .alloc_slice_with(unique, |k| self.sort_keys[index[k]])
            .map_err(|_| arena_full())?;
        let deferred = match self.deferred {
            Some(deferred) => Some(DeferredRows {
                row_order: arena
                    .alloc_slice_with(unique, |k| deferred.row_order[index[k]])
                    .map_err(|_| arena_full())?,
                ..deferred
            }),
            None => None,
        };
        Ok(Self {
            rows,
            sort_keys,
            collations: self.collations,
            tuple_columns: self.tuple_columns,
            sole_computed: self.sole_computed,
            deferred,
        })
    }

    /// PostgreSQL's sort of these rows, in arrival order, charged tuple by
    /// tuple: the model, each row's tuple length and the row counts of the
    /// runs `dumptuples` wrote. `bound` is the row count a limit directly
    /// above lets it keep.
    fn model_rows(
        &self,
        source: super::postgres_memory::SizeSource<'_>,
        rows: core::ops::Range<usize>,
        bound: Option<usize>,
        reuse_array: bool,
        arena: &'a Arena,
    ) -> Result<ModeledRows<'a>, SqlError> {
        use super::postgres_memory::{
            SortTuples, TuplesortModel, minimal_tuple_len_with_tids, value_written_size,
        };
        let count = rows.len();
        let first = rows.start;
        let width = self.rows.first().map_or(0, |row| row.len());
        let copies = if self.tuple_columns.len() == 1 {
            SortTuples::Datum
        } else if bound.is_some() {
            SortTuples::AllocSet
        } else {
            SortTuples::Bump
        };
        let value = |row: usize, column: usize| {
            if column < width {
                self.rows[first + row][column]
            } else {
                self.sort_keys[first + row][column - width]
            }
        };
        let lengths = arena
            .alloc_slice_with(count, |_| 0usize)
            .map_err(|_| arena_full())?;
        let mut model = TuplesortModel::new(copies, bound.filter(|&bound| bound > 0));
        if reuse_array {
            model = model.reuse_array();
        }
        for (row, length) in lengths.iter_mut().enumerate() {
            let (size, written) = source.with(|sizing| {
                let size = minimal_tuple_len_with_tids(
                    Some(sizing),
                    self.tuple_columns.iter().map(|&column| value(row, column)),
                    0,
                );
                let written = match self.tuple_columns {
                    [only] => {
                        4 + value_written_size(Some(sizing), &value(row, *only), self.sole_computed)
                    }
                    _ => size - 10 + 4,
                };
                (size, written)
            });
            *length = size;
            model.push(*length, written);
        }
        Ok(ModeledRows {
            model,
            copies,
            lengths,
        })
    }

    /// Reorders `order`, the row positions in arrival order: a heap of the
    /// `bound` rows a limit returns, as PostgreSQL's tuplesort keeps one,
    /// else one `pg_qsort`.
    fn tuplesort(
        &self,
        source: super::postgres_memory::SizeSource<'_>,
        order: &mut [usize],
        bound: Option<usize>,
        compare: &dyn Fn(&usize, &usize) -> Result<core::cmp::Ordering, SqlError>,
        arena: &'a Arena,
    ) -> Result<(), SqlError> {
        let count = order.len();
        let modeled = self.model_rows(source, 0..count, bound, false, arena)?;
        let positions = arena
            .alloc_slice_with(count, |at| order[at] as u32)
            .map_err(|_| arena_full())?;
        let mut compare_at = |left: u32, right: u32| compare(&(left as usize), &(right as usize));
        let heap = modeled.model.bounded().then_some(bound).flatten();
        let kept = crate::sql::pg_qsort::pg_tuplesort(positions, heap, &mut compare_at)?;
        for (slot, &position) in order.iter_mut().zip(positions.iter()).take(kept) {
            *slot = position as usize;
        }
        Ok(())
    }

    /// What PostgreSQL's sort of these rows, in arrival order, reports.
    /// `bound` is the row count a limit directly above lets it keep.
    fn sort_space(
        &self,
        source: super::postgres_memory::SizeSource<'_>,
        rows: core::ops::Range<usize>,
        bound: Option<usize>,
        reuse_array: bool,
        compare: &dyn Fn(&usize, &usize) -> Result<core::cmp::Ordering, SqlError>,
        arena: &'a Arena,
    ) -> Result<(instrument::SortSpace, bool), SqlError> {
        use super::postgres_memory::{
            SortTuples, allocset_chunk_space, bounded_heap_charge, maxalign,
        };
        let (count, first) = (rows.len(), rows.start);
        let ModeledRows {
            model,
            copies,
            lengths,
            ..
        } = self.model_rows(source, rows, bound, reuse_array, arena)?;
        let heap_charge = if model.bounded() {
            let positions = arena
                .alloc_slice_with(bound.unwrap_or(0), |_| 0usize)
                .map_err(|_| arena_full())?;
            let charge = |row: usize| match copies {
                SortTuples::Datum => 0,
                SortTuples::Bump => maxalign(lengths[row]),
                SortTuples::AllocSet => allocset_chunk_space(lengths[row]),
            };
            Some(bounded_heap_charge(
                count,
                model.heap_at(),
                charge,
                positions,
                |new, worst| Ok(compare(&(first + new), &(first + worst))?.is_lt()),
            )?)
        } else {
            None
        };
        let bounded = model.bounded();
        let regrown = model.array_regrown();
        Ok((
            instrument::SortSpace::from_postgres(model.space(heap_charge), bounded),
            regrown,
        ))
    }

    /// The row positions in ORDER BY order; ties keep their input order.
    /// The rows already follow the first `presorted` keys.
    #[expect(clippy::too_many_arguments, reason = "sort plan context")]
    pub(crate) fn ordered(
        &self,
        storage: &Storage,
        txid: u32,
        order_by: &[OrderBy<'_>],
        bound: Option<usize>,
        presorted: usize,
        sort: instrument::Node,
        arena: &'a Arena,
    ) -> Result<&'a [usize], SqlError> {
        let source = super::postgres_memory::SizeSource { storage, txid };
        let order = arena
            .alloc_slice_with(self.rows.len(), |i| i)
            .map_err(|_| arena_full())?;
        if !order_by.is_empty() {
            let compare = |&a: &usize, &b: &usize| {
                cmp_key_rows(
                    storage,
                    txid,
                    self.collations,
                    self.sort_keys[a],
                    self.sort_keys[b],
                    order_by,
                )
            };
            // PostgreSQL's tuplesort charges the rows as they arrive: past
            // `work_mem` it merges runs, and past twice its limit's bound it
            // keeps a heap of the rows the limit returns.
            self.tuplesort(source, order, bound, &compare, arena)?;
            if sort.measured() {
                sort.sorted(
                    self.sort_space(source, 0..self.rows.len(), bound, false, &compare, arena)?
                        .0,
                );
            }
            // Rows already ordered by a prefix of the keys sort as
            // PostgreSQL's incremental sort batches them.
            if presorted != 0
                && presorted < order_by.len()
                && bound.is_none_or(|bound| order.len() <= bound * 2)
                && sort.measured()
            {
                let prefix = &order_by[..presorted];
                let mut batches = instrument::IncrementalSortBatches::new();
                let mut groups = instrument::IncrementalGroups::default();
                let mut sorted = |kind: instrument::BatchKind, range: core::ops::Range<usize>| {
                    let kind = match kind {
                        instrument::BatchKind::Full => &mut groups.full,
                        instrument::BatchKind::Presorted => &mut groups.presorted,
                    };
                    let (space, regrown) =
                        self.sort_space(source, range, None, kind.array_kept, &compare, arena)?;
                    kind.array_kept = !regrown;
                    kind.add_sorted(space);
                    Ok(())
                };
                for at in 0..self.rows.len() {
                    let new_group = at != 0
                        && !cmp_key_rows(
                            storage,
                            txid,
                            self.collations,
                            self.sort_keys[at - 1],
                            self.sort_keys[at],
                            prefix,
                        )?
                        .is_eq();
                    batches.push(new_group, at, &mut sorted)?;
                }
                batches.finish(self.rows.len(), &mut sorted)?;
                sort.incremental_sorted(groups);
            }
        }
        Ok(order)
    }
}

/// How many leading `ORDER BY` keys the window rows already follow: the
/// keys of the last window clause that sorted its input, as the planner
/// plans an incremental sort over them (`presorted_order_keys` in EXPLAIN).
pub(crate) fn presorted_order_prefix<'a>(
    statement: &'a Select<'a>,
    win_nodes: &[&'a Expr<'a>],
    arena: &'a Arena,
) -> Result<usize, SqlError> {
    let windows = window_clauses(statement, win_nodes, arena)?;
    let mut sorted: &[OrderBy<'a>] = &[];
    for &(spec, _) in windows.clauses {
        let keys = window_sort_keys(spec, arena)?;
        let held = keys.len() <= sorted.len() && *keys == sorted[..keys.len()];
        if !keys.is_empty() && !held {
            sorted = keys;
        }
    }
    let resolved = |key: &'a Expr<'a>| -> &'a Expr<'a> {
        let item = match key {
            Expr::Int(position) => usize::try_from(*position)
                .ok()
                .and_then(|position| statement.items.get(position.checked_sub(1)?)),
            Expr::Column {
                qualifier: None,
                name,
            } => statement.items.iter().find(
                |item| matches!(item, SelectItem::Expr { alias: Some(alias), .. } if alias == name),
            ),
            _ => None,
        };
        match item {
            Some(SelectItem::Expr { expression, .. }) => expression,
            _ => key,
        }
    };
    Ok(statement
        .order_by
        .iter()
        .zip(sorted)
        .take_while(|(key, held)| {
            *resolved(key.expression) == *held.expression
                && held.descending == key.descending
                && held.nulls_first == key.nulls_first
        })
        .count())
}

/// Compares two encoded rows' first `n` columns under SQL equality and order,
/// NULLs last — PostgreSQL's partition order.
fn compare_encoded_keys(
    storage: &Storage,
    txid: u32,
    collations: &[Collation],
    a: &[u8],
    b: &[u8],
    at: usize,
    n: usize,
) -> Result<core::cmp::Ordering, SqlError> {
    use core::cmp::Ordering;
    for (k, &collation) in collations.iter().enumerate().take(n) {
        let c = super::materialize::compare_ordered_key(
            storage,
            txid,
            collation,
            (false, false),
            crate::sql::exec::ProjectedValue::column(a, at + k),
            crate::sql::exec::ProjectedValue::column(b, at + k),
        )?;
        if c != Ordering::Equal {
            return Ok(c);
        }
    }
    Ok(Ordering::Equal)
}

/// Compares two encoded rows' ORDER BY keys (decoded, honoring each key's
/// ASC/DESC + NULLS placement), mirroring `cmp_order` for the external runs.
fn compare_encoded_order<'a>(
    storage: &Storage,
    txid: u32,
    collations: &[Collation],
    a: &[u8],
    b: &[u8],
    at: usize,
    ord: &[OrderBy<'a>],
) -> Result<core::cmp::Ordering, SqlError> {
    use core::cmp::Ordering;
    for (k, o) in ord.iter().enumerate() {
        let c = super::materialize::compare_ordered_key(
            storage,
            txid,
            collations[k],
            (o.descending, o.nulls_first),
            crate::sql::exec::ProjectedValue::column(a, at + k),
            crate::sql::exec::ProjectedValue::column(b, at + k),
        )?;
        if c != Ordering::Equal {
            return Ok(c);
        }
    }
    Ok(Ordering::Equal)
}

/// The projected column count for a statement's select list: wildcards expand
/// by the scope, expressions occupy one slot.
fn projected_width<'a>(
    items: &[SelectItem<'a>],
    scope: &QueryScope<'a>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<usize, SqlError> {
    let mut width = 0;
    for item in items {
        width += match item {
            SelectItem::Wildcard(_) => scope.star_columns(),
            SelectItem::TableWildcard(qualifier) => scope.qualified_star_columns(qualifier)?,
            SelectItem::RecordStar(base) => {
                record_star_width(base, Some(scope), None, storage, txid, arena)?
            }
            SelectItem::Expr { .. } => 1,
        };
    }
    Ok(width)
}

/// Doubles an arena-backed scratch array, copying the live prefix. Growth is
/// geometric so per-row appends stay amortized linear in the final length.
fn grow_slots<'a, T: Copy>(
    arena: &'a Arena,
    slots: &'a mut [T],
    fill: T,
) -> Result<&'a mut [T], SqlError> {
    let new_len = slots.len().saturating_mul(2).max(2);
    let bigger = arena
        .alloc_slice_with(new_len, |_| fill)
        .map_err(|_| arena_full())?;
    bigger[..slots.len()].copy_from_slice(slots);
    Ok(bigger)
}

/// The rows a spilling window query reads, in the same order on every
/// pass: a join PostgreSQL's join search plans runs that plan, as the
/// in-memory path's does, so `EXPLAIN ANALYZE` counts its nodes; one
/// relation's scan is the windows' own.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
fn external_window_source<'a>(
    statement: &'a Select<'a>,
    storage: &Storage,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    txid: u32,
    scan_where: Option<&'a Expr<'a>>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    outer: Option<&dyn ColumnLookup<'a>>,
    pax_columns: super::PaxReadDemand,
    visit: &mut dyn FnMut(&super::scan::JoinRow<'_, 'a, '_>) -> Result<bool, SqlError>,
) -> Result<(), SqlError> {
    if scope.n > 1 {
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
            &super::index_paths::join_query::PlannedJoin::new(),
            visit,
        )
    } else {
        scan_source_recycling_with_pax_columns(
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
            visit,
        )
    }
}

/// Spill-mode window execution: sorts the source by (PARTITION BY, ORDER BY)
/// per window call, computes each partition's values against a resident
/// decoded copy, then re-scans the source to project every row with its
/// window values and stream the ordered, deduped, paged result. Every
/// intermediate set lives in the external run stack, so the statement arena
/// holds at most one window partition at a time.
#[allow(clippy::too_many_arguments)]
pub(crate) fn external_window_into<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    from: &'a FromClause<'a>,
    scope: &QueryScope<'a>,
    win_nodes: &[&'a Expr<'a>],
    hooks: &EvalHooks<'_, 'a>,
    filter: &InputFilter<'a>,
    base: &SubqueryValues<'_, 'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: Option<&dyn ColumnLookup<'a>>,
    limit: u64,
    offset: u64,
    emit: &mut crate::sql::query::RowEmitter<'_>,
) -> Result<u64, SqlError> {
    let stages = super::materialize::materialized_stages(limit != u64::MAX);
    let _stages = stages.start();
    let scan_where = correlated_scan_conjuncts(statement.where_clause, filter.correlated(), arena)?;
    let pax_columns = window_pax_columns(statement, scope, from, win_nodes, filter, arena)?;
    // Flat-row column offsets per table.
    let offs = arena
        .alloc_slice_with(scope.n, |_| 0usize)
        .map_err(|_| arena_full())?;
    let mut total = 0usize;
    for (t, offset) in offs.iter_mut().enumerate().take(scope.n) {
        *offset = total;
        total += scope.stored_width(t);
    }
    // Resolve ORDER BY (ordinals → select items).
    let n_order = statement.order_by.len();
    let order_exprs: &mut [Option<super::ResolvedSortKey<'a>>] = arena
        .alloc_slice_with(n_order, |_| None)
        .map_err(|_| arena_full())?;
    for (k, ob) in statement.order_by.iter().enumerate() {
        order_exprs[k] = Some(super::resolve_sort_key(
            ob.expression,
            statement.items,
            scope,
            arena,
            storage,
            txid,
            &order_exprs[..k],
            outer,
        )?);
    }
    let win_ptrs: &[*const Expr] = arena
        .alloc_slice_with(win_nodes.len(), |i| win_nodes[i] as *const Expr)
        .map_err(|_| arena_full())?;
    let deferred = DeferredItems::plan(
        storage,
        txid,
        statement,
        scope,
        win_nodes,
        order_exprs,
        outer,
        arena,
    )?;

    // Every window function's value for every source row lands in one run,
    // keyed by (row position, window index), so the projection pass re-reads
    // them in lockstep with a fresh source scan.
    let mut win_sorter = storage.external_sorter()?;
    win_sorter.reset();
    let mut win_compare = |left: &[u8], right: &[u8]| -> Result<core::cmp::Ordering, SqlError> {
        let pa = crate::sql::exec::decode_projected_pub(left, 0);
        let pb = crate::sql::exec::decode_projected_pub(right, 0);
        compare_datums(&pa, &pb)
    };
    let mut source_rows = 0u64;
    for (wi, &node) in win_nodes.iter().enumerate() {
        let Expr::Call {
            name: _,
            args: _,
            over: Some(spec),
            ..
        } = node
        else {
            return Err(sql_err!(sqlstate::INTERNAL_ERROR, "not a window function"));
        };
        let n_partition = spec.partition_by.len();
        let n_keys = n_partition + spec.order_by.len();
        let partition_collations: &mut [Collation] = arena
            .alloc_slice_with(n_partition, |_| Collation::None)
            .map_err(|_| arena_full())?;
        let order_collations: &mut [Collation] = arena
            .alloc_slice_with(spec.order_by.len(), |_| Collation::None)
            .map_err(|_| arena_full())?;
        // A key may read the enclosing query's columns.
        for (index, expression) in spec.partition_by.iter().enumerate() {
            partition_collations[index] =
                scope.enclosed_expression_collation(storage, arena, expression, outer)?;
        }
        for (index, order) in spec.order_by.iter().enumerate() {
            order_collations[index] =
                scope.enclosed_expression_collation(storage, arena, order.expression, outer)?;
        }
        // Sort the source rows by (PARTITION BY keys, ORDER BY keys) so every
        // partition streams back as one contiguous run segment.
        let mut spec_sorter = storage.external_sorter()?;
        spec_sorter.reset();
        let mut spec_compare =
            |left: &[u8], right: &[u8]| -> Result<core::cmp::Ordering, SqlError> {
                let by_partition = compare_encoded_keys(
                    storage,
                    txid,
                    &partition_collations[..n_partition],
                    left,
                    right,
                    0,
                    n_partition,
                )?;
                if !by_partition.is_eq() {
                    return Ok(by_partition);
                }
                compare_encoded_order(
                    storage,
                    txid,
                    &order_collations[..spec.order_by.len()],
                    left,
                    right,
                    n_partition,
                    spec.order_by,
                )
            };
        let mut position = 0i64;
        // PostgreSQL reads the source once: the first window's scan is the
        // plan's, the others' and the projection's rescans are not.
        let _rescan = (wi > 0).then(instrument::suspend);
        filter.start_pass();
        external_window_source(
            statement,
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
            &mut |row| {
                if !filter.passes(arena, params, hooks, row, outer)? {
                    return Ok(true);
                }
                // The full flat source row rides along so `compute_window`
                // evaluates every window argument and key against the original
                // row without rescanning.
                let key_vals = arena
                    .alloc_slice_with(n_keys.max(1), |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                for (k, pk) in spec.partition_by.iter().enumerate() {
                    key_vals[k] = eval_full(pk, arena, params, row, hooks)?;
                }
                for (k, ob) in spec.order_by.iter().enumerate() {
                    key_vals[n_partition + k] =
                        eval_full(ob.expression, arena, params, row, hooks)?;
                }
                let row_position = position;
                storage
                    .with_block_store(|blocks| {
                        spec_sorter.push_projected_by(
                            storage,
                            blocks,
                            n_keys + total + scope.n + 1,
                            |index| {
                                if index < n_keys {
                                    Ok(key_vals[index])
                                } else if index < n_keys + total + scope.n {
                                    flat_value(scope, offs, total, row, index - n_keys)
                                } else {
                                    Ok(Datum::Int8(row_position))
                                }
                            },
                            &mut spec_compare,
                        )
                    })
                    .expect("spill-attached block store")?;
                position += 1;
                Ok(true)
            },
        )?;
        let spec_run = storage
            .with_block_store(|blocks| spec_sorter.finish(blocks, &mut spec_compare))
            .expect("spill-attached block store")?;
        source_rows = position as u64;
        drop(spec_sorter);
        // Stream the sorted run back partition by partition, computing each
        // partition's window values against a resident decoded copy (one
        // partition is the largest working set the arena ever holds here).
        if let Some(run) = spec_run {
            let mut spec_reader = storage.external_run_reader()?;
            storage
                .with_block_store(|blocks| spec_reader.start(blocks, run))
                .expect("spill-attached block store")?;
            let mark = arena.mark();
            let empty_row: &[Datum] = &[];
            let mut rows: &mut [&[Datum]] = arena
                .alloc_slice_with(16, |_| empty_row)
                .map_err(|_| arena_full())?;
            let mut pos_of: &mut [i64] = arena
                .alloc_slice_with(16, |_| 0)
                .map_err(|_| arena_full())?;
            let mut rank_of: &mut [i64] = arena
                .alloc_slice_with(16, |_| 0)
                .map_err(|_| arena_full())?;
            let mut count = 0usize;
            // Each row's rank in this window's sorted run; equal keys share
            // one, so the output can follow the windows' chained order.
            let mut rank = 0i64;
            let mut finish_partition = |rows: &[&'a [Datum<'a>]],
                                        pos_of: &[i64],
                                        rank_of: &[i64]|
             -> Result<(), SqlError> {
                let out = compute_window(
                    storage, txid, node, rows, scope, offs, arena, params, hooks, outer, None,
                )?;
                for (r, &pos) in pos_of.iter().enumerate() {
                    storage
                        .with_block_store(|blocks| {
                            win_sorter.push_projected_by(
                                storage,
                                blocks,
                                4,
                                |index| {
                                    let value = match index {
                                        0 => Datum::Int8(pos),
                                        1 => Datum::Int4(wi as i32),
                                        2 => out[r],
                                        _ => Datum::Int8(rank_of[r]),
                                    };
                                    Ok(value)
                                },
                                &mut win_compare,
                            )
                        })
                        .expect("spill-attached block store")?;
                }
                Ok(())
            };
            loop {
                let keep_scanning = {
                    let Some(context) = spec_reader.context() else {
                        break;
                    };
                    let crate::sql::external::ExternalRunContext {
                        row,
                        previous,
                        boundary: _,
                        output: _,
                    } = context;
                    let is_new = match previous {
                        None => true,
                        Some(prior) => !compare_encoded_keys(
                            storage,
                            txid,
                            &partition_collations[..n_partition],
                            prior,
                            row,
                            0,
                            n_partition,
                        )?
                        .is_eq(),
                    };
                    let new_rank = match previous {
                        Some(prior) if !is_new => !compare_encoded_order(
                            storage,
                            txid,
                            &order_collations[..spec.order_by.len()],
                            prior,
                            row,
                            n_partition,
                            spec.order_by,
                        )?
                        .is_eq(),
                        _ => true,
                    };
                    if new_rank {
                        rank += 1;
                    }
                    if is_new && count > 0 {
                        finish_partition(&rows[..count], &pos_of[..count], &rank_of[..count])?;
                        // SAFETY: every value allocated since `mark` was
                        // encoded into the window run; none escapes.
                        unsafe { arena.rewind_to(mark) };
                        count = 0;
                        rows = arena
                            .alloc_slice_with(16, |_| empty_row)
                            .map_err(|_| arena_full())?;
                        pos_of = arena
                            .alloc_slice_with(16, |_| 0)
                            .map_err(|_| arena_full())?;
                        rank_of = arena
                            .alloc_slice_with(16, |_| 0)
                            .map_err(|_| arena_full())?;
                    }
                    if count == rows.len() {
                        rows = grow_slots(arena, rows, empty_row)?;
                        pos_of = grow_slots(arena, pos_of, 0)?;
                        rank_of = grow_slots(arena, rank_of, 0)?;
                    }
                    rank_of[count] = rank;
                    // Copy the encoded row into the arena so its decoded
                    // columns survive the reader's next advance.
                    let copied = arena.alloc_slice_copy(row).map_err(|_| arena_full())?;
                    let flat = arena
                        .alloc_slice_with(total + scope.n, |_| Datum::Null)
                        .map_err(|_| arena_full())?;
                    for (f, slot) in flat.iter_mut().enumerate() {
                        *slot = crate::sql::exec::decode_projected_col_record(
                            copied,
                            n_keys + f,
                            arena,
                        )?;
                    }
                    rows[count] = &flat[..total + scope.n];
                    pos_of[count] = match crate::sql::exec::decode_projected_pub(
                        copied,
                        n_keys + total + scope.n,
                    ) {
                        Datum::Int8(v) => v,
                        _ => {
                            return Err(sql_err!(
                                sqlstate::INTERNAL_ERROR,
                                "window partition position is corrupt"
                            ));
                        }
                    };
                    count += 1;
                    true
                };
                if !keep_scanning {
                    break;
                }
                storage
                    .with_block_store(|blocks| spec_reader.advance(blocks))
                    .expect("spill-attached block store")?;
            }
            if count > 0 {
                finish_partition(&rows[..count], &pos_of[..count], &rank_of[..count])?;
                // SAFETY: the partition's decoded values were consumed into
                // the window run before this rewind.
                unsafe { arena.rewind_to(mark) };
            }
        }
    }
    let win_run = storage
        .with_block_store(|blocks| win_sorter.finish(blocks, &mut win_compare))
        .expect("spill-attached block store")?;
    drop(win_sorter);

    // Re-scan the source, projecting each row with its window values read
    // back from the completed run, and sort the projected rows by ORDER BY.
    let width = projected_width(statement.items, scope, storage, txid, arena)?;
    let statement_order_collations: &mut [Collation] = arena
        .alloc_slice_with(statement.order_by.len(), |_| Collation::None)
        .map_err(|_| arena_full())?;
    for (index, key) in order_exprs.iter().enumerate() {
        statement_order_collations[index] =
            scope.expression_collation(storage, arena, key.expect("set").expression)?;
    }
    // Without DISTINCT, ORDER BY ties keep the windows' chained order: each
    // row carries its rank in every window's sorted run, the last-evaluated
    // window's first (see `window_sort_chain`).
    let chain = if statement.distinct {
        &[][..]
    } else {
        window_sort_chain(statement, win_nodes, arena)?
    };
    let ranks: &mut [i64] = arena
        .alloc_slice_with(win_nodes.len(), |_| 0)
        .map_err(|_| arena_full())?;
    let mut out_sorter = storage.external_sorter()?;
    out_sorter.reset();
    let mut out_compare = |left: &[u8], right: &[u8]| -> Result<core::cmp::Ordering, SqlError> {
        let by_order = compare_encoded_order(
            storage,
            txid,
            &statement_order_collations[..statement.order_by.len()],
            left,
            right,
            width,
            statement.order_by,
        )?;
        if !by_order.is_eq() {
            return Ok(by_order);
        }
        if statement.distinct {
            return crate::sql::exec::compare_projected_prefix(storage, txid, left, right, width);
        }
        for column in width + n_order..width + n_order + chain.len() {
            let ordering = crate::sql::exec::compare_projected_values(
                crate::sql::exec::ProjectedValue::column(left, column),
                crate::sql::exec::ProjectedValue::column(right, column),
                &mut |x, y| compare_datums(x, y),
            )?;
            if !ordering.is_eq() {
                return Ok(ordering);
            }
        }
        Ok(core::cmp::Ordering::Equal)
    };
    let mut win_reader = match win_run {
        Some(run) => {
            let mut reader = storage.external_run_reader()?;
            storage
                .with_block_store(|blocks| reader.start(blocks, run))
                .expect("spill-attached block store")?;
            Some(reader)
        }
        None => None,
    };
    let win_count = win_nodes.len();
    let wv: &mut [Datum] = arena
        .alloc_slice_with(win_count, |_| Datum::Null)
        .map_err(|_| arena_full())?;
    let keys: &mut [Datum] = arena
        .alloc_slice_with(n_order, |_| Datum::Null)
        .map_err(|_| arena_full())?;
    // A row whose items are formed as it is returned carries its source row
    // and window values after its ranks.
    let sources_at = width + n_order + chain.len();
    let deferred_sources = if deferred.any {
        total + scope.n + win_count
    } else {
        0
    };
    let mut position = 0i64;
    let rescan = instrument::suspend();
    filter.start_pass();
    external_window_source(
        statement,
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
        &mut |row| {
            if !filter.passes(arena, params, hooks, row, outer)? {
                return Ok(true);
            }
            // Each window value is detached into the arena so the reader can
            // advance past it before the row is projected.
            for w in 0..win_count {
                let reader = win_reader.as_mut().ok_or_else(|| {
                    sql_err!(sqlstate::INTERNAL_ERROR, "window run is missing rows")
                })?;
                let entry = reader
                    .row()
                    .ok_or_else(|| sql_err!(sqlstate::INTERNAL_ERROR, "window run ended early"))?;
                debug_assert_eq!(
                    crate::sql::exec::decode_projected_pub(entry, 0),
                    Datum::Int8(position)
                );
                let index = match crate::sql::exec::decode_projected_pub(entry, 1) {
                    Datum::Int4(i) => i as usize,
                    _ => {
                        return Err(sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "window index is corrupt"
                        ));
                    }
                };
                debug_assert_eq!(index, w);
                let value = crate::sql::exec::decode_projected_col_record(entry, 2, arena)?;
                let owned = crate::sql::exec::encode_projected_pub(&[value], arena)?;
                wv[index] = crate::sql::exec::decode_projected_col_record(owned, 0, arena)?;
                ranks[index] = match crate::sql::exec::decode_projected_pub(entry, 3) {
                    Datum::Int8(rank) => rank,
                    _ => {
                        return Err(sql_err!(sqlstate::INTERNAL_ERROR, "window rank is corrupt"));
                    }
                };
                storage
                    .with_block_store(|blocks| reader.advance(blocks))
                    .expect("spill-attached block store")?;
            }
            let _row_binding = super::subquery::bind_correlated_row(base, row, outer);
            let win_hooks = window_hooks(hooks, win_ptrs, &wv[..win_count]);
            let mut projected = [Datum::Null; MAX_PROJ];
            let np = super::project_row_skipping(
                statement.items,
                deferred.skipped(),
                scope,
                row,
                arena,
                params,
                &win_hooks,
                &mut projected,
                outer,
            )?;
            debug_assert_eq!(np, width);
            for (k, oe) in order_exprs.iter().enumerate().take(n_order) {
                let value =
                    oe.expect("set")
                        .value(&projected[..np], &keys[..k], arena, |expression| {
                            eval_full(
                                expression,
                                arena,
                                params,
                                &super::Chained { inner: row, outer },
                                &win_hooks,
                            )
                        })?;
                keys[k] = value;
            }
            storage
                .with_block_store(|blocks| {
                    out_sorter.push_projected_by(
                        storage,
                        blocks,
                        sources_at + deferred_sources,
                        |index| {
                            Ok(if index < width {
                                projected[index]
                            } else if index < width + n_order {
                                keys[index - width]
                            } else if index < sources_at {
                                Datum::Int8(
                                    ranks[chain[chain.len() - 1 - (index - width - n_order)]],
                                )
                            } else if index < sources_at + total + scope.n {
                                flat_value(scope, offs, total, row, index - sources_at)?
                            } else {
                                wv[index - sources_at - total - scope.n]
                            })
                        },
                        &mut out_compare,
                    )
                })
                .expect("spill-attached block store")?;
            position += 1;
            Ok(true)
        },
    )?;
    drop(rescan);
    // A limit directly over the sort bounds it, as in the in-memory path.
    if !statement.order_by.is_empty()
        && !statement.distinct
        && let Some(bound) = super::group::sort_bound(statement, limit, offset)
    {
        out_sorter.keep_least(storage, bound, &mut out_compare)?;
    }
    let out_run = storage
        .with_block_store(|blocks| out_sorter.finish(blocks, &mut out_compare))
        .expect("spill-attached block store")?;
    drop(out_sorter);
    // A sort or distinct above the window reads every row it computes.
    if stages.sort.measured() || stages.unique.measured() {
        stages.window.rows(source_rows);
    }
    let below_limit = [stages.unique, stages.sort, stages.window]
        .into_iter()
        .find(|node| node.measured())
        .unwrap_or(instrument::Node::NONE);

    // Stream the ordered run under DISTINCT / OFFSET / LIMIT.
    let Some(run) = out_run else {
        return Ok(0);
    };
    let mut out_reader = storage.external_run_reader()?;
    storage
        .with_block_store(|blocks| out_reader.start(blocks, run))
        .expect("spill-attached block store")?;
    let mut emitted = 0u64;
    let mut skipped = 0u64;
    loop {
        let keep_scanning = {
            let Some(context) = out_reader.context() else {
                break;
            };
            let crate::sql::external::ExternalRunContext {
                row,
                previous,
                boundary: _,
                output: _,
            } = context;
            let duplicate = match previous {
                Some(prior) if statement.distinct => {
                    crate::sql::exec::compare_projected_prefix(storage, txid, row, prior, width)?
                        .is_eq()
                }
                _ => false,
            };
            if duplicate {
                true
            } else if emitted >= limit {
                false
            } else if skipped < offset {
                below_limit.row();
                // `Limit` reads the rows `OFFSET` skips too, so they are formed.
                if deferred.any {
                    let mark = arena.mark();
                    let mut output = [Datum::Null; MAX_PROJ];
                    let formed = finish_deferred_run_row(
                        &deferred,
                        row,
                        sources_at,
                        total,
                        offs,
                        win_ptrs,
                        statement,
                        scope,
                        hooks,
                        base,
                        arena,
                        params,
                        outer,
                        &mut output[..width],
                    );
                    // SAFETY: a skipped row's values are discarded.
                    unsafe { arena.rewind_to(mark) };
                    formed?;
                }
                skipped += 1;
                true
            } else {
                below_limit.row();
                stages.limit.row();
                let mut output = [Datum::Null; MAX_PROJ];
                for (column, value) in output.iter_mut().enumerate().take(width) {
                    *value = crate::sql::exec::decode_projected_col_record(row, column, arena)?;
                }
                if deferred.any {
                    finish_deferred_run_row(
                        &deferred,
                        row,
                        sources_at,
                        total,
                        offs,
                        win_ptrs,
                        statement,
                        scope,
                        hooks,
                        base,
                        arena,
                        params,
                        outer,
                        &mut output[..width],
                    )?;
                }
                if !emit(&output[..width])? {
                    false
                } else {
                    emitted += 1;
                    true
                }
            }
        };
        if !keep_scanning {
            break;
        }
        storage
            .with_block_store(|blocks| out_reader.advance(blocks))
            .expect("spill-attached block store")?;
    }
    Ok(emitted)
}

/// Window-function execution to the wire: projects each row with its window
/// values computed over the materialized source, applies DISTINCT and ORDER
/// BY, then pages with LIMIT/OFFSET and emits.
#[allow(clippy::too_many_arguments)]
pub(crate) fn window_select<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    from: &'a FromClause<'a>,
    scope: &QueryScope<'a>,
    win_nodes: &[&'a Expr<'a>],
    hooks: &EvalHooks<'_, 'a>,
    correlated: &'a [&'a Expr<'a>],
    base: &SubqueryValues<'_, 'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    limit: u64,
    offset: u64,
    responder: &mut Responder,
) -> Outcome {
    if statement.groups_rows() {
        return sql_fail(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "grouped window queries reach this executor only after rewriting"
        ));
    }
    // SELECT DISTINCT: ORDER BY keys must be select-list members.
    if statement.distinct {
        for ob in statement.order_by {
            if matches!(ob.expression, Expr::Int(_)) {
                continue;
            }
            let in_list = statement.items.iter().any(|item| {
                matches!(item, SelectItem::Expr { expression, .. } if **expression == *ob.expression)
            });
            if !in_list {
                return sql_fail(super::distinct_order_key_missing(ob.expression));
            }
        }
    }
    let stages = super::materialize::materialized_stages(limit != u64::MAX);
    let _stages = stages.start();
    let (statement, filter) = match InputFilter::split(statement, storage, txid, correlated, arena)
    {
        Ok(split) => split,
        Err(e) => return sql_fail(e),
    };
    let projected = project_window_rows(
        // The top-level query has no enclosing row to resolve against.
        storage, txid, statement, from, scope, win_nodes, hooks, &filter, base, arena, params, None,
    );
    let rows = match projected {
        // The first window clause's sort outgrew `work_mem`: the windows
        // stream through external runs.
        Ok(None) => {
            let mut wire_full = false;
            let emitted = match external_window_into(
                storage,
                txid,
                statement,
                from,
                scope,
                win_nodes,
                hooks,
                &filter,
                base,
                arena,
                params,
                None,
                limit,
                offset,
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
            return sql_ok();
        }
        Ok(Some(rows)) => rows,
        Err(e) => return sql_fail(e),
    };
    // A sort or distinct above the window reads every row it computes.
    if stages.sort.measured() || stages.unique.measured() {
        stages.window.rows(rows.rows.len() as u64);
    }
    let rows = if statement.distinct {
        match rows.distinct(storage, txid, arena) {
            Ok(rows) => rows,
            Err(e) => return sql_fail(e),
        }
    } else {
        rows
    };
    let order = match rows.ordered(
        storage,
        txid,
        statement.order_by,
        super::group::sort_bound(statement, limit, offset).filter(|_| !statement.distinct),
        match presorted_order_prefix(statement, win_nodes, arena) {
            Ok(presorted) => presorted,
            Err(e) => return sql_fail(e),
        },
        stages.sort,
        arena,
    ) {
        Ok(order) => order,
        Err(e) => return sql_fail(e),
    };

    // Emit under OFFSET/LIMIT.
    let mut emitted = 0u64;
    let mut skipped = 0u64;
    let below_limit = [stages.unique, stages.sort, stages.window]
        .into_iter()
        .find(|node| node.measured())
        .unwrap_or(instrument::Node::NONE);
    for &i in order.iter() {
        if emitted >= limit {
            break;
        }
        below_limit.row();
        // `Limit` reads the rows `OFFSET` skips too, so they are formed.
        let mark = arena.mark();
        let row = match rows.returned_row(i, statement, scope, hooks, base, arena, params, None) {
            Ok(row) => row,
            Err(e) => return sql_fail(e),
        };
        let sent = if skipped < offset {
            skipped += 1;
            None
        } else {
            stages.limit.row();
            Some(super::emit_data_row(storage, txid, arena, responder, row))
        };
        // SAFETY: the row was written to the wire; nothing formed for it is kept.
        unsafe { arena.rewind_to(mark) };
        match sent {
            None => continue,
            Some(Ok(Ok(()))) => {}
            Some(Ok(Err(error))) => return sql_fail(error),
            Some(Err(wire)) => return Err(wire),
        }
        emitted += 1;
    }
    let tag = stack_format!(48, "SELECT {}", emitted);
    responder.command_complete(tag.as_str())?;
    sql_ok()
}

/// Compares two precomputed sort-key tuples honoring ASC/DESC + NULLS order,
/// each key under its collation.
pub(crate) fn cmp_key_rows(
    storage: &Storage,
    txid: u32,
    collations: &[Collation],
    a: &[Datum],
    b: &[Datum],
    ord: &[OrderBy],
) -> Result<core::cmp::Ordering, SqlError> {
    for (k, o) in ord.iter().enumerate() {
        let ordering = order_by_key(storage, txid, collations[k], &a[k], &b[k], o)?;
        if !ordering.is_eq() {
            return Ok(ordering);
        }
    }
    Ok(core::cmp::Ordering::Equal)
}

/// The `tableoid` a flat window row keeps for each FROM item, after its
/// columns: the leaf table a stored item's row came from, null otherwise.
fn flat_table_oid<'v>(
    scope: &QueryScope<'_>,
    row: &super::scan::JoinRow<'_, 'v, '_>,
    table: usize,
) -> Result<Datum<'v>, SqlError> {
    if scope.stores_rows(table) {
        row.table_oid(table)
    } else {
        Ok(Datum::Null)
    }
}

/// Each window clause's printed name: its `WINDOW` name, else `w1`, `w2`,
/// ... skipping the names the query defines.
pub(crate) fn window_clause_names<'e>(
    windows: &WindowClauses<'e>,
    arena: &'e Arena,
) -> Result<&'e [&'e str], SqlError> {
    let names = arena
        .alloc_slice_with(windows.clauses.len(), |_| "")
        .map_err(|_| arena_full())?;
    let mut next_name = 1usize;
    for (slot, &(_, name)) in names.iter_mut().zip(windows.clauses) {
        let mut generated: crate::util::StackStr<16>;
        let name = match name {
            Some(name) => name,
            None => loop {
                generated = crate::util::StackStr::new();
                let _ = core::fmt::Write::write_fmt(&mut generated, format_args!("w{next_name}"));
                next_name += 1;
                if !windows
                    .clauses
                    .iter()
                    .any(|(_, held)| *held == Some(generated.as_str()))
                {
                    break generated.as_str();
                }
            },
        };
        *slot = arena.alloc_str(name).map_err(|_| arena_full())?;
    }
    Ok(names)
}

/// EXPLAIN's names for the window functions of one query level: each
/// prints `OVER` its clause's name wherever it appears, also inside an
/// expression or a key above the windows.
#[derive(Clone, Copy)]
pub(crate) struct WindowNaming<'e> {
    calls: &'e [&'e Expr<'e>],
    of_node: &'e [usize],
    names: &'e [&'e str],
}

impl<'e> WindowNaming<'e> {
    pub(crate) fn new(
        calls: &'e [&'e Expr<'e>],
        of_node: &'e [usize],
        names: &'e [&'e str],
    ) -> Self {
        Self {
            calls,
            of_node,
            names,
        }
    }

    /// The naming of `statement`'s window functions, if it has any.
    pub(crate) fn of_statement(
        storage: &Storage,
        txid: u32,
        scope: Option<&QueryScope<'_>>,
        statement: &'e Select<'e>,
        arena: &'e Arena,
    ) -> Result<Option<Self>, SqlError> {
        let scoped = scope.map(|scope| super::CatalogScopeCols {
            scope,
            outer: None,
            storage,
            txid,
            arena,
        });
        let columns: &dyn crate::sql::exec::ColTypeResolver = match &scoped {
            Some(columns) => columns,
            None => &crate::sql::exec::NoCols,
        };
        let mut calls = crate::mem::arena::ArenaList::new(arena);
        for item in statement.items {
            if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
                super::collect_windows(expression, &mut calls, storage, txid, columns)?;
            }
        }
        for order in statement.order_by {
            super::collect_windows(order.expression, &mut calls, storage, txid, columns)?;
        }
        if calls.is_empty() {
            return Ok(None);
        }
        let calls = calls.as_slice();
        let windows = window_clauses(statement, calls, arena)?;
        let names = window_clause_names(&windows, arena)?;
        Ok(Some(Self::new(calls, windows.of_node, names)))
    }

    /// The clause, by evaluation order, a window function written `OVER
    /// spec` uses.
    pub(crate) fn clause(&self, spec: &crate::sql::ast::WindowSpec<'_>) -> Option<usize> {
        self.calls
            .iter()
            .zip(self.of_node)
            .find_map(|(call, &clause)| match call {
                Expr::Call {
                    over: Some(held), ..
                } if held.base == spec.base && **held == *spec => Some(clause),
                _ => None,
            })
    }

    /// The name of the clause a window function written `OVER spec` uses.
    pub(crate) fn name(&self, spec: &crate::sql::ast::WindowSpec<'_>) -> Option<&'e str> {
        self.clause(spec).map(|clause| self.names[clause])
    }

    /// Whether `expression` is a window function a window below the top
    /// one computes, which the top window reads as its input's column.
    pub(crate) fn computed_below(&self, expression: &Expr<'_>) -> bool {
        let top = self.names.len().saturating_sub(1);
        matches!(expression, Expr::Call { over: Some(spec), .. }
            if self.clause(spec).is_some_and(|clause| clause < top))
    }
}
