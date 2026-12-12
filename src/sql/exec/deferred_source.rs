//! Volatile routine calls in an `INSERT ... SELECT` source.
//!
//! PostgreSQL pulls the source's rows one at a time as the insert writes
//! them: a scan's filter, a subquery scan of a derived table or `VALUES`
//! list, and the output list run for a row before the next row is read, so
//! a volatile function there sees the rows inserted before it. The source
//! here is materialized before the first row change; its calls of volatile
//! user routines are therefore split out. The source keeps the parts
//! without such calls as hidden columns, and the row phase runs each row's
//! filters, then its output calls, then the `WHERE` and output list of each
//! query reading it through a derived table, as each row is inserted.
//!
//! A `WITH` query the source reads more than once is split for each reader.
//! PostgreSQL's CTE scan computes a row when its first reader reaches it and
//! keeps it for the others: here the first reader's row runs the query's
//! calls, its result is kept in [`SharedReads`], and the other readers read
//! the kept result for the same row.

use super::*;
use crate::sql::ast::SetTree;

/// Names a hidden source column inside an item's call skeleton.
const HIDDEN: &str = "\u{1}deferred";

#[derive(Clone, Copy)]
struct HiddenColumn<'a> {
    type_oid: i32,
    type_mod: i32,
    collation: Option<crate::sql::ast::Collation>,
    source: &'a Expr<'a>,
}

/// A column of a derived table that a [`Reader`] reads row by row.
#[derive(Clone, Copy)]
struct DerivedColumn<'a> {
    name: &'a str,
    type_oid: i32,
    type_mod: i32,
    collation: Option<crate::sql::ast::Collation>,
}

/// A column of a leaf's row that a correlated subquery in one of its call
/// skeletons reads, kept in the leaf's hidden column `hidden`.
#[derive(Clone, Copy)]
struct OuterColumn<'a> {
    qualifier: Option<&'a str>,
    name: &'a str,
    hidden: usize,
}

/// Where one output column of a materialized `SELECT` comes from.
#[derive(Clone, Copy)]
enum Output<'a> {
    /// Computed with the source, in the written column of the same index.
    Written,
    /// Computed with the source, in this hidden column of its `SELECT`.
    Hidden(usize),
    /// A call skeleton run as the row is written.
    Calls(&'a Expr<'a>),
}

/// A `SELECT` whose rows the source materializes: a `UNION ALL` leaf of the
/// written source or of a derived table a [`Reader`] reads.
#[derive(Clone, Copy)]
struct Leaf<'a> {
    /// The leaf with its deferred conditions taken out and each output not
    /// in a written column replaced by NULL.
    select: &'a Select<'a>,
    outputs: &'a [Output<'a>],
    /// Call skeletons of its `WHERE` and inner join conditions, run before
    /// its outputs: a row one of them does not accept is not written.
    filters: &'a [&'a Expr<'a>],
    hidden: &'a [&'a Expr<'a>],
    /// The row columns its call skeletons' correlated subqueries read.
    outer: &'a [OuterColumn<'a>],
    /// The reader of the derived table the leaf belongs to.
    parent: Option<usize>,
    /// Conversions of its outputs to that derived table's column types.
    casts: &'a [Option<ColType>],
}

/// A `SELECT` over one derived table whose rows PostgreSQL's subquery scan
/// pulls one at a time: its `WHERE` and output list run for each row of the
/// table as the row is written.
#[derive(Clone, Copy)]
struct Reader<'a> {
    select: &'a Select<'a>,
    alias: &'a str,
    columns: &'a [DerivedColumn<'a>],
    parent: Option<usize>,
    casts: &'a [Option<ColType>],
    /// The `WITH` query read more than once that this reader reads, by its
    /// index among the source's shared queries.
    share: Option<usize>,
}

/// A `WITH` query the source reads more than once.
#[derive(Clone, Copy)]
struct Share<'a> {
    cte: &'a crate::sql::ast::MaterializedCte<'a>,
    /// Its references in the source.
    readers: usize,
    /// Its references split as row-by-row readers.
    split: usize,
}

/// The rows of the `WITH` queries a deferred source reads more than once, as
/// their first readers computed them: each kept row is the query's row as
/// its readers read it, or a row its own conditions rejected. Kept rows live
/// in the arena's persistent tail and survive a resumed attempt through the
/// write's row progress.
pub(crate) struct SharedReads<'a> {
    /// Each materialized row's position among its shared query's rows.
    positions: &'a [u32],
    /// Kept rows, each encoded as its query's index, whether its conditions
    /// accepted it, then its values. One query's rows are contiguous.
    rows: ArenaList<'a, &'a [u8]>,
    /// Where each query's kept rows start, and how many there are.
    starts: ArenaList<'a, (usize, usize)>,
}

impl<'a> SharedReads<'a> {
    /// The kept rows, to save with an interrupted attempt.
    pub(crate) fn rows(&self) -> &[&'a [u8]] {
        self.rows.as_slice()
    }

    fn kept(&self, share: usize, position: usize) -> Option<&'a [u8]> {
        let (start, count) = self.starts.borrowed_slice()[share];
        (position < count).then(|| self.rows.borrowed_slice()[start + position])
    }

    fn keep(
        &mut self,
        share: usize,
        position: usize,
        values: Option<&[Datum<'a>]>,
        arena: &'a Arena,
    ) -> Result<(), SqlError> {
        let (start, count) = self.starts.borrowed_slice()[share];
        let contiguous = if count == 0 {
            true
        } else {
            start + count == self.rows.len()
        };
        if position != count || !contiguous {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a shared WITH query's rows were read out of order"
            ));
        }
        let mut row = ArenaList::new(arena);
        let share_number = i32::try_from(share).map_err(|_| full())?;
        row.push(Datum::Int4(share_number)).map_err(|_| full())?;
        row.push(Datum::Bool(values.is_some()))
            .map_err(|_| full())?;
        for value in values.unwrap_or(&[]) {
            row.push(*value).map_err(|_| full())?;
        }
        let encoded = encode_projected_persistent_pub(row.as_slice(), arena)?;
        let start = if count == 0 { self.rows.len() } else { start };
        self.rows.push(encoded).map_err(|_| full())?;
        self.starts.as_mut_slice().map_err(|_| full())?[share] = (start, count + 1);
        Ok(())
    }

    /// A kept row's values, or `None` for a row its conditions rejected.
    fn decode(bytes: &'a [u8], arena: &'a Arena) -> Result<Option<&'a [Datum<'a>]>, SqlError> {
        let width = projected_row_width(bytes);
        let row = arena
            .alloc_slice_with(width, |_| Datum::Null)
            .map_err(|_| full())?;
        decode_projected_row_into(bytes, arena, row)?;
        Ok(match row.get(1) {
            Some(Datum::Bool(true)) => Some(&row[2..]),
            Some(Datum::Bool(false)) => None,
            _ => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "a kept shared WITH query row is invalid"
                ));
            }
        })
    }
}

/// The `LIMIT` and `OFFSET` of a written source whose rows PostgreSQL reads
/// one at a time: its limit node stops pulling rows once it has its rows,
/// and an `OFFSET` row runs its conditions and output list unwritten.
#[derive(Clone, Copy)]
struct Window<'a> {
    limit: Option<&'a Expr<'a>>,
    offset: Option<&'a Expr<'a>>,
    /// Every materialized row is a source row, so the source need not
    /// materialize past the window's last row.
    bounded: bool,
}

/// A [`Window`]'s evaluated bounds; `limit` is `u64::MAX` without one.
#[derive(Clone, Copy)]
pub(crate) struct WindowBounds {
    pub(crate) offset: u64,
    pub(crate) limit: u64,
}

impl WindowBounds {
    /// Whether the source has its rows after `counted` source rows. A zero
    /// limit reads none, not even the `OFFSET` rows.
    pub(crate) fn ends_at(self, counted: u64) -> bool {
        self.limit == 0
            || (self.limit != u64::MAX && counted >= self.offset.saturating_add(self.limit))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DeferredSource<'a> {
    /// The materialized source: each leaf's written columns, its leaf
    /// number, then every leaf's hidden columns.
    pub(super) select: &'a Select<'a>,
    /// The output width of the written source.
    pub(super) width: usize,
    leaves: &'a [Leaf<'a>],
    readers: &'a [Reader<'a>],
    /// Where each leaf's hidden columns start among all hidden columns.
    offsets: &'a [usize],
    hidden: &'a [HiddenColumn<'a>],
    window: Option<Window<'a>>,
    /// The window's bounds, once [`Self::bind_window`] evaluated them.
    bounds: Option<WindowBounds>,
    /// How many `WITH` queries the source reads more than once.
    shares: usize,
}

fn volatile_user_call(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
) -> Result<bool, SqlError> {
    if let Expr::Call {
        kind: crate::sql::ast::CallKind::Routine,
        name,
        ..
    } = expression
    {
        let name = name.rsplit('.').next().unwrap_or(name);
        if storage.has_volatile_routine_named(name, txid) {
            return Ok(true);
        }
    }
    match expression {
        Expr::Subquery(select)
        | Expr::RowSubquery { select, .. }
        | Expr::Exists(select)
        | Expr::ArraySubquery(select) => return select_calls(select, storage, txid),
        Expr::InSubquery {
            operand, select, ..
        }
        | Expr::QuantifiedSubquery {
            operand, select, ..
        } => {
            return Ok(
                volatile_user_call(operand, storage, txid)? || select_calls(select, storage, txid)?
            );
        }
        _ => {}
    }
    let mut found = false;
    crate::sql::query::walk_children(expression, &mut |child| {
        found |= volatile_user_call(child, storage, txid)?;
        Ok(())
    })?;
    Ok(found)
}

/// Whether `expression` calls a user routine that returns a set: such an
/// output item multiplies the source's rows, so its calls cannot run later.
fn set_returning_user_call(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
) -> Result<bool, SqlError> {
    if let Expr::Call {
        kind: crate::sql::ast::CallKind::Routine,
        name,
        ..
    } = expression
        && storage.has_set_returning_routine_named(name.rsplit('.').next().unwrap_or(name), txid)
    {
        return Ok(true);
    }
    let mut found = false;
    crate::sql::query::walk_children(expression, &mut |child| {
        found |= set_returning_user_call(child, storage, txid)?;
        Ok(())
    })?;
    Ok(found)
}

fn alloc<'a>(arena: &'a Arena, expression: Expr<'a>) -> Result<&'a Expr<'a>, SqlError> {
    arena
        .alloc(expression)
        .map(|expression| &*expression)
        .map_err(|_| crate::sql::eval::arena_full())
}

/// The call skeleton of `expression`, or `None` where its calls cannot be
/// separated from the rest. A part PostgreSQL may skip (a later `CASE`
/// branch, the right side of `AND`, a `COALESCE` argument) is `conditional`:
/// only its column references are read ahead, so nothing the row would not
/// evaluate can fail early.
fn skeleton<'a>(
    expression: &'a Expr<'a>,
    conditional: bool,
    hidden: &mut ArenaList<'a, &'a Expr<'a>>,
    outer: &mut ArenaList<'a, OuterColumn<'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<&'a Expr<'a>>, SqlError> {
    if matches!(
        expression,
        Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::BitLit(_)
            | Expr::BoundLiteral { .. }
            | Expr::Param(_)
            | Expr::RoutineParam { .. }
    ) {
        // Literals keep their unknown type for routine selection.
        return Ok(Some(expression));
    }
    if !volatile_user_call(expression, storage, txid)?
        && (!conditional || matches!(expression, Expr::Column { .. }))
    {
        let index = hidden.len();
        hidden
            .push(expression)
            .map_err(|_| crate::sql::eval::arena_full())?;
        let name = arena
            .alloc_str(stack_format!(16, "{}", index).as_str())
            .map_err(|_| crate::sql::eval::arena_full())?;
        return alloc(
            arena,
            Expr::Column {
                qualifier: Some(HIDDEN),
                name,
            },
        )
        .map(Some);
    }
    if matches!(
        expression,
        Expr::Subquery(_)
            | Expr::RowSubquery { .. }
            | Expr::Exists(_)
            | Expr::ArraySubquery(_)
            | Expr::InSubquery { .. }
            | Expr::QuantifiedSubquery { .. }
    ) {
        return subquery_skeleton(expression, conditional, hidden, outer, storage, txid, arena);
    }
    let mut part =
        |operand, conditional| skeleton(operand, conditional, hidden, outer, storage, txid, arena);
    let rebuilt = match *expression {
        Expr::Call {
            kind,
            name,
            bound_oid,
            bound_strict,
            source_position,
            args,
            argument_names,
            variadic,
            star: false,
            distinct: false,
            order_by: [],
            over: None,
            filter: None,
        } => {
            // COALESCE, NULLIF, GREATEST and LEAST stop early.
            let lazy = conditional || kind == crate::sql::ast::CallKind::SqlSyntax;
            let mut arguments = ArenaList::new(arena);
            for argument in args {
                let Some(argument) = part(argument, lazy)? else {
                    return Ok(None);
                };
                arguments
                    .push(argument)
                    .map_err(|_| crate::sql::eval::arena_full())?;
            }
            Expr::Call {
                kind,
                name,
                bound_oid,
                bound_strict,
                source_position,
                args: arguments.as_slice(),
                argument_names,
                variadic,
                star: false,
                distinct: false,
                order_by: &[],
                over: None,
                filter: None,
            }
        }
        Expr::Binary {
            source_position,
            operator,
            left,
            right,
        } => {
            // AND and OR stop early.
            let lazy = conditional
                || matches!(
                    operator,
                    crate::sql::ast::BinaryOp::And | crate::sql::ast::BinaryOp::Or
                );
            let (Some(left), Some(right)) = (part(left, conditional)?, part(right, lazy)?) else {
                return Ok(None);
            };
            Expr::Binary {
                source_position,
                operator,
                left,
                right,
            }
        }
        Expr::Unary {
            source_position,
            operator,
            operand,
        } => {
            let Some(operand) = part(operand, conditional)? else {
                return Ok(None);
            };
            Expr::Unary {
                source_position,
                operator,
                operand,
            }
        }
        Expr::Cast {
            source_position,
            operand,
            type_name,
            type_mod,
            binding,
            context,
        } => {
            let Some(operand) = part(operand, conditional)? else {
                return Ok(None);
            };
            Expr::Cast {
                source_position,
                operand,
                type_name,
                type_mod,
                binding,
                context,
            }
        }
        Expr::Collate {
            source_position,
            operand,
            collation,
        } => {
            let Some(operand) = part(operand, conditional)? else {
                return Ok(None);
            };
            Expr::Collate {
                source_position,
                operand,
                collation,
            }
        }
        Expr::IsNull { operand, negated } => {
            let Some(operand) = part(operand, conditional)? else {
                return Ok(None);
            };
            Expr::IsNull { operand, negated }
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
            origin,
        } => {
            // The operand and the first condition always run.
            let operand = match operand {
                Some(operand) => match part(operand, conditional)? {
                    Some(operand) => Some(operand),
                    None => return Ok(None),
                },
                None => None,
            };
            let mut branches = ArenaList::new(arena);
            for (index, (condition, result)) in whens.iter().enumerate() {
                let (Some(condition), Some(result)) = (
                    part(condition, conditional || index > 0)?,
                    part(result, true)?,
                ) else {
                    return Ok(None);
                };
                branches
                    .push((condition, result))
                    .map_err(|_| crate::sql::eval::arena_full())?;
            }
            let otherwise = match otherwise {
                Some(otherwise) => match part(otherwise, true)? {
                    Some(otherwise) => Some(otherwise),
                    None => return Ok(None),
                },
                None => None,
            };
            Expr::Case {
                operand,
                whens: branches.as_slice(),
                otherwise,
                origin,
            }
        }
        _ => return Ok(None),
    };
    alloc(arena, rebuilt).map(Some)
}

/// The skeleton of a subquery node. A correlated one runs as the row is
/// written, as PostgreSQL's subplan runs for each row it reaches, reading the
/// row's columns it names from hidden columns. An uncorrelated one runs once
/// with the source, as PostgreSQL's initPlan does, unless the row may skip
/// it: its calls cannot then run ahead.
fn subquery_skeleton<'a>(
    expression: &'a Expr<'a>,
    conditional: bool,
    hidden: &mut ArenaList<'a, &'a Expr<'a>>,
    outer: &mut ArenaList<'a, OuterColumn<'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<&'a Expr<'a>>, SqlError> {
    let mut references = ArenaList::new(arena);
    let mut stored = Ok(());
    crate::sql::query::subquery_outer_references(
        expression,
        storage,
        txid,
        arena,
        &mut |reference| {
            if stored.is_ok() {
                stored = references.push(reference).map_err(|_| full());
            }
        },
    )?;
    stored?;
    if references.is_empty() {
        if conditional {
            return Ok(None);
        }
        let index = hidden.len();
        hidden.push(expression).map_err(|_| full())?;
        let name = arena
            .alloc_str(stack_format!(16, "{}", index).as_str())
            .map_err(|_| full())?;
        return alloc(
            arena,
            Expr::Column {
                qualifier: Some(HIDDEN),
                name,
            },
        )
        .map(Some);
    }
    for reference in references.as_slice() {
        // An enclosing query's aggregate or a schema-qualified column has
        // no hidden column here.
        let Expr::Column { qualifier, name } = **reference else {
            return Ok(None);
        };
        if outer
            .as_slice()
            .iter()
            .any(|column| column.qualifier == qualifier && column.name == name)
        {
            continue;
        }
        outer
            .push(OuterColumn {
                qualifier,
                name,
                hidden: hidden.len(),
            })
            .map_err(|_| full())?;
        hidden.push(*reference).map_err(|_| full())?;
    }
    Ok(Some(expression))
}

/// Whether the source orders, groups or deduplicates by output `index`,
/// which PostgreSQL then computes before the rows are inserted.
fn output_used_by_source(select: &Select<'_>, index: usize, item: &SelectItem<'_>) -> bool {
    let SelectItem::Expr { expression, alias } = item else {
        return true;
    };
    let names_item = |key: &Expr<'_>| match key {
        Expr::Int(position) => *position == index as i64 + 1,
        Expr::Column {
            qualifier: None,
            name,
        } => alias.is_some_and(|alias| alias == *name),
        key => key == *expression,
    };
    select.order_by.iter().any(|key| names_item(key.expression))
        || select.distinct_on.iter().any(|key| names_item(key))
        || select.group_by.iter().any(|key| names_item(key))
}

fn full() -> SqlError {
    crate::sql::eval::arena_full()
}

/// The `UNION ALL` leaves of `tree` in output order, or `false` when another
/// set operation computes its rows before they are inserted.
fn union_all_leaves<'a>(
    tree: &'a SetTree<'a>,
    leaves: &mut ArenaList<'a, &'a Select<'a>>,
) -> Result<bool, SqlError> {
    match tree {
        SetTree::Select(select) => {
            leaves.push(select).map_err(|_| full())?;
            Ok(true)
        }
        SetTree::Op {
            operator: crate::sql::ast::SetOp::Union,
            all: true,
            left,
            right,
            ..
        } => Ok(union_all_leaves(left, leaves)? && union_all_leaves(right, leaves)?),
        SetTree::Op { .. } => Ok(false),
    }
}

/// Whether `select` calls a volatile user routine anywhere in its clauses or
/// its derived tables.
fn select_calls(select: &Select<'_>, storage: &Storage, txid: u32) -> Result<bool, SqlError> {
    fn tree_calls(tree: &SetTree<'_>, storage: &Storage, txid: u32) -> Result<bool, SqlError> {
        match tree {
            SetTree::Select(select) => select_calls(select, storage, txid),
            SetTree::Op { left, right, .. } => {
                Ok(tree_calls(left, storage, txid)? || tree_calls(right, storage, txid)?)
            }
        }
    }
    if let Some(tree) = select.set_body {
        return tree_calls(tree, storage, txid);
    }
    for item in select.items {
        if let SelectItem::Expr { expression, .. } = item
            && volatile_user_call(expression, storage, txid)?
        {
            return Ok(true);
        }
    }
    for expression in select.where_clause.iter().chain(select.having.iter()) {
        if volatile_user_call(expression, storage, txid)? {
            return Ok(true);
        }
    }
    let Some(from) = select.from else {
        return Ok(false);
    };
    let tables = core::iter::once(&from.base).chain(from.joins.iter().map(|join| &join.table));
    for table in tables {
        if let Some(subquery) = table.subquery
            && select_calls(subquery, storage, txid)?
        {
            return Ok(true);
        }
        for argument in table.func_args.unwrap_or(&[]) {
            if volatile_user_call(argument, storage, txid)? {
                return Ok(true);
            }
        }
    }
    for join in from.joins {
        if let Some(on) = join.on
            && volatile_user_call(on, storage, txid)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `expression` calls a window function.
fn items_call_window(items: &[SelectItem<'_>]) -> Result<bool, SqlError> {
    for item in items {
        if let SelectItem::Expr { expression, .. } = item
            && calls_window(expression)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn calls_window(expression: &Expr<'_>) -> Result<bool, SqlError> {
    if matches!(expression, Expr::Call { over: Some(_), .. }) {
        return Ok(true);
    }
    let mut found = false;
    crate::sql::query::walk_children(expression, &mut |child| {
        found |= calls_window(child)?;
        Ok(())
    })?;
    Ok(found)
}

/// Whether a reader of the derived table `alias` can compute `expression`
/// from one row of the table alone: it names only the table's columns and
/// runs no subquery, aggregate, window or set-returning function.
fn reads_derived_row(
    expression: &Expr<'_>,
    alias: &str,
    columns: &[DerivedColumn<'_>],
    storage: &Storage,
    txid: u32,
) -> Result<bool, SqlError> {
    match expression {
        Expr::Column { qualifier, name } => {
            return Ok(qualifier.is_none_or(|qualifier| qualifier == alias)
                && columns.iter().filter(|column| column.name == *name).count() == 1);
        }
        Expr::WholeRow(_) | Expr::SchemaColumn { .. } | Expr::Call { over: Some(_), .. } => {
            return Ok(false);
        }
        _ => {}
    }
    if expression.contains_subquery()
        || crate::sql::query::expression_has_aggregate_use(expression, storage, txid)
        || set_returning_user_call(expression, storage, txid)?
        || crate::sql::query::expression_has_project_set(expression, storage, txid)
    {
        return Ok(false);
    }
    let mut reads = true;
    crate::sql::query::walk_children(expression, &mut |child| {
        reads = reads && reads_derived_row(child, alias, columns, storage, txid)?;
        Ok(())
    })?;
    Ok(reads)
}

/// The conjuncts of a condition, in order.
fn conjuncts<'a>(
    condition: &'a Expr<'a>,
    parts: &mut ArenaList<'a, &'a Expr<'a>>,
) -> Result<(), SqlError> {
    if let Expr::Binary {
        operator: crate::sql::ast::BinaryOp::And,
        left,
        right,
        ..
    } = condition
    {
        conjuncts(left, parts)?;
        return conjuncts(right, parts);
    }
    parts.push(condition).map_err(|_| full())
}

/// `parts` joined by `AND`, or `None` for no parts.
fn conjunction<'a>(
    parts: &[&'a Expr<'a>],
    arena: &'a Arena,
) -> Result<Option<&'a Expr<'a>>, SqlError> {
    let mut joined: Option<&'a Expr<'a>> = None;
    for part in parts {
        joined = Some(match joined {
            None => part,
            Some(left) => alloc(
                arena,
                Expr::Binary {
                    source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                    operator: crate::sql::ast::BinaryOp::And,
                    left,
                    right: part,
                },
            )?,
        });
    }
    Ok(joined)
}

/// Whether PostgreSQL's planner turns `condition`, a `WHERE` conjunct, into
/// a semi-join with the subquery's rows flattened into the query: an `IN`
/// or `= ANY` subquery (correlated ones too) without grouping, ordering,
/// limits, set operations or volatile output, compared by an operand
/// without volatile calls. Its join reads the subquery's rows, running their
/// calls, before it returns a row, so the condition stays in the
/// materialized source.
fn semi_join_condition(
    condition: &Expr<'_>,
    storage: &Storage,
    txid: u32,
) -> Result<bool, SqlError> {
    let (operand, select) = match *condition {
        Expr::InSubquery {
            operand,
            select,
            negated: false,
        }
        | Expr::QuantifiedSubquery {
            operand,
            select,
            operator: crate::sql::ast::BinaryOp::Eq,
            all: false,
        } => (operand, select),
        _ => return Ok(false),
    };
    if operand.contains_volatile_function().is_some()
        || volatile_user_call(operand, storage, txid)?
        || select.set_body.is_some()
        || !select.with.is_empty()
        || select.distinct
        || !select.distinct_on.is_empty()
        || !select.group_by.is_empty()
        || !select.grouping_sets.is_empty()
        || select.having.is_some()
        || !select.windows.is_empty()
        || !select.order_by.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
        || !select.locking.is_empty()
    {
        return Ok(false);
    }
    for item in select.items {
        let SelectItem::Expr { expression, .. } = item else {
            return Ok(false);
        };
        if crate::sql::query::expression_has_aggregate_use(expression, storage, txid)
            || calls_window(expression)?
            || set_returning_user_call(expression, storage, txid)?
            || crate::sql::query::expression_has_project_set(expression, storage, txid)
            || expression.contains_volatile_function().is_some()
            || volatile_user_call(expression, storage, txid)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Splits a condition into the conjuncts that stay in the materialized
/// source and the call skeletons run per row. `None` when it has no
/// conjunct that can run per row.
#[allow(clippy::type_complexity)]
fn split_condition<'a>(
    condition: &'a Expr<'a>,
    filters: &mut ArenaList<'a, &'a Expr<'a>>,
    hidden: &mut ArenaList<'a, &'a Expr<'a>>,
    outer: &mut ArenaList<'a, OuterColumn<'a>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<Option<&'a Expr<'a>>>, SqlError> {
    let mut parts = ArenaList::new(arena);
    conjuncts(condition, &mut parts)?;
    let mut kept = ArenaList::new(arena);
    let mut split = false;
    for part in parts.as_slice() {
        // Only column values are read ahead: a later condition or output
        // runs nothing for a row an earlier condition rejected.
        let deferred = if volatile_user_call(part, storage, txid)?
            && !semi_join_condition(part, storage, txid)?
        {
            skeleton(part, true, hidden, outer, storage, txid, arena)?
        } else {
            None
        };
        match deferred {
            Some(filter) => {
                filters.push(filter).map_err(|_| full())?;
                split = true;
            }
            None => kept.push(*part).map_err(|_| full())?,
        }
    }
    if !split {
        return Ok(None);
    }
    conjunction(kept.as_slice(), arena).map(Some)
}

/// Splits the volatile user routine calls of an `INSERT ... SELECT` source.
struct Split<'s, 'a> {
    /// The written source.
    root: &'a Select<'a>,
    storage: &'s Storage,
    txid: u32,
    arena: &'a Arena,
    leaves: ArenaList<'a, Leaf<'a>>,
    readers: ArenaList<'a, Reader<'a>>,
    /// Whether anything runs per row.
    per_row: bool,
    /// The written source limits its rows, so no condition can run after
    /// the rows are materialized.
    limited: bool,
    /// The `WITH` queries read more than once that reader splits read.
    shares: ArenaList<'a, Share<'a>>,
    /// Queries read more than once whose readers are not all split: they
    /// run as the source materializes.
    unshared: &'s [&'a crate::sql::ast::MaterializedCte<'a>],
}

impl<'a> Split<'_, 'a> {
    /// Splits one `SELECT` of the source, the derived table of `parent` when
    /// given; `false` when its calls cannot run row by row.
    fn query(
        &mut self,
        select: &'a Select<'a>,
        parent: Option<(usize, &'a [DerivedColumn<'a>])>,
        alone: bool,
    ) -> Result<bool, SqlError> {
        if !self.limited && self.reader(select, parent)? {
            return Ok(true);
        }
        self.leaf(select, parent, alone)
    }

    /// The output types of `select`, or `None` when it cannot be described
    /// here; the source then runs as written.
    fn describe(
        &self,
        select: &'a Select<'a>,
        renamed: Option<&'a [&'a str]>,
    ) -> Result<Option<&'a [DerivedColumn<'a>]>, SqlError> {
        let mut described = [ColDesc::new("", 0, 0); MAX_PROJ];
        let Ok(count) = crate::sql::query::describe_select(
            select,
            self.storage,
            self.txid,
            self.arena,
            &mut described,
            crate::sql::exec::DescriptionTarget::Sql,
            None,
        ) else {
            return Ok(None);
        };
        let mut columns = ArenaList::new(self.arena);
        for (index, column) in described[..count].iter().enumerate() {
            let name = match renamed.and_then(|names| names.get(index)) {
                Some(name) => *name,
                None => self.arena.alloc_str(column.name).map_err(|_| full())?,
            };
            columns
                .push(DerivedColumn {
                    name,
                    type_oid: column.type_oid,
                    type_mod: column.type_mod,
                    collation: match column.collation {
                        crate::sql::ast::Collation::None => None,
                        collation => Some(collation),
                    },
                })
                .map_err(|_| full())?;
        }
        Ok(Some(columns.as_slice()))
    }

    /// The conversions of `select`'s outputs to the derived table's column
    /// types, or `None` when one has no conversion here.
    fn casts(
        &self,
        select: &'a Select<'a>,
        parent: Option<(usize, &'a [DerivedColumn<'a>])>,
    ) -> Result<Option<&'a [Option<ColType>]>, SqlError> {
        let Some((_, columns)) = parent else {
            return Ok(Some(&[]));
        };
        let Some(own) = self.describe(select, None)? else {
            return Ok(None);
        };
        if own.len() != columns.len() {
            return Ok(None);
        }
        let mut casts = ArenaList::new(self.arena);
        for (own, column) in own.iter().zip(columns) {
            let cast = if own.type_oid == column.type_oid {
                None
            } else {
                match ColType::from_oid(column.type_oid) {
                    Some(target) => Some(target),
                    None => return Ok(None),
                }
            };
            casts.push(cast).map_err(|_| full())?;
        }
        Ok(Some(casts.as_slice()))
    }

    /// The query, name and column names of a derived table, or of a `WITH`
    /// query: PostgreSQL's CTE scan pulls such a query's rows as its first
    /// reader reads them. A query read more than once comes with its
    /// [`Share`].
    #[allow(clippy::type_complexity)]
    fn derived_table(
        &self,
        table: &crate::sql::ast::TableRef<'a>,
    ) -> Result<
        Option<(
            &'a Select<'a>,
            &'a str,
            Option<&'a [&'a str]>,
            Option<Share<'a>>,
        )>,
        SqlError,
    > {
        if let Some(derived) = table.subquery {
            return Ok(table
                .alias
                .map(|alias| (derived, alias, table.col_alias, None)));
        }
        let Some(cte) = table.cte else {
            return Ok(None);
        };
        let crate::sql::ast::MaterializedCteSource::Deferred(query) = cte.source else {
            return Ok(None);
        };
        // A correlated query runs with its reader's enclosing row, which a
        // split reader does not see.
        if query.correlated {
            return Ok(None);
        }
        let readers = crate::sql::query::select_relations(self.root, &mut |reference| {
            usize::from(reference.cte.is_some_and(|other| core::ptr::eq(other, cte)))
        });
        // Every reader materializes the query's rows apart, so they must
        // come out alike: a volatile built-in could differ between them.
        let share = if readers == 1 {
            None
        } else if self
            .unshared
            .iter()
            .any(|unshared| core::ptr::eq(*unshared, cte))
            || crate::sql::query::set_tree_calls_volatile_builtin(query.tree)
        {
            return Ok(None);
        } else {
            Some(Share {
                cte,
                readers,
                split: 0,
            })
        };
        let derived = match query.tree {
            SetTree::Select(select) => *select,
            tree => crate::sql::query::wrap_set_tree_with(&[], tree, self.arena)?,
        };
        let names = match table.col_alias {
            Some(renamed) if renamed.len() < cte.column_names.len() => {
                let names = self
                    .arena
                    .alloc_slice_copy(cte.column_names)
                    .map_err(|_| full())?;
                names[..renamed.len()].copy_from_slice(renamed);
                &*names
            }
            Some(renamed) => renamed,
            None => cte.column_names,
        };
        Ok(Some((
            derived,
            table.alias.unwrap_or(table.table),
            Some(names),
            share,
        )))
    }

    /// Whether reader `reader` or one it is read by reads a shared query.
    fn reads_shared(&self, mut reader: Option<usize>) -> bool {
        while let Some(index) = reader {
            let level = &self.readers.borrowed_slice()[index];
            if level.share.is_some() {
                return true;
            }
            reader = level.parent;
        }
        false
    }

    /// Splits a `SELECT` over one derived table whose calls run row by row:
    /// its `WHERE` and output list then run per row of the table.
    fn reader(
        &mut self,
        select: &'a Select<'a>,
        parent: Option<(usize, &'a [DerivedColumn<'a>])>,
    ) -> Result<bool, SqlError> {
        let Some(from) = select.from else {
            return Ok(false);
        };
        let base = from.base;
        let Some((derived, alias, renamed, share)) = self.derived_table(&base)? else {
            return Ok(false);
        };
        // A shared query's row is kept where its reader reads it; one read
        // inside another's rows would be kept twice.
        if share.is_some() && self.reads_shared(parent.map(|(parent, _)| parent)) {
            return Ok(false);
        }
        if select.set_body.is_some()
            || !from.joins.is_empty()
            || base.lateral
            || base.join_members.is_some()
            || select.distinct
            || !select.distinct_on.is_empty()
            || !select.windows.is_empty()
            || !select.group_by.is_empty()
            || !select.grouping_sets.is_empty()
            || select.having.is_some()
            || !select.order_by.is_empty()
            || select.limit.is_some()
            || select.offset.is_some()
            || !select.locking.is_empty()
            || (parent.is_some() && !select.with.is_empty())
            || !derived.with.is_empty()
            || !select_calls(derived, self.storage, self.txid)?
        {
            return Ok(false);
        }
        let mut leaves = ArenaList::new(self.arena);
        match derived.set_body {
            Some(tree) => {
                if !derived.order_by.is_empty()
                    || derived.limit.is_some()
                    || derived.offset.is_some()
                    || !derived.locking.is_empty()
                    || !union_all_leaves(tree, &mut leaves)?
                {
                    return Ok(false);
                }
            }
            None => leaves.push(derived).map_err(|_| full())?,
        }
        let Some(columns) = self.describe(derived, renamed)? else {
            return Ok(false);
        };
        for item in select.items {
            let SelectItem::Expr { expression, .. } = item else {
                return Ok(false);
            };
            if !reads_derived_row(expression, alias, columns, self.storage, self.txid)? {
                return Ok(false);
            }
        }
        if let Some(condition) = select.where_clause
            && !reads_derived_row(condition, alias, columns, self.storage, self.txid)?
        {
            return Ok(false);
        }
        let Some(casts) = self.casts(select, parent)? else {
            return Ok(false);
        };
        let marks = (
            self.leaves.len(),
            self.readers.len(),
            self.per_row,
            self.shares.len(),
        );
        let share = match share {
            Some(share) => Some(
                match self
                    .shares
                    .borrowed_slice()
                    .iter()
                    .position(|known| core::ptr::eq(known.cte, share.cte))
                {
                    Some(known) => known,
                    None => {
                        self.shares.push(share).map_err(|_| full())?;
                        self.shares.len() - 1
                    }
                },
            ),
            None => None,
        };
        let index = self.readers.len();
        self.readers
            .push(Reader {
                select,
                alias,
                columns,
                parent: parent.map(|(parent, _)| parent),
                casts,
                share,
            })
            .map_err(|_| full())?;
        self.per_row = true;
        for leaf in leaves.as_slice() {
            if !self.query(leaf, Some((index, columns)), false)? {
                self.leaves.truncate(marks.0);
                self.readers.truncate(marks.1);
                self.per_row = marks.2;
                self.shares.truncate(marks.3);
                return Ok(false);
            }
        }
        if let Some(share) = share {
            self.shares.as_mut_slice().map_err(|_| full())?[share].split += 1;
        }
        Ok(true)
    }

    /// Splits a `SELECT` whose rows the source materializes. Its output
    /// calls run per row; so do its conditions' calls when nothing computes
    /// the rows as a whole first (ordering, grouping, limits, windows, row
    /// locks). Under `DISTINCT ON`, as PostgreSQL's `Unique` keeps each
    /// first sorted row before the output list runs, only the kept rows'
    /// calls run, each as its row is written.
    fn leaf(
        &mut self,
        select: &'a Select<'a>,
        parent: Option<(usize, &'a [DerivedColumn<'a>])>,
        alone: bool,
    ) -> Result<bool, SqlError> {
        let (storage, txid) = (self.storage, self.txid);
        // `distinct` is set under `DISTINCT ON` too.
        if select.set_body.is_some()
            || select.distinct && select.distinct_on.is_empty()
            || (!alone
                && (!select.order_by.is_empty()
                    || !select.distinct_on.is_empty()
                    || select.limit.is_some()
                    || select.offset.is_some()))
        {
            return Ok(false);
        }
        // A grouped query's `WHERE`, `HAVING` and aggregate inputs run before
        // its first group; its output list runs as each group is read.
        if let Some(having) = select.having
            && volatile_user_call(having, storage, txid)?
        {
            return Ok(false);
        }
        let mut grouped = !select.group_by.is_empty()
            || !select.grouping_sets.is_empty()
            || select.having.is_some();
        let mut windows = !select.windows.is_empty();
        for item in select.items {
            let SelectItem::Expr { expression, .. } = item else {
                return Ok(false);
            };
            // A call in an aggregate's input runs for every row before the
            // first group; a set-returning call expands the output list into
            // several rows.
            let aggregate =
                crate::sql::query::expression_has_aggregate_use(expression, storage, txid);
            if (aggregate && volatile_user_call(expression, storage, txid)?)
                || set_returning_user_call(expression, storage, txid)?
                || crate::sql::query::expression_has_project_set(expression, storage, txid)
            {
                return Ok(false);
            }
            grouped |= aggregate;
            windows |= calls_window(expression)?;
        }
        let ordered = windows
            || grouped
            || self.limited
            || !select.order_by.is_empty()
            || !select.distinct_on.is_empty()
            || select.limit.is_some()
            || select.offset.is_some()
            || !select.locking.is_empty();
        if !ordered && let Some(split) = self.split_leaf(select, parent, true)? {
            self.leaves.push(split).map_err(|_| full())?;
            self.per_row = true;
            return Ok(true);
        }
        let Some(split) = self.split_leaf(select, parent, false)? else {
            return Ok(false);
        };
        self.per_row |= !split.filters.is_empty()
            || split
                .outputs
                .iter()
                .any(|output| matches!(output, Output::Calls(_)));
        self.leaves.push(split).map_err(|_| full())?;
        Ok(true)
    }

    /// The split of a leaf, with its conditions' calls run per row when
    /// `conditions`; `None` when it cannot be split that way.
    fn split_leaf(
        &self,
        select: &'a Select<'a>,
        parent: Option<(usize, &'a [DerivedColumn<'a>])>,
        conditions: bool,
    ) -> Result<Option<Leaf<'a>>, SqlError> {
        let (storage, txid, arena) = (self.storage, self.txid, self.arena);
        let mut filters = ArenaList::new(arena);
        let mut hidden = ArenaList::new(arena);
        let mut outer = ArenaList::new(arena);
        let mut rewritten = *select;
        if conditions {
            let mut split = false;
            if let Some(condition) = select.where_clause
                && let Some(kept) = split_condition(
                    condition,
                    &mut filters,
                    &mut hidden,
                    &mut outer,
                    storage,
                    txid,
                    arena,
                )?
            {
                rewritten.where_clause = kept;
                split = true;
            }
            // An inner join's condition filters the joined rows as `WHERE`
            // does; an outer join's keeps the rows it does not match.
            if let Some(from) = select.from
                && from.joins.iter().all(|join| {
                    matches!(
                        join.kind,
                        crate::sql::ast::JoinKind::Inner
                            | crate::sql::ast::JoinKind::Cross
                            | crate::sql::ast::JoinKind::Comma
                    )
                })
            {
                let joins = arena.alloc_slice_copy(from.joins).map_err(|_| full())?;
                for join in joins.iter_mut() {
                    if let Some(condition) = join.on
                        && let Some(kept) = split_condition(
                            condition,
                            &mut filters,
                            &mut hidden,
                            &mut outer,
                            storage,
                            txid,
                            arena,
                        )?
                    {
                        join.on = Some(kept.unwrap_or(&Expr::Bool(true)));
                        split = true;
                    }
                }
                rewritten.from = Some(crate::sql::ast::FromClause {
                    joins: &*joins,
                    ..from
                });
            }
            if !split {
                return Ok(None);
            }
        }
        let mut items = ArenaList::new(arena);
        let mut outputs = ArenaList::new(arena);
        for (index, item) in select.items.iter().enumerate() {
            let SelectItem::Expr { expression, alias } = item else {
                return Ok(None);
            };
            let (output, written) = if volatile_user_call(expression, storage, txid)?
                || (conditions && !matches!(expression, Expr::Column { .. }))
            {
                if output_used_by_source(select, index, item) {
                    return Ok(None);
                }
                let Some(calls) = skeleton(
                    expression,
                    conditions,
                    &mut hidden,
                    &mut outer,
                    storage,
                    txid,
                    arena,
                )?
                else {
                    return Ok(None);
                };
                (Output::Calls(calls), &Expr::Null)
            } else if parent.is_some() {
                hidden.push(*expression).map_err(|_| full())?;
                (Output::Hidden(hidden.len() - 1), &Expr::Null)
            } else {
                (Output::Written, *expression)
            };
            outputs.push(output).map_err(|_| full())?;
            items
                .push(SelectItem::Expr {
                    expression: written,
                    alias: *alias,
                })
                .map_err(|_| full())?;
        }
        let Some(casts) = self.casts(select, parent)? else {
            return Ok(None);
        };
        rewritten.items = items.as_slice();
        Ok(Some(Leaf {
            select: arena.alloc(rewritten).map_err(|_| full())?,
            outputs: outputs.as_slice(),
            filters: filters.as_slice(),
            hidden: hidden.as_slice(),
            outer: outer.as_slice(),
            parent: parent.map(|(parent, _)| parent),
            casts,
        }))
    }
}

/// Splits the volatile user routine calls out of `select`, or `None` when it
/// has none that PostgreSQL computes row by row.
pub(super) fn defer_source_calls<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<Option<DeferredSource<'a>>, SqlError> {
    // A limit over rows read one at a time applies as they are written; over
    // sorted, windowed or locked rows it limits rows computed first.
    let windowed = (select.limit.is_some() || select.offset.is_some())
        && select.order_by.is_empty()
        && !select.with_ties
        && select.locking.is_empty()
        && select.windows.is_empty()
        && !items_call_window(select.items)?;
    let window = windowed.then_some((select.limit, select.offset));
    let select: &'a Select<'a> = if windowed {
        arena
            .alloc(Select {
                limit: None,
                offset: None,
                ..*select
            })
            .map_err(|_| full())?
    } else {
        select
    };
    let mut sources = ArenaList::new(arena);
    match select.set_body {
        // A sorted set computes every row first.
        Some(tree) if select.order_by.is_empty() => {
            if !union_all_leaves(tree, &mut sources)? {
                return Ok(None);
            }
        }
        Some(_) => return Ok(None),
        None => sources.push(select).map_err(|_| full())?,
    }
    let alone = select.set_body.is_none();
    // A query read more than once shares its rows only when every reader
    // reads them row by row; otherwise it runs as the source materializes.
    let mut unshared = ArenaList::new(arena);
    let split = loop {
        let mut split = Split {
            root: select,
            storage,
            txid,
            arena,
            leaves: ArenaList::new(arena),
            readers: ArenaList::new(arena),
            per_row: false,
            limited: select.set_body.is_some()
                && (select.limit.is_some() || select.offset.is_some()),
            shares: ArenaList::new(arena),
            unshared: unshared.as_slice(),
        };
        for source in sources.as_slice() {
            if !split.query(source, None, alone)? {
                return Ok(None);
            }
        }
        let partial = split
            .shares
            .borrowed_slice()
            .iter()
            .find(|share| share.split != share.readers)
            .map(|share| share.cte);
        let (leaves, readers, per_row, shares) = (
            split.leaves.as_slice(),
            split.readers.as_slice(),
            split.per_row,
            split.shares.len(),
        );
        match partial {
            Some(cte) => unshared.push(cte).map_err(|_| full())?,
            None => break (leaves, readers, per_row, shares),
        }
    };
    let (leaves, readers, per_row, shares) = split;
    if !per_row {
        return Ok(None);
    }
    for source in sources.as_slice() {
        crate::sql::query::require_source_routine_execute(source, storage, txid, arena, outer)?;
    }
    let width = sources.as_slice()[0].items.len();
    // Every leaf has the written columns, its leaf number, then each leaf's
    // hidden columns: its own values and NULL in the other leaves' slots.
    // The NULLs carry the slots' types, so an inner `UNION ALL` of leaves
    // that all hold NULL there does not resolve the slot to `text`.
    let mut offsets = ArenaList::new(arena);
    let mut hidden_columns = ArenaList::new(arena);
    let mut written_types = None;
    for leaf in leaves {
        offsets.push(hidden_columns.len()).map_err(|_| full())?;
        let top = leaf.parent.is_none() && written_types.is_none();
        let mut items = ArenaList::new(arena);
        if top {
            for item in leaf.select.items {
                items.push(*item).map_err(|_| full())?;
            }
        }
        for expression in leaf.hidden {
            items
                .push(SelectItem::Expr {
                    expression,
                    alias: None,
                })
                .map_err(|_| full())?;
        }
        if items.is_empty() {
            continue;
        }
        let described = projection_types(
            arena
                .alloc(Select {
                    items: items.as_slice(),
                    ..*leaf.select
                })
                .map_err(|_| full())?,
            storage,
            txid,
            arena,
            outer,
        )?;
        let (written, hidden) = described.split_at(if top { width } else { 0 });
        if top {
            written_types = Some(written);
        }
        for (&(type_oid, collation), source) in hidden.iter().zip(leaf.hidden) {
            hidden_columns
                .push(HiddenColumn {
                    type_oid,
                    type_mod: -1,
                    collation,
                    source,
                })
                .map_err(|_| full())?;
        }
    }
    let hidden_columns = hidden_columns.as_slice();
    let mut rewritten = ArenaList::new(arena);
    for (number, leaf) in leaves.iter().enumerate() {
        let mut items = ArenaList::new(arena);
        if leaf.parent.is_some() {
            for index in 0..width {
                let expression = match written_types {
                    Some(types) => typed_null(types[index].0, types[index].1, arena)?,
                    None => &Expr::Null,
                };
                items
                    .push(SelectItem::Expr {
                        expression,
                        alias: None,
                    })
                    .map_err(|_| full())?;
            }
        } else {
            for item in leaf.select.items {
                items.push(*item).map_err(|_| full())?;
            }
        }
        items
            .push(SelectItem::Expr {
                expression: alloc(arena, Expr::Int(number as i64))?,
                alias: None,
            })
            .map_err(|_| full())?;
        for (owner, column) in hidden_columns.iter().enumerate() {
            let own = offsets.as_slice()[number] <= owner
                && owner < offsets.as_slice()[number] + leaf.hidden.len();
            items
                .push(SelectItem::Expr {
                    expression: if own {
                        column.source
                    } else {
                        typed_null(column.type_oid, column.collation, arena)?
                    },
                    alias: None,
                })
                .map_err(|_| full())?;
        }
        let leaf_select = Select {
            items: items.as_slice(),
            ..*leaf.select
        };
        rewritten
            .push(&*arena.alloc(leaf_select).map_err(|_| full())?)
            .map_err(|_| full())?;
    }
    let rewritten = rewritten.as_slice();
    let materialized: &'a Select<'a> = if rewritten.len() == 1 && select.set_body.is_none() {
        if readers.is_empty() {
            rewritten[0]
        } else {
            arena
                .alloc(Select {
                    with: select.with,
                    ..*rewritten[0]
                })
                .map_err(|_| full())?
        }
    } else {
        let mut tree: &'a SetTree<'a> = arena
            .alloc(SetTree::Select(rewritten[0]))
            .map_err(|_| full())?;
        for leaf in &rewritten[1..] {
            let right = arena.alloc(SetTree::Select(leaf)).map_err(|_| full())?;
            tree = arena
                .alloc(SetTree::Op {
                    syntax: crate::sql::ast::SetOperationSyntax::Explicit,
                    operator: crate::sql::ast::SetOp::Union,
                    all: true,
                    left: tree,
                    right,
                })
                .map_err(|_| full())?;
        }
        if select.set_body.is_some() {
            arena
                .alloc(Select {
                    set_body: Some(tree),
                    ..*select
                })
                .map_err(|_| full())?
        } else {
            crate::sql::query::wrap_set_tree_with(select.with, tree, arena)?
        }
    };
    Ok(Some(DeferredSource {
        select: materialized,
        width,
        leaves,
        readers,
        offsets: offsets.as_slice(),
        hidden: hidden_columns,
        window: window.map(|(limit, offset)| Window {
            limit,
            offset,
            bounded: leaves.iter().all(|leaf| leaf.filters.is_empty())
                && readers
                    .iter()
                    .all(|reader| reader.select.where_clause.is_none()),
        }),
        bounds: None,
        shares,
    }))
}

/// The output types of `select`.
#[allow(clippy::type_complexity)]
fn projection_types<'a>(
    select: &Select<'_>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<&'a [(i32, Option<crate::sql::ast::Collation>)], SqlError> {
    // The visit rewinds the arena it plans in, so the types wait on the stack.
    let mut described = [(0, None); MAX_PROJ];
    let mut column = 0usize;
    crate::sql::query::visit_projection_types(
        select,
        storage,
        txid,
        arena,
        outer,
        &mut |type_oid, collation| {
            *described.get_mut(column).ok_or_else(|| {
                sql_err!(
                    sqlstate::TOO_MANY_COLUMNS,
                    "target lists can have at most 1664 entries"
                )
            })? = (
                type_oid,
                match collation {
                    crate::sql::ast::Collation::None => None,
                    collation => Some(collation),
                },
            );
            column += 1;
            Ok(())
        },
    )?;
    if column != select.items.len() {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "deferred INSERT source changed its width"
        ));
    }
    arena
        .alloc_slice_copy(&described[..column])
        .map(|types| &*types)
        .map_err(|_| full())
}

/// A NULL of the given type.
fn typed_null<'a>(
    type_oid: i32,
    collation: Option<crate::sql::ast::Collation>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    alloc(
        arena,
        Expr::BoundLiteral {
            value: crate::sql::ast::BoundLiteralValue::CachedDefault(encode_projected_pub(
                &[Datum::Null],
                arena,
            )?),
            type_oid,
            type_mod: -1,
            collation,
            source: &Expr::Null,
        },
    )
}

/// Whether a condition's value accepts the row.
fn accepts(value: Datum<'_>) -> bool {
    matches!(value, Datum::Bool(true))
}

impl<'a> DeferredSource<'a> {
    /// Evaluates the window's bounds, as PostgreSQL's limit node does before
    /// it reads a row, and returns the query that materializes the source:
    /// one that stops at the window's last row when every row it reads is a
    /// source row.
    pub(super) fn bind_window(
        &mut self,
        arena: &'a Arena,
        params: &[Datum<'a>],
        hooks: &EvalHooks<'_, 'a>,
        outer: Option<&dyn ColumnLookup<'a>>,
    ) -> Result<&'a Select<'a>, SqlError> {
        let Some(window) = self.window else {
            return Ok(self.select);
        };
        let offset = eval_offset_pub(window.offset, arena, params, hooks, outer)?;
        let limit = eval_limit_pub(window.limit, arena, params, hooks, outer)?;
        self.bounds = Some(WindowBounds { offset, limit });
        if !window.bounded || limit == u64::MAX {
            return Ok(self.select);
        }
        let rows = i64::try_from(offset.saturating_add(limit)).unwrap_or(i64::MAX);
        arena
            .alloc(Select {
                limit: Some(alloc(arena, Expr::Int(rows))?),
                ..*self.select
            })
            .map(|select| &*select)
            .map_err(|_| full())
    }

    /// The window's bounds, once evaluated.
    pub(super) fn bounds(&self) -> Option<WindowBounds> {
        self.bounds
    }

    /// The reader of a shared query that `leaf`'s rows reach, and the
    /// query's index.
    fn shared_reader(&self, leaf: &Leaf<'a>) -> Option<(usize, usize)> {
        let mut reader = leaf.parent;
        while let Some(index) = reader {
            let level = &self.readers[index];
            if let Some(share) = level.share {
                return Some((index, share));
            }
            reader = level.parent;
        }
        None
    }

    /// The shared query rows for the materialized `rows`, with the rows an
    /// earlier attempt kept; `None` when the source reads no query more
    /// than once.
    pub(super) fn shared_reads(
        &self,
        rows: &[&[u8]],
        kept: Option<&[&[u8]]>,
        arena: &'a Arena,
    ) -> Result<Option<SharedReads<'a>>, SqlError> {
        if self.shares == 0 {
            return Ok(None);
        }
        let positions = arena
            .alloc_slice_with(rows.len(), |_| 0u32)
            .map_err(|_| full())?;
        let counts = arena
            .alloc_slice_with(self.readers.len(), |_| 0u32)
            .map_err(|_| full())?;
        for (row, position) in rows.iter().zip(positions.iter_mut()) {
            let mark = arena.mark();
            let number = decode_projected_col_record(row, self.width, arena)
                .and_then(|leaf| self.leaf_number_of(leaf));
            // SAFETY: only the leaf number escapes the decoded column.
            unsafe { arena.rewind_to(mark) };
            let leaf = self.leaves.get(number?).ok_or_else(|| {
                sql_err!(sqlstate::INTERNAL_ERROR, "deferred source leaf is invalid")
            })?;
            if let Some((reader, _)) = self.shared_reader(leaf) {
                *position = counts[reader];
                counts[reader] += 1;
            }
        }
        let mut reads = SharedReads {
            positions,
            rows: ArenaList::new_persistent(arena),
            starts: ArenaList::new_persistent(arena),
        };
        for _ in 0..self.shares {
            reads.starts.push((0, 0)).map_err(|_| full())?;
        }
        for row in kept.unwrap_or(&[]) {
            let share = match decode_projected_col_record(row, 0, arena)? {
                Datum::Int4(share) => usize::try_from(share).ok(),
                _ => None,
            }
            .filter(|share| *share < self.shares)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "a kept shared WITH query row is invalid"
                )
            })?;
            let copy = arena
                .alloc_persistent_slice_with(row.len(), |index| row[index])
                .map_err(|_| full())?;
            let (start, count) = reads.starts.borrowed_slice()[share];
            let start = if count == 0 { reads.rows.len() } else { start };
            reads.rows.push(&*copy).map_err(|_| full())?;
            reads.starts.as_mut_slice().map_err(|_| full())?[share] = (start, count + 1);
        }
        Ok(Some(reads))
    }

    /// The leaf number a materialized row holds after its written columns.
    fn leaf_number_of(&self, leaf: Datum<'_>) -> Result<usize, SqlError> {
        let invalid = || sql_err!(sqlstate::INTERNAL_ERROR, "deferred source leaf is invalid");
        let leaf = match leaf {
            Datum::Int4(leaf) => i64::from(leaf),
            Datum::Int8(leaf) => leaf,
            _ => return Err(invalid()),
        };
        usize::try_from(leaf).map_err(|_| invalid())
    }

    /// Runs one materialized source row's per-row work: its leaf's filters
    /// and output calls, then each reader of its derived tables. `None` when
    /// a condition rejects the row. `shared` holds the shared query rows and
    /// this row's index among the materialized rows: a row of a query read
    /// more than once that an earlier reader computed reads its kept result.
    pub(super) fn evaluate(
        &self,
        row: &'a mut [Datum<'a>],
        shared: Option<(&core::cell::RefCell<SharedReads<'a>>, usize)>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        hooks: &EvalHooks<'_, 'a>,
    ) -> Result<Option<&'a [Datum<'a>]>, SqlError> {
        let invalid = || sql_err!(sqlstate::INTERNAL_ERROR, "deferred source leaf is invalid");
        let number = self.leaf_number_of(row.get(self.width).copied().unwrap_or(Datum::Null))?;
        let (written, rest) = row.split_at_mut(self.width);
        let Some((_, hidden)) = rest.split_first() else {
            return Err(invalid());
        };
        let (Some(leaf), Some(&offset)) = (self.leaves.get(number), self.offsets.get(number))
        else {
            return Err(invalid());
        };
        // The shared query this row belongs to, its reader and its position.
        let share = match (self.shared_reader(leaf), shared) {
            (Some((reader, share)), Some((reads, index))) => {
                let position = *reads.borrow().positions.get(index).ok_or_else(invalid)?;
                Some((reader, share, position as usize, reads))
            }
            (Some(_), None) => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "a shared WITH query row has no kept rows"
                ));
            }
            (None, _) => None,
        };
        let keep = |values: Option<&[Datum<'a>]>| -> Result<(), SqlError> {
            match share {
                Some((_, share, position, reads)) => {
                    reads.borrow_mut().keep(share, position, values, arena)
                }
                None => Ok(()),
            }
        };
        let (mut reader, mut values, mut reached) =
            match share.and_then(|(reader, share, position, reads)| {
                reads
                    .borrow()
                    .kept(share, position)
                    .map(|kept| (reader, kept))
            }) {
                Some((reader, kept)) => match SharedReads::decode(kept, arena)? {
                    Some(values) => (reader, values, true),
                    None => return Ok(None),
                },
                None => {
                    let row = OuterRow {
                        columns: leaf.outer,
                        types: &self.hidden[offset..],
                        values: &hidden[offset..],
                    };
                    let run = |expression: &'a Expr<'a>| -> Result<Datum<'a>, SqlError> {
                        let bound = self.bind(expression, offset, hidden, arena)?;
                        eval_full(bound, arena, params, &row, hooks)
                    };
                    for filter in leaf.filters {
                        if !accepts(run(filter)?) {
                            keep(None)?;
                            return Ok(None);
                        }
                    }
                    let Some(reader) = leaf.parent else {
                        for (index, output) in leaf.outputs.iter().enumerate() {
                            if let Output::Calls(calls) = output {
                                written[index] = run(calls)?;
                            }
                        }
                        return Ok(Some(&*written));
                    };
                    let values = arena
                        .alloc_slice_with(leaf.outputs.len(), |_| Datum::Null)
                        .map_err(|_| full())?;
                    for (index, output) in leaf.outputs.iter().enumerate() {
                        values[index] = match *output {
                            Output::Hidden(column) => hidden[offset + column],
                            Output::Calls(calls) => run(calls)?,
                            Output::Written => written[index],
                        };
                    }
                    convert(values, leaf.casts, arena)?;
                    (reader, &*values, share.is_none())
                }
            };
        loop {
            if !reached && share.is_some_and(|(at, ..)| at == reader) {
                keep(Some(values))?;
                reached = true;
            }
            let level = &self.readers[reader];
            let read = |expression: &'a Expr<'a>, values: &[Datum<'a>]| {
                let bound = read_columns(expression, level, values, arena)?;
                eval_full(bound, arena, params, &NO_TRIGGER_DML_COLUMNS, hooks)
            };
            if let Some(condition) = level.select.where_clause
                && !accepts(read(condition, values)?)
            {
                if !reached {
                    keep(None)?;
                }
                return Ok(None);
            }
            let next = arena
                .alloc_slice_with(level.select.items.len(), |_| Datum::Null)
                .map_err(|_| full())?;
            for (slot, item) in next.iter_mut().zip(level.select.items) {
                let SelectItem::Expr { expression, .. } = item else {
                    return Err(invalid());
                };
                *slot = read(expression, values)?;
            }
            convert(next, level.casts, arena)?;
            values = next;
            match level.parent {
                Some(parent) => reader = parent,
                None => return Ok(Some(values)),
            }
        }
    }

    /// The skeleton with this row's hidden values as typed literals.
    fn bind(
        &self,
        expression: &'a Expr<'a>,
        offset: usize,
        values: &[Datum<'a>],
        arena: &'a Arena,
    ) -> Result<&'a Expr<'a>, SqlError> {
        let rebuilt = match *expression {
            Expr::Column {
                qualifier: Some(HIDDEN),
                name,
            } => {
                let index = offset
                    + name.parse::<usize>().map_err(|_| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "deferred source column is invalid"
                        )
                    })?;
                let column = &self.hidden[index];
                Expr::BoundLiteral {
                    value: crate::sql::ast::BoundLiteralValue::CachedDefault(encode_projected_pub(
                        &[values[index]],
                        arena,
                    )?),
                    type_oid: column.type_oid,
                    type_mod: column.type_mod,
                    collation: column.collation,
                    source: column.source,
                }
            }
            Expr::Call {
                kind,
                name,
                bound_oid,
                bound_strict,
                source_position,
                args,
                argument_names,
                variadic,
                star,
                distinct,
                order_by,
                over,
                filter,
            } => {
                let mut arguments = ArenaList::new(arena);
                for argument in args {
                    arguments
                        .push(self.bind(argument, offset, values, arena)?)
                        .map_err(|_| crate::sql::eval::arena_full())?;
                }
                Expr::Call {
                    kind,
                    name,
                    bound_oid,
                    bound_strict,
                    source_position,
                    args: arguments.as_slice(),
                    argument_names,
                    variadic,
                    star,
                    distinct,
                    order_by,
                    over,
                    filter,
                }
            }
            Expr::Binary {
                source_position,
                operator,
                left,
                right,
            } => Expr::Binary {
                source_position,
                operator,
                left: self.bind(left, offset, values, arena)?,
                right: self.bind(right, offset, values, arena)?,
            },
            Expr::Unary {
                source_position,
                operator,
                operand,
            } => Expr::Unary {
                source_position,
                operator,
                operand: self.bind(operand, offset, values, arena)?,
            },
            Expr::Cast {
                source_position,
                operand,
                type_name,
                type_mod,
                binding,
                context,
            } => Expr::Cast {
                source_position,
                operand: self.bind(operand, offset, values, arena)?,
                type_name,
                type_mod,
                binding,
                context,
            },
            Expr::Collate {
                source_position,
                operand,
                collation,
            } => Expr::Collate {
                source_position,
                operand: self.bind(operand, offset, values, arena)?,
                collation,
            },
            Expr::IsNull { operand, negated } => Expr::IsNull {
                operand: self.bind(operand, offset, values, arena)?,
                negated,
            },
            Expr::Case {
                operand,
                whens,
                otherwise,
                origin,
            } => {
                let mut branches = ArenaList::new(arena);
                for (condition, result) in whens {
                    branches
                        .push((
                            self.bind(condition, offset, values, arena)?,
                            self.bind(result, offset, values, arena)?,
                        ))
                        .map_err(|_| crate::sql::eval::arena_full())?;
                }
                Expr::Case {
                    operand: operand
                        .map(|operand| self.bind(operand, offset, values, arena))
                        .transpose()?,
                    whens: branches.as_slice(),
                    otherwise: otherwise
                        .map(|otherwise| self.bind(otherwise, offset, values, arena))
                        .transpose()?,
                    origin,
                }
            }
            _ => return Ok(expression),
        };
        alloc(arena, rebuilt)
    }
}

/// The columns of a leaf's row that its correlated subqueries read.
struct OuterRow<'r, 'a> {
    columns: &'r [OuterColumn<'a>],
    types: &'r [HiddenColumn<'a>],
    values: &'r [Datum<'a>],
}

impl OuterRow<'_, '_> {
    fn find(&self, qualifier: Option<&str>, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .find(|column| column.qualifier == qualifier && column.name == name)
            .map(|column| column.hidden)
    }
}

impl<'a> ColumnLookup<'a> for OuterRow<'_, 'a> {
    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        match self.find(qualifier, name) {
            Some(index) => Ok(self.values[index]),
            None => NO_TRIGGER_DML_COLUMNS.lookup(qualifier, name),
        }
    }

    fn is_empty_scope(&self) -> bool {
        self.columns.is_empty()
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        self.find(qualifier, name)
            .and_then(|index| ColType::from_oid(self.types[index].type_oid))
    }

    fn column_type_oid(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        self.find(qualifier, name)
            .map(|index| self.types[index].type_oid)
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        self.find(qualifier, name)
            .map_or(-1, |index| self.types[index].type_mod)
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> crate::sql::ast::Collation {
        self.find(qualifier, name)
            .and_then(|index| self.types[index].collation)
            .unwrap_or(crate::sql::ast::Collation::None)
    }
}

/// Converts a row of a derived table's leaf to the table's column types.
fn convert<'a>(
    values: &mut [Datum<'a>],
    casts: &[Option<ColType>],
    arena: &'a Arena,
) -> Result<(), SqlError> {
    for (value, cast) in values.iter_mut().zip(casts) {
        if let Some(target) = cast
            && !matches!(value, Datum::Null)
        {
            *value = crate::sql::eval::cast_to(*value, *target, arena)?;
        }
    }
    Ok(())
}

/// `expression` of `reader` with the derived table's columns bound to one
/// row's values as typed literals.
fn read_columns<'a>(
    expression: &'a Expr<'a>,
    reader: &Reader<'a>,
    values: &[Datum<'a>],
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    struct Failed(SqlError);
    impl From<crate::mem::arena::ArenaFull> for Failed {
        fn from(_: crate::mem::arena::ArenaFull) -> Self {
            Self(full())
        }
    }
    crate::sql::ast::rewrite_expression(expression, arena, &mut |node| {
        let Expr::Column { qualifier, name } = node else {
            return Ok(None);
        };
        if qualifier.is_some_and(|qualifier| qualifier != reader.alias) {
            return Ok(None);
        }
        let Some(index) = reader
            .columns
            .iter()
            .position(|column| column.name == *name)
        else {
            return Ok(None);
        };
        let column = reader.columns[index];
        let value = encode_projected_pub(&[values[index]], arena).map_err(Failed)?;
        alloc(
            arena,
            Expr::BoundLiteral {
                value: crate::sql::ast::BoundLiteralValue::CachedDefault(value),
                type_oid: column.type_oid,
                type_mod: column.type_mod,
                collation: column.collation,
                source: node,
            },
        )
        .map(Some)
        .map_err(Failed)
    })
    .map_err(|Failed(error)| error)
}
