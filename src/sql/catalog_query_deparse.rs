//! PostgreSQL's `get_query_def`: a stored query printed in the indented
//! layout `pg_get_viewdef` and `pg_get_ruledef` use.
//!
//! The query's FROM items become a scope of [`Joined`] items, one query level
//! after another, from which column references are qualified and typed as
//! PostgreSQL's range table and namespaces qualify them. Each level's items
//! get unique printed names (`t1_1` for a second `t1` under a query that
//! already names `t1`), as `set_rtable_names` assigns them, and their
//! columns the names `set_using_names`, `set_relation_column_names` and
//! `set_join_column_names` choose ([`ColumnPass`]). Shapes outside this
//! coverage mark the output unsupported.
//! Source: <https://github.com/postgres/postgres/blob/REL_18_6/src/backend/utils/adt/ruleutils.c>
//! (`get_query_def`, `get_select_query_def`, `get_basic_select_query`,
//! `get_setop_query`, `get_with_clause`, `get_target_list`,
//! `get_from_clause_item`, `get_rule_groupingset`, `get_rule_windowspec`).

use super::{Column, ColumnNames, Columns, Context, Joined, Output, arena_full, write_identifier};
use crate::mem::arena::{ArenaList, ArenaString};
use crate::sql::ast::{
    Expr, FrameBound, FrameExclusion, FrameUnits, FromClause, GroupingElement, JoinKind,
    LockStrength, LockWait, OrderBy, RelationInheritance, Select, SelectItem, SetOp, SetTree,
    TableRef, TableSampleMethod, WindowSpec,
};
use crate::sql::types::{ColType, oid};
use crate::sql::{Arena, SqlError, Storage};

const STD: i32 = 8;
const JOIN: i32 = 4;
const VAR: i32 = 4;
const LIMIT: i32 = 40;
/// `record[]`, a `SEARCH DEPTH FIRST` sequence and a `CYCLE` path.
const RECORD_ARRAY: i32 = 2287;
/// The most items one query level's merged `USING` columns can hide.
const MAX_LEVEL_ITEMS: usize = 64;

/// What a query is printed against.
#[derive(Clone, Copy)]
pub(super) struct Writer<'r> {
    pub storage: &'r Storage,
    pub txid: u32,
    pub pretty: bool,
    /// The relation identities a stored view captured at CREATE.
    pub dependencies: Option<crate::storage::StoredQueryDependencyView<'r>>,
    /// A rule's query, whose range table also holds `OLD` and `NEW`.
    pub qualify: bool,
}

/// How a query's output columns are named.
#[derive(Clone, Copy)]
pub(super) struct Naming<'n> {
    /// The names its consumer gives the columns (a view's columns).
    pub names: Option<&'n [&'n str]>,
    /// `colNamesVisible`: whether a column's own name needs no `AS`.
    pub visible: bool,
    /// An `INSERT ... SELECT` source, whose untyped literals stay unknown
    /// until the target columns coerce them.
    pub unknown: bool,
}

impl Output<'_> {
    /// `appendContextKeyword`: a new line indented to the current level.
    pub(super) fn keyword(
        &mut self,
        text: &str,
        before: i32,
        after: i32,
        plus: i32,
    ) -> Result<(), SqlError> {
        self.indent += before;
        let kept = self.text.as_str().trim_end_matches(' ').len();
        self.text.truncate(kept);
        self.push("\n")?;
        let amount = if self.indent < LIMIT {
            self.indent.max(0) + plus
        } else {
            (LIMIT + (self.indent - LIMIT) / (STD / 2)) % LIMIT + plus
        };
        self.push_spaces(amount.max(0) as usize)?;
        self.push(text)?;
        self.indent = (self.indent + after).max(0);
        Ok(())
    }

    /// A buffer for one piece whose placement depends on its length.
    pub(super) fn piece(&self) -> Self {
        Output {
            arena: self.arena,
            text: ArenaString::new(self.arena),
            supported: true,
            indent: self.indent,
            wrap: self.wrap,
            layout: self.layout,
        }
    }

    /// Appends a piece built with [`Self::piece`].
    fn absorb(&mut self, piece: &Output<'_>) -> Result<(), SqlError> {
        self.supported &= piece.supported;
        self.indent = piece.indent;
        self.push(piece.text.as_str())
    }

    /// The length of the current output line.
    fn line(&self) -> usize {
        let text = self.text.as_str();
        text.rfind('\n')
            .map_or(text.len(), |at| text.len() - at - 1)
    }
}

fn full<T>(_: T) -> SqlError {
    arena_full()
}

fn push_name(output: &mut Output<'_>, name: &str) -> Result<(), SqlError> {
    let mut identifier = crate::util::StackStr::<130>::new();
    write_identifier(&mut identifier, name);
    output.push(identifier.as_str())
}

/// The scope a nested query sees: the enclosing scope one level further out.
fn outward<'x>(scope: &[Joined<'x>], arena: &'x Arena) -> Result<&'x [Joined<'x>], SqlError> {
    arena
        .alloc_slice_with(scope.len(), |index| Joined {
            level: scope[index].level.saturating_add(1),
            ..scope[index]
        })
        .map(|slice| &*slice)
        .map_err(full)
}

/// Whether `name` is already some item's printed name.
fn reserved(scope: &[Joined<'_>], taken: &[Joined<'_>], name: &str) -> bool {
    scope
        .iter()
        .chain(taken)
        .any(|joined| !joined.cte && joined.printed == name)
}

/// `set_rtable_names`: `name`, or `name_N` for the first free `N`.
fn unique<'x>(
    scope: &[Joined<'_>],
    taken: &[Joined<'_>],
    name: &'x str,
    arena: &'x Arena,
) -> Result<&'x str, SqlError> {
    if !reserved(scope, taken, name) {
        return Ok(name);
    }
    for suffix in 1.. {
        let candidate = crate::stack_format!(140, "{}_{}", name, suffix);
        if !reserved(scope, taken, candidate.as_str()) {
            return arena.alloc_str(candidate.as_str()).map_err(full);
        }
    }
    unreachable!("an unused suffix exists")
}

/// A single-row or several-row `VALUES` list: its rows.
fn values_rows<'x>(
    select: &'x Select<'x>,
    rows: &mut ArenaList<'x, &'x Select<'x>>,
) -> Result<bool, SqlError> {
    fn leaves<'x>(
        tree: &'x SetTree<'x>,
        rows: &mut ArenaList<'x, &'x Select<'x>>,
    ) -> Result<bool, SqlError> {
        match tree {
            SetTree::Select(select) if select.written.values => {
                rows.push(select).map_err(full)?;
                Ok(true)
            }
            SetTree::Select(_) => Ok(false),
            SetTree::Op {
                syntax: crate::sql::ast::SetOperationSyntax::Values,
                left,
                right,
                ..
            } => Ok(leaves(left, rows)? && leaves(right, rows)?),
            SetTree::Op { .. } => Ok(false),
        }
    }
    if !select.order_by.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
        || !select.locking.is_empty()
    {
        return Ok(false);
    }
    match select.set_body {
        Some(tree) => leaves(tree, rows),
        None if select.written.values => {
            rows.push(select).map_err(full)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// One output column of an analyzed query.
#[derive(Clone, Copy)]
struct Target<'x> {
    expression: &'x Expr<'x>,
    /// The name the query gives it (`tle->resname`).
    name: &'x str,
    /// A searched `CASE` printed as an indented block.
    case_block: bool,
}

/// A query level ready to print: its scope and analyzed target list.
struct Level<'x> {
    scope: &'x [Joined<'x>],
    /// The level's own items (the front of `scope`).
    own: usize,
    targets: &'x [Target<'x>],
}

impl<'r> Writer<'r> {
    fn context<'x>(
        &self,
        scope: &'x [Joined<'x>],
        nested: bool,
        own: usize,
        arena: &'x Arena,
    ) -> Context<'x>
    where
        'r: 'x,
    {
        Context {
            storage: self.storage,
            txid: self.txid,
            arena,
            dependencies: self.dependencies,
            table: None,
            parameters: &[],
            joined: scope,
            pretty: self.pretty,
            qualify: self.qualify || nested || own != 1,
            domain_value: None,
            sublinks: None,
            references: None,
            folded: false,
            order_targets: None,
            bare: None,
        }
    }

    /// Binds one query level's expression (its subqueries are bound as
    /// their own levels) to the routines and types the view captured.
    fn bind<'x>(
        &self,
        expression: &'x Expr<'x>,
        arena: &'x Arena,
    ) -> Result<&'x Expr<'x>, SqlError> {
        match self.dependencies {
            Some(dependencies) => crate::sql::query::bind_stored_level_expression(
                expression,
                self.storage,
                self.txid,
                dependencies,
                arena,
            ),
            None => Ok(expression),
        }
    }

    /// The output columns' names and types of `select`, read under `scope`.
    pub(super) fn output_columns<'x>(
        &self,
        scope: &'x [Joined<'x>],
        select: &'x Select<'x>,
        arena: &'x Arena,
    ) -> Result<Option<&'x [Column<'x>]>, SqlError>
    where
        'r: 'x,
    {
        let mut rows = ArenaList::new(arena);
        if values_rows(select, &mut rows)? {
            let rows = rows.as_slice();
            let context = self.context(scope, true, 0, arena);
            let width = rows[0].items.len();
            let mut columns = ArenaList::new(arena);
            for column in 0..width {
                let name = arena
                    .alloc_str_display(format_args!("column{}", column + 1))
                    .map_err(full)?;
                let type_oid = values_type(&context, rows, column)?;
                columns
                    .push(Column {
                        name,
                        type_oid,
                        merged: None,
                        type_mod: -1,
                    })
                    .map_err(full)?;
            }
            return Ok(Some(columns.as_slice()));
        }
        let mut select = select;
        while let Some(tree) = select.set_body {
            let mut leftmost = tree;
            while let SetTree::Op { left, .. } = leftmost {
                leftmost = left;
            }
            let SetTree::Select(leaf) = leftmost else {
                return Ok(None);
            };
            select = leaf;
        }
        let Some(level) = self.level(scope, select, true, arena)? else {
            return Ok(None);
        };
        let context = self.context(level.scope, true, level.own, arena);
        let mut columns = ArenaList::new(arena);
        for target in level.targets {
            columns
                .push(Column {
                    name: target.name,
                    type_oid: context.type_of(target.expression)?,
                    merged: None,
                    type_mod: -1,
                })
                .map_err(full)?;
        }
        Ok(Some(columns.as_slice()))
    }

    /// Builds one query level's scope and expands its target list.
    fn level<'x>(
        &self,
        around: &'x [Joined<'x>],
        select: &'x Select<'x>,
        bind: bool,
        arena: &'x Arena,
    ) -> Result<Option<Level<'x>>, SqlError>
    where
        'r: 'x,
    {
        let Some(ctes) = self.ctes(around, select, arena)? else {
            return Ok(None);
        };
        let mut builder = Builder::new(*self, ctes, arena);
        let mut parts = ArenaList::new(arena);
        let mut roots = ArenaList::new(arena);
        if let Some(from) = &select.from {
            for segment in segments(from, arena)? {
                let Some((part, root)) = builder.segment(segment.0, segment.1)? else {
                    return Ok(None);
                };
                parts.push(part).map_err(full)?;
                roots.push(root).map_err(full)?;
            }
        }
        if builder.entries.len() > MAX_LEVEL_ITEMS {
            return Ok(None);
        }
        let own = builder.entries.len();
        let Some(scope) = builder.scope(roots.as_slice())? else {
            return Ok(None);
        };
        let mut targets = ArenaList::new(arena);
        let star = |targets: &mut ArenaList<'x, Target<'x>>,
                    part: &[(u16, u16)]|
         -> Result<(), SqlError> {
            for &(entry, column) in part {
                let joined = &scope[usize::from(entry)];
                let name = joined.columns.name(usize::from(column));
                let qualifier = (joined.addressable
                    && joined.columns.merged(usize::from(column)).is_none())
                .then_some(joined.name);
                let expression = arena
                    .alloc(Expr::Column { qualifier, name })
                    .map_err(full)?;
                targets
                    .push(Target {
                        expression,
                        name,
                        case_block: false,
                    })
                    .map_err(full)?;
            }
            Ok(())
        };
        for item in select.items {
            match item {
                SelectItem::Expr { expression, alias } => {
                    // The column is named as written, before its names are
                    // bound to their current spellings.
                    let written = *expression;
                    let expression = if bind {
                        self.bind(expression, arena)?
                    } else {
                        expression
                    };
                    let case_block = matches!(
                        expression,
                        Expr::Case {
                            origin: crate::sql::ast::CaseOrigin::Written,
                            ..
                        }
                    );
                    targets
                        .push(Target {
                            expression,
                            name: alias.unwrap_or_else(|| crate::sql::exec::derived_name(written)),
                            case_block,
                        })
                        .map_err(full)?;
                }
                SelectItem::Wildcard(_) => {
                    for part in parts.as_slice() {
                        star(&mut targets, part)?;
                    }
                }
                SelectItem::TableWildcard(name) => {
                    let Some(entry) = scope[..own]
                        .iter()
                        .position(|joined| joined.addressable && joined.name == *name)
                    else {
                        return Ok(None);
                    };
                    let columns = scope[entry].columns.len();
                    let part = arena
                        .alloc_slice_with(columns, |column| (entry as u16, column as u16))
                        .map_err(full)?;
                    star(&mut targets, part)?;
                }
                SelectItem::RecordStar(_) => return Ok(None),
            }
        }
        Ok(Some(Level {
            scope,
            own,
            targets: targets.as_slice(),
        }))
    }

    /// The `WITH` queries a level's FROM items can name, then `around`.
    fn ctes<'x>(
        &self,
        around: &'x [Joined<'x>],
        select: &'x Select<'x>,
        arena: &'x Arena,
    ) -> Result<Option<&'x [Joined<'x>]>, SqlError>
    where
        'r: 'x,
    {
        if select.with.is_empty() {
            return Ok(Some(around));
        }
        let count = select.with.len();
        let mut entries = ArenaList::new(arena);
        // Undefined columns until each query is analyzed in written order.
        for cte in select.with {
            entries
                .push(Joined {
                    name: cte.name,
                    printed: "",
                    columns: Columns::Derived(&[]),
                    unqualified: false,
                    addressable: false,
                    level: 0,
                    row_type: None,
                    hides: 0,
                    cte: true,
                    column_names: ColumnNames::OWN,
                })
                .map_err(full)?;
        }
        for entry in around {
            entries.push(*entry).map_err(full)?;
        }
        let scope = entries.into_mut_slice().map_err(full)?;
        for (index, cte) in select.with.iter().enumerate() {
            if cte.dml.is_some() {
                return Ok(None);
            }
            // A query sees the earlier queries; a recursive one, itself.
            let visible: &'x [Joined<'x>] = {
                let copy = arena.alloc_slice_copy(&scope[..]).map_err(full)?;
                for (later, entry) in copy.iter_mut().enumerate().take(count) {
                    if later > index || (later == index && !cte.recursive) {
                        entry.name = "";
                    }
                }
                outward(copy, arena)?
            };
            let Some(columns) = self.output_columns(visible, cte.query, arena)? else {
                return Ok(None);
            };
            let columns = rename(columns, cte.columns, arena)?;
            let Some(mut columns) = columns else {
                return Ok(None);
            };
            // `SEARCH` and `CYCLE` add their sequence, mark and path columns.
            if cte.search.is_some() || cte.cycle.is_some() {
                let context = self.context(visible, true, 0, arena);
                let mut extended = ArenaList::new(arena);
                for column in columns {
                    extended.push(*column).map_err(full)?;
                }
                if let Some(search) = cte.search {
                    extended
                        .push(Column {
                            name: search.sequence_column,
                            type_oid: Some(match search.order {
                                crate::sql::ast::CteSearchOrder::DepthFirst => RECORD_ARRAY,
                                crate::sql::ast::CteSearchOrder::BreadthFirst => oid::RECORD,
                            }),
                            merged: None,
                            type_mod: -1,
                        })
                        .map_err(full)?;
                }
                if let Some(cycle) = cte.cycle {
                    let mark = match cycle.mark {
                        crate::sql::ast::CteCycleMark::Boolean => oid::BOOL,
                        crate::sql::ast::CteCycleMark::Custom { value, default } => context
                            .type_of(value)?
                            .or(context.type_of(default)?)
                            .unwrap_or(oid::TEXT),
                    };
                    for (name, type_oid) in
                        [(cycle.mark_column, mark), (cycle.path_column, RECORD_ARRAY)]
                    {
                        extended
                            .push(Column {
                                name,
                                type_oid: Some(type_oid),
                                merged: None,
                                type_mod: -1,
                            })
                            .map_err(full)?;
                    }
                }
                columns = extended.as_slice();
            }
            scope[index].columns = Columns::Derived(columns);
        }
        Ok(Some(scope))
    }

    /// `get_query_def`: prints `select` at the output's indentation, which
    /// it restores afterwards.
    pub(super) fn query<'x>(
        &self,
        around: &'x [Joined<'x>],
        select: &'x Select<'x>,
        naming: Naming<'_>,
        nested: bool,
        arena: &'x Arena,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError>
    where
        'r: 'x,
    {
        let start = output.indent;
        self.select_query(around, select, naming, nested, arena, output)?;
        output.indent = start;
        Ok(())
    }

    fn select_query<'x>(
        &self,
        around: &'x [Joined<'x>],
        select: &'x Select<'x>,
        naming: Naming<'_>,
        nested: bool,
        arena: &'x Arena,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError>
    where
        'r: 'x,
    {
        let mut rows = ArenaList::new(arena);
        if values_rows(select, &mut rows)? {
            output.indent += STD;
            output.push(" ")?;
            let context = self.context(around, nested, 0, arena);
            return values_list(&context, rows.as_slice(), output);
        }
        if select.set_body.is_none() {
            let Some(level) = self.level(around, select, true, arena)? else {
                return output.unsupported();
            };
            self.with_clause(&level, select, arena, output)?;
            return self.basic(&level, select, naming, nested, arena, output);
        }
        // A set operation's leaves read their own FROM items under the
        // level's `WITH` queries.
        let Some(ctes) = self.ctes(around, select, arena)? else {
            return output.unsupported();
        };
        let level = Level {
            scope: ctes,
            own: 0,
            targets: &[],
        };
        self.with_clause(&level, select, arena, output)?;
        let tree = select.set_body.expect("set operation");
        let mut leftmost = tree;
        while let SetTree::Op { left, .. } = leftmost {
            leftmost = left;
        }
        let SetTree::Select(first) = leftmost else {
            return output.unsupported();
        };
        // A set operation's leaves read under its `WITH` queries.
        let leaves = outward(ctes, arena)?;
        let Some(columns) = self.output_columns(leaves, first, arena)? else {
            return output.unsupported();
        };
        let names = arena
            .alloc_slice_with(columns.len(), |index| columns[index].name)
            .map_err(full)?;
        self.set_operation(leaves, tree, naming, arena, output)?;
        // `ORDER BY` on a set operation names output columns by position.
        if !select.order_by.is_empty() {
            output.keyword(" ORDER BY ", -STD, STD, 1)?;
            for (index, order) in select.order_by.iter().enumerate() {
                if index != 0 {
                    output.push(", ")?;
                }
                let position = match order.expression {
                    Expr::Int(position)
                        if *position >= 1 && (*position as usize) <= names.len() =>
                    {
                        *position as usize
                    }
                    Expr::Column {
                        qualifier: None,
                        name,
                    } => match names.iter().position(|found| found == name) {
                        Some(found) => found + 1,
                        None => return output.unsupported(),
                    },
                    _ => return output.unsupported(),
                };
                output.push(crate::stack_format!(24, "{}", position).as_str())?;
                order_direction(order, output)?;
            }
        }
        let context = self.context(ctes, true, 0, arena);
        self.limits(&context, select, output)
    }

    /// `get_with_clause`.
    fn with_clause<'x>(
        &self,
        level: &Level<'x>,
        select: &'x Select<'x>,
        arena: &'x Arena,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError>
    where
        'r: 'x,
    {
        if select.with.is_empty() {
            return Ok(());
        }
        output.indent += STD;
        output.push(" ")?;
        let mut separator = if select.with.iter().any(|cte| cte.recursive) {
            "WITH RECURSIVE "
        } else {
            "WITH "
        };
        // A query reads under the level's own names and the queries around.
        let scope = outward(level.scope, arena)?;
        for cte in select.with {
            output.push(separator)?;
            push_name(output, cte.name)?;
            if !cte.columns.is_empty() {
                output.push("(")?;
                for (index, column) in cte.columns.iter().enumerate() {
                    if index != 0 {
                        output.push(", ")?;
                    }
                    push_name(output, column)?;
                }
                output.push(")")?;
            }
            output.push(" AS ")?;
            output.push(match cte.materialization {
                crate::sql::ast::CteMaterialization::Default => "",
                crate::sql::ast::CteMaterialization::Materialized => "MATERIALIZED ",
                crate::sql::ast::CteMaterialization::NotMaterialized => "NOT MATERIALIZED ",
            })?;
            output.push("(")?;
            output.keyword("", 0, 0, 0)?;
            self.query(
                scope,
                cte.query,
                Naming {
                    names: None,
                    visible: true,
                    unknown: false,
                },
                true,
                arena,
                output,
            )?;
            output.keyword("", 0, 0, 0)?;
            output.push(")")?;
            self.search_cycle(level, cte, arena, output)?;
            separator = ", ";
        }
        output.indent -= STD;
        output.keyword("", 0, 0, 0)
    }

    /// A `WITH` query's `SEARCH` and `CYCLE` clauses (`get_with_clause`).
    fn search_cycle<'x>(
        &self,
        level: &Level<'x>,
        cte: &'x crate::sql::ast::Cte<'x>,
        arena: &'x Arena,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError>
    where
        'r: 'x,
    {
        let names = |output: &mut Output<'_>, columns: &[&str]| -> Result<(), SqlError> {
            for (index, column) in columns.iter().enumerate() {
                if index != 0 {
                    output.push(", ")?;
                }
                push_name(output, column)?;
            }
            Ok(())
        };
        if let Some(search) = cte.search {
            output.push(match search.order {
                crate::sql::ast::CteSearchOrder::DepthFirst => " SEARCH DEPTH FIRST BY ",
                crate::sql::ast::CteSearchOrder::BreadthFirst => " SEARCH BREADTH FIRST BY ",
            })?;
            names(output, search.columns)?;
            output.push(" SET ")?;
            push_name(output, search.sequence_column)?;
        }
        if let Some(cycle) = cte.cycle {
            output.push(" CYCLE ")?;
            names(output, cycle.columns)?;
            output.push(" SET ")?;
            push_name(output, cycle.mark_column)?;
            if let crate::sql::ast::CteCycleMark::Custom { value, default } = cycle.mark
                && !(matches!(value, Expr::Bool(true)) && matches!(default, Expr::Bool(false)))
            {
                let context = self.context(level.scope, true, 0, arena);
                let mark = context
                    .type_of(value)?
                    .or(context.type_of(default)?)
                    .unwrap_or(oid::TEXT);
                output.push(" TO ")?;
                context.write(value, Some(mark), output)?;
                output.push(" DEFAULT ")?;
                context.write(default, Some(mark), output)?;
            }
            output.push(" USING ")?;
            push_name(output, cycle.path_column)?;
        }
        Ok(())
    }

    /// `get_setop_query`.
    fn set_operation<'x>(
        &self,
        scope: &'x [Joined<'x>],
        tree: &'x SetTree<'x>,
        naming: Naming<'_>,
        arena: &'x Arena,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError>
    where
        'r: 'x,
    {
        match tree {
            SetTree::Select(leaf) => {
                let paren = !leaf.with.is_empty()
                    || !leaf.order_by.is_empty()
                    || !leaf.locking.is_empty()
                    || leaf.limit.is_some()
                    || leaf.offset.is_some();
                if paren {
                    output.push("(")?;
                }
                self.query(scope, leaf, naming, true, arena, output)?;
                if paren {
                    output.push(")")?;
                }
                Ok(())
            }
            SetTree::Op {
                operator,
                all,
                left,
                right,
                ..
            } => {
                let paren = match left {
                    SetTree::Op {
                        operator: inner,
                        all: inner_all,
                        ..
                    } => inner != operator || inner_all != all,
                    SetTree::Select(_) => false,
                };
                let indent = if paren {
                    output.push("(")?;
                    output.keyword("", STD, 0, 0)?;
                    STD
                } else {
                    0
                };
                self.set_operation(scope, left, naming, arena, output)?;
                if paren {
                    output.keyword(") ", -indent, 0, 0)?;
                } else {
                    output.keyword("", -indent, 0, 0)?;
                }
                output.push(match operator {
                    SetOp::Union => "UNION ",
                    SetOp::Intersect => "INTERSECT ",
                    SetOp::Except => "EXCEPT ",
                })?;
                if *all {
                    output.push("ALL ")?;
                }
                let paren = matches!(right, SetTree::Op { .. });
                let indent = if paren {
                    output.push("(")?;
                    STD
                } else {
                    0
                };
                output.keyword("", indent, 0, 0)?;
                // A later leaf's columns take the view's names, or else
                // keep their own (`get_setop_query`'s `resultDesc`).
                self.set_operation(
                    scope,
                    right,
                    Naming {
                        names: naming.names,
                        visible: false,
                        unknown: naming.unknown,
                    },
                    arena,
                    output,
                )?;
                output.indent -= indent;
                if paren {
                    output.keyword(")", 0, 0, 0)?;
                }
                Ok(())
            }
        }
    }

    /// `get_basic_select_query` and the clauses `get_select_query_def`
    /// prints after it.
    fn basic<'x>(
        &self,
        level: &Level<'x>,
        select: &'x Select<'x>,
        naming: Naming<'_>,
        nested: bool,
        arena: &'x Arena,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError>
    where
        'r: 'x,
    {
        if naming
            .names
            .is_some_and(|names| names.len() != level.targets.len())
        {
            return output.unsupported();
        }
        let mut context = self.context(level.scope, nested, level.own, arena);
        // Sort keys are checked against the output columns' names: the
        // view's, else the query's own.
        let mut order_targets = ArenaList::new(arena);
        for (index, target) in level.targets.iter().enumerate() {
            let name = match naming.names.and_then(|names| names.get(index)) {
                Some(name) => arena.alloc_str(name).map_err(full)?,
                None => target.name,
            };
            order_targets
                .push((name, target.expression))
                .map_err(full)?;
        }
        context.order_targets = Some(order_targets.into_mut_slice().map_err(full)?);
        let context = context;
        // `GROUP BY` keys are not checked (`inGroupBy`).
        let group_context = Context {
            order_targets: None,
            ..context
        };
        let bind = |expression: &'x Expr<'x>| -> Result<&'x Expr<'x>, SqlError> {
            self.bind(expression, arena)
        };
        output.indent += STD;
        output.push(" SELECT")?;
        // `ORDER BY 1`, `GROUP BY name` and the like name a target.
        let target = |expression: &'x Expr<'x>, group: bool| -> &'x Expr<'x> {
            match expression {
                Expr::Int(position) if *position >= 1 => level
                    .targets
                    .get((*position - 1) as usize)
                    .map_or(expression, |target| target.expression),
                Expr::Column {
                    qualifier: None,
                    name,
                } if !(group && context.column_known(None, name)) => level
                    .targets
                    .iter()
                    .find(|target| target.name == *name)
                    .map_or(expression, |target| target.expression),
                _ => expression,
            }
        };
        if select.distinct {
            if select.distinct_on.is_empty() {
                output.push(" DISTINCT")?;
            } else {
                output.push(" DISTINCT ON (")?;
                for (index, expression) in select.distinct_on.iter().enumerate() {
                    if index != 0 {
                        output.push(", ")?;
                    }
                    sort_group(&context, target(bind(expression)?, false), output)?;
                }
                output.push(")")?;
            }
        }
        self.targets(&context, level.targets, naming, output)?;
        if let Some(from) = &select.from {
            output.keyword(" FROM ", -STD, STD, 2)?;
            self.item_list(&context, level.scope, from, arena, output)?;
        }
        if let Some(condition) = select.where_clause {
            output.keyword(" WHERE ", -STD, STD, 1)?;
            context.write(bind(condition)?, Some(oid::BOOL), output)?;
        }
        if !select.group_by.is_empty() || !select.grouping_sets.is_empty() {
            output.keyword(" GROUP BY ", -STD, STD, 1)?;
            if select.grouping_set_quantifier == crate::sql::ast::GroupingSetQuantifier::Distinct {
                output.push("DISTINCT ")?;
            }
            let mut items = ArenaList::new(arena);
            for expression in select.group_by {
                items.push(target(bind(expression)?, true)).map_err(full)?;
            }
            let items = items.as_slice();
            if select.grouping_sets.is_empty() {
                // `addTargetToGroupList` keeps one entry per target.
                let mut first = true;
                for (index, expression) in items.iter().enumerate() {
                    if items[..index].contains(expression) {
                        continue;
                    }
                    if !first {
                        output.push(", ")?;
                    }
                    first = false;
                    sort_group(&group_context, expression, output)?;
                }
            } else {
                for (index, element) in select.written.grouping.iter().enumerate() {
                    if index != 0 {
                        output.push(", ")?;
                    }
                    grouping_element(&group_context, items, element, true, output)?;
                }
            }
        }
        if let Some(having) = select.having {
            output.keyword(" HAVING ", -STD, STD, 0)?;
            context.write(bind(having)?, Some(oid::BOOL), output)?;
        }
        if !select.windows.is_empty() {
            output.keyword(" WINDOW ", -STD, STD, 1)?;
            for (index, window) in select.windows.iter().enumerate() {
                let Some(name) = window.name else {
                    return output.unsupported();
                };
                if index != 0 {
                    output.push(", ")?;
                }
                push_name(output, name)?;
                output.push(" AS ")?;
                window_spec(&context, window, output)?;
            }
        }
        if !select.order_by.is_empty() {
            output.keyword(" ORDER BY ", -STD, STD, 1)?;
            let mut keys = ArenaList::new(arena);
            for order in select.order_by {
                let expression = target(bind(order.expression)?, false);
                // `addTargetToSortList` drops a repeated key and ordering.
                if keys
                    .as_slice()
                    .iter()
                    .any(|(key, earlier): &(&Expr<'_>, &OrderBy<'_>)| {
                        *key == expression
                            && earlier.descending == order.descending
                            && earlier.nulls_first == order.nulls_first
                    })
                {
                    continue;
                }
                if !keys.is_empty() {
                    output.push(", ")?;
                }
                keys.push((expression, order)).map_err(full)?;
                sort_group(&context, expression, output)?;
                order_direction(order, output)?;
            }
        }
        self.limits(&context, select, output)?;
        self.locking(level, select, output)
    }

    /// `OFFSET`, then `LIMIT` or `FETCH FIRST ... WITH TIES`.
    fn limits(
        &self,
        context: &Context<'_>,
        select: &Select<'_>,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError> {
        if let Some(offset) = select.offset {
            output.keyword(" OFFSET ", -STD, STD, 0)?;
            context.write(offset, None, output)?;
        }
        if select.written.limit_all {
            output.keyword(" LIMIT ", -STD, STD, 0)?;
            output.push("ALL")?;
        }
        if let Some(limit) = select.limit {
            if select.with_ties {
                output.keyword(" FETCH FIRST ", -STD, STD, 0)?;
                output.push("(")?;
                context.write(limit, None, output)?;
                output.push(") ROWS WITH TIES")?;
            } else {
                output.keyword(" LIMIT ", -STD, STD, 0)?;
                if matches!(limit, Expr::Null) {
                    output.push("ALL")?;
                } else {
                    context.write(limit, None, output)?;
                }
            }
        }
        Ok(())
    }

    /// One row mark per locked item, in the order the clauses name them.
    fn locking(
        &self,
        level: &Level<'_>,
        select: &Select<'_>,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError> {
        let mut marks: [(usize, LockStrength, LockWait); MAX_LEVEL_ITEMS] =
            [(0, LockStrength::Update, LockWait::Wait); MAX_LEVEL_ITEMS];
        let mut count = 0;
        let mut mark = |entry: usize, clause: &crate::sql::ast::LockClause<'_>| {
            if let Some(existing) = marks[..count].iter_mut().find(|mark| mark.0 == entry) {
                if (clause.strength as u8) < (existing.1 as u8) {
                    existing.1 = clause.strength;
                }
                return true;
            }
            if count == MAX_LEVEL_ITEMS {
                return false;
            }
            marks[count] = (entry, clause.strength, clause.wait);
            count += 1;
            true
        };
        for clause in select.locking {
            if clause.of.is_empty() {
                for (entry, joined) in level.scope[..level.own].iter().enumerate() {
                    if joined.addressable && !joined.printed.is_empty() && !mark(entry, clause) {
                        return output.unsupported();
                    }
                }
            } else {
                for name in clause.of {
                    let Some(entry) = level.scope[..level.own]
                        .iter()
                        .position(|joined| joined.addressable && joined.name == *name)
                    else {
                        return output.unsupported();
                    };
                    if !mark(entry, clause) {
                        return output.unsupported();
                    }
                }
            }
        }
        for &(entry, strength, wait) in &marks[..count] {
            output.keyword(
                match strength {
                    LockStrength::KeyShare => " FOR KEY SHARE",
                    LockStrength::Share => " FOR SHARE",
                    LockStrength::NoKeyUpdate => " FOR NO KEY UPDATE",
                    LockStrength::Update => " FOR UPDATE",
                },
                -STD,
                STD,
                0,
            )?;
            output.push(" OF ")?;
            push_name(output, level.scope[entry].printed)?;
            output.push(match wait {
                LockWait::Wait => "",
                LockWait::NoWait => " NOWAIT",
                LockWait::SkipLocked => " SKIP LOCKED",
            })?;
        }
        Ok(())
    }

    /// `get_target_list`, wrapping at the output's wrap column.
    fn targets(
        &self,
        context: &Context<'_>,
        targets: &[Target<'_>],
        naming: Naming<'_>,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError> {
        let mut last_multiline = false;
        for (index, target) in targets.iter().enumerate() {
            output.push(if index == 0 { " " } else { ", " })?;
            let mut piece = output.piece();
            let attribute = if naming.unknown && matches!(target.expression, Expr::Str(_)) {
                let Expr::Str(text) = target.expression else {
                    unreachable!("checked literal");
                };
                piece.push("'")?;
                for (index, part) in text.split('\'').enumerate() {
                    if index != 0 {
                        piece.push("''")?;
                    }
                    piece.push(part)?;
                }
                piece.push("'")?;
                Some("?column?")
            } else if target.case_block {
                context.write(target.expression, None, &mut piece)?;
                None
            } else if let Some(row) = context.whole_row(target.expression) {
                // `get_variable` casts a top-level whole-row variable to its
                // row type so that it is not read back as a `*` expansion.
                context.write(target.expression, None, &mut piece)?;
                match row.row_type {
                    Some(row_type) if row_type != oid::RECORD => {
                        match super::super::user_type_name_fixed(self.storage, self.txid, row_type)?
                        {
                            Some(name) => {
                                piece.push("::")?;
                                piece.push(name.as_str())?;
                            }
                            None => piece.unsupported()?,
                        }
                    }
                    _ => piece.unsupported()?,
                }
                None
            } else {
                let natural = context.type_of(target.expression)?;
                context.write(target.expression, natural, &mut piece)?;
                // A column reference needs no `AS` of the name it prints.
                match target.expression {
                    Expr::Column { qualifier, name } => {
                        Some(context.printed_column(*qualifier, name))
                    }
                    _ if naming.visible => None,
                    _ => Some("?column?"),
                }
            };
            let name = naming
                .names
                .and_then(|names| names.get(index).copied())
                .unwrap_or(target.name);
            if attribute != Some(name) {
                piece.push(" AS ")?;
                push_name(&mut piece, name)?;
            }
            let text = piece.text.as_str();
            let leading_newline = text.starts_with('\n');
            if output.wrap >= 0 {
                if leading_newline {
                    let kept = output.text.as_str().trim_end_matches(' ').len();
                    output.text.truncate(kept);
                } else if index > 0
                    && (last_multiline || output.line() + text.len() > output.wrap as usize)
                {
                    output.keyword("", -STD, STD, VAR)?;
                }
                last_multiline = text[usize::from(leading_newline)..].contains('\n');
            }
            output.absorb(&piece)?;
        }
        Ok(())
    }

    /// `get_from_clause`: comma-separated items, wrapping each later one.
    fn item_list<'x>(
        &self,
        context: &Context<'x>,
        scope: &'x [Joined<'x>],
        from: &'x FromClause<'x>,
        arena: &'x Arena,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError>
    where
        'r: 'x,
    {
        let mut printer = Printer {
            writer: *self,
            context,
            scope,
            next: 0,
            arena,
        };
        for (index, segment) in segments(from, arena)?.iter().enumerate() {
            if index == 0 {
                printer.segment(segment.0, segment.1, output)?;
                continue;
            }
            output.push(", ")?;
            let mut piece = output.piece();
            printer.segment(segment.0, segment.1, &mut piece)?;
            let text = piece.text.as_str();
            if output.wrap >= 0 {
                if text.starts_with('\n') {
                    let kept = output.text.as_str().trim_end_matches(' ').len();
                    output.text.truncate(kept);
                } else if output.line() + text.len() > output.wrap as usize {
                    output.keyword("", -STD, STD, VAR)?;
                }
            }
            output.absorb(&piece)?;
        }
        Ok(())
    }

    /// The scope of an `UPDATE ... FROM` or `DELETE ... USING` statement:
    /// its FROM items before `around` (the rule's rows and the target).
    pub(super) fn dml_scope<'x>(
        &self,
        around: &'x [Joined<'x>],
        from: &'x FromClause<'x>,
        arena: &'x Arena,
    ) -> Result<Option<&'x [Joined<'x>]>, SqlError>
    where
        'r: 'x,
    {
        let mut builder = Builder::new(*self, around, arena);
        let mut roots = ArenaList::new(arena);
        for segment in segments(from, arena)? {
            let Some((_, root)) = builder.segment(segment.0, segment.1)? else {
                return Ok(None);
            };
            roots.push(root).map_err(full)?;
        }
        builder.scope(roots.as_slice())
    }

    /// `get_from_clause` of an `UPDATE` or `DELETE`: `keyword`, then the
    /// items `dml_scope` built, without the target.
    pub(super) fn dml_from<'x>(
        &self,
        context: &Context<'x>,
        scope: &'x [Joined<'x>],
        from: &'x FromClause<'x>,
        keyword: &str,
        arena: &'x Arena,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError>
    where
        'r: 'x,
    {
        output.keyword(keyword, -STD, STD, 2)?;
        self.item_list(context, scope, from, arena, output)
    }
}

/// Renames a derived item's leading columns by its alias column list.
fn rename<'x>(
    columns: &'x [Column<'x>],
    aliases: &[&'x str],
    arena: &'x Arena,
) -> Result<Option<&'x [Column<'x>]>, SqlError> {
    if aliases.len() > columns.len() {
        return Ok(None);
    }
    if aliases.is_empty() {
        return Ok(Some(columns));
    }
    arena
        .alloc_slice_with(columns.len(), |index| Column {
            name: aliases.get(index).copied().unwrap_or(columns[index].name),
            ..columns[index]
        })
        .map(|slice| Some(&*slice))
        .map_err(full)
}

/// The FROM list split at its commas: each item and the joins it starts.
fn segments<'x>(
    from: &'x FromClause<'x>,
    arena: &'x Arena,
) -> Result<&'x [(&'x TableRef<'x>, &'x [crate::sql::ast::Join<'x>])], SqlError> {
    let mut segments = ArenaList::new(arena);
    let mut base = &from.base;
    let mut start = 0;
    for (index, join) in from.joins.iter().enumerate() {
        if join.kind == JoinKind::Comma {
            segments
                .push((base, &from.joins[start..index]))
                .map_err(full)?;
            base = &join.table;
            start = index + 1;
        }
    }
    segments.push((base, &from.joins[start..])).map_err(full)?;
    Ok(segments.as_slice())
}

/// A join tree's output columns: (item, column) by position in the level.
type Part<'x> = &'x [(u16, u16)];

/// A `USING` column as written, and the input columns it merges.
type UsingColumn<'x> = (&'x str, (u16, u16), (u16, u16));

/// A node of a level's join tree: an entry, or a join of two nodes.
#[derive(Clone, Copy)]
enum Node {
    Entry(u16),
    Join(u16),
}

/// What a level's entry is, which decides how its columns are named and
/// whether it prints a column alias list (`set_relation_column_names`).
#[derive(Clone, Copy)]
enum Source<'x> {
    /// A table or view, with its catalog columns.
    Relation(&'x [Column<'x>]),
    /// A function, which always prints its column list.
    Function,
    /// A `JSON_TABLE`, whose columns are part of the clause.
    TableFunction,
    /// A subquery, `VALUES` list or `WITH` query reference, and whether its
    /// column aliases were written.
    Derived { written: bool },
    /// A `USING` join's merged columns.
    Merged,
    /// An aliased join, by its node.
    Join(u16),
    /// A rule's `OLD`, `NEW` or target row, in the level's range table but
    /// not its FROM list.
    RuleRow,
}

/// A `USING` column as written, and the input columns (entry, column) it
/// merges from the left and the right.
type UsingColumn<'x> = (&'x str, (u16, u16), (u16, u16));

/// A join of two FROM items (PostgreSQL's `JoinExpr` and its range table
/// entry).
#[derive(Clone, Copy)]
struct JoinNode<'x> {
    left: Node,
    right: Node,
    /// The entry of its `USING` (or `NATURAL`) columns, if any.
    merged: Option<u16>,
    /// Each `USING` column as written, and the input columns it merges.
    using: &'x [UsingColumn<'x>],
    /// Its output columns: the merged ones, then each input's others.
    output: Part<'x>,
    /// An aliased join's entry, whose columns are `output` renamed.
    named: Option<u16>,
    /// An aliased join's written column aliases.
    aliases: &'x [&'x str],
    /// Whether a merged column reads neither input's column unchanged (a
    /// `FULL` join's `COALESCE`, or a coerced input).
    coerced: bool,
}

/// Builds one level's FROM items in the order the printer reads them.
struct Builder<'r, 'x> {
    writer: Writer<'r>,
    around: &'x [Joined<'x>],
    entries: ArenaList<'x, Joined<'x>>,
    /// What each entry is.
    sources: ArenaList<'x, Source<'x>>,
    /// The level's joins, each after its inputs.
    joins: ArenaList<'x, JoinNode<'x>>,
    arena: &'x Arena,
}

impl<'r: 'x, 'x> Builder<'r, 'x> {
    fn new(writer: Writer<'r>, around: &'x [Joined<'x>], arena: &'x Arena) -> Self {
        Self {
            writer,
            around,
            entries: ArenaList::new(arena),
            sources: ArenaList::new(arena),
            joins: ArenaList::new(arena),
            arena,
        }
    }

    fn push(&mut self, entry: Joined<'x>, source: Source<'x>) -> Result<u16, SqlError> {
        let index = self.entries.len();
        if index >= MAX_LEVEL_ITEMS {
            return Err(arena_full());
        }
        self.entries.push(entry).map_err(full)?;
        self.sources.push(source).map_err(full)?;
        Ok(index as u16)
    }

    /// The level's scope: its own entries, then `around`, with the names
    /// the level gives their columns (`set_deparse_for_query`'s column
    /// passes over `roots`, the FROM list's join trees). `None` when an
    /// entry is outside the naming's coverage.
    fn scope(&self, roots: &[Node]) -> Result<Option<&'x [Joined<'x>]>, SqlError> {
        let own = self.entries.as_slice();
        let around = self.around;
        let scope = self
            .arena
            .alloc_slice_with(own.len() + around.len(), |index| {
                if index < own.len() {
                    own[index]
                } else {
                    around[index - own.len()]
                }
            })
            .map_err(full)?;
        let named = ColumnPass::run(
            scope,
            self.sources.as_slice(),
            self.joins.as_slice(),
            roots,
            self.arena,
        )?;
        Ok(named.then_some(&*scope))
    }

    fn whole(&self, entry: u16) -> Result<Part<'x>, SqlError> {
        let columns = self.entries.as_slice()[usize::from(entry)].columns.len();
        self.arena
            .alloc_slice_with(columns, |column| (entry, column as u16))
            .map(|slice| &*slice)
            .map_err(full)
    }

    /// The scope a subquery or function argument of this level reads.
    fn inner_scope(&self) -> Result<&'x [Joined<'x>], SqlError> {
        let own = self.entries.as_slice();
        let joined = self
            .arena
            .alloc_slice_with(own.len() + self.around.len(), |index| {
                if index < own.len() {
                    own[index]
                } else {
                    self.around[index - own.len()]
                }
            })
            .map_err(full)?;
        outward(joined, self.arena)
    }

    fn named(&self, alias: Option<&'x str>, name: &'x str) -> Result<&'x str, SqlError> {
        unique(
            self.around,
            self.entries.as_slice(),
            alias.unwrap_or(name),
            self.arena,
        )
    }

    fn derived(
        &mut self,
        alias: Option<&'x str>,
        name: &'x str,
        columns: &'x [Column<'x>],
        source: Source<'x>,
    ) -> Result<Option<(Part<'x>, Node)>, SqlError> {
        let printed = self.named(alias, name)?;
        let entry = self.push(
            Joined {
                name: alias.unwrap_or(name),
                printed,
                columns: Columns::Derived(columns),
                unqualified: true,
                addressable: true,
                level: 0,
                row_type: Some(oid::RECORD),
                hides: 0,
                cte: false,
                column_names: ColumnNames::OWN,
            },
            source,
        )?;
        Ok(Some((self.whole(entry)?, Node::Entry(entry))))
    }

    fn segment(
        &mut self,
        base: &'x TableRef<'x>,
        joins: &'x [crate::sql::ast::Join<'x>],
    ) -> Result<Option<(Part<'x>, Node)>, SqlError> {
        let first = self.entries.len();
        let Some((mut left, mut node)) = self.item(base)? else {
            return Ok(None);
        };
        for join in joins {
            if join.kind == JoinKind::Comma {
                return Ok(None);
            }
            let Some((right, right_node)) = self.item(&join.table)? else {
                return Ok(None);
            };
            let names: &[&str] = match (join.using, join.natural) {
                (Some(using), false) => using.columns,
                (None, true) => {
                    let mut common = ArenaList::new(self.arena);
                    for &(entry, column) in left {
                        let name = self.entries.as_slice()[usize::from(entry)]
                            .columns
                            .name(usize::from(column));
                        if find(self.entries.as_slice(), right, name).is_some() {
                            common.push(name).map_err(full)?;
                        }
                    }
                    if common.is_empty() {
                        return Ok(None);
                    }
                    common.as_slice()
                }
                _ => &[],
            };
            if names.is_empty() {
                let joined = self
                    .arena
                    .alloc_slice_with(left.len() + right.len(), |index| {
                        if index < left.len() {
                            left[index]
                        } else {
                            right[index - left.len()]
                        }
                    })
                    .map_err(full)?;
                node = self.join(JoinNode {
                    left: node,
                    right: right_node,
                    merged: None,
                    using: &[],
                    output: joined,
                    named: None,
                    aliases: &[],
                    coerced: false,
                })?;
                left = joined;
                continue;
            }
            let entries = self.entries.as_slice();
            let mut merged = ArenaList::new(self.arena);
            let mut using = ArenaList::new(self.arena);
            let mut coerced = false;
            for name in names {
                let (Some(from_left), Some(from_right)) =
                    (find(entries, left, name), find(entries, right, name))
                else {
                    return Ok(None);
                };
                using.push((*name, from_left, from_right)).map_err(full)?;
                let target = |(entry, column): (u16, u16)| {
                    let joined = &entries[usize::from(entry)];
                    joined.columns.merged(usize::from(column)).unwrap_or((
                        Some(joined.printed),
                        joined.columns.name(usize::from(column)),
                    ))
                };
                // A side's type and modifier.
                let column_type =
                    |(entry, column): (u16, u16)| match entries[usize::from(entry)].columns {
                        Columns::Derived(columns) => {
                            let column = &columns[usize::from(column)];
                            column.type_oid.map(|type_oid| (type_oid, column.type_mod))
                        }
                        Columns::Table(table) => {
                            let meta = &table.columns()[usize::from(column)];
                            self.writer
                                .storage
                                .routine_type_oid(meta.ctype, meta.user_type, self.writer.txid)
                                .map(|type_oid| (type_oid, meta.type_mod))
                        }
                    };
                // `buildMergedJoinVar`: a side that needs no coercion to the
                // merged type and modifier is a plain column, printed as
                // that column; a coerced side or a `COALESCE` prints the
                // merged name.
                let (type_oid, type_mod, left_plain, right_plain) =
                    match (column_type(from_left), column_type(from_right)) {
                        (Some((left_type, left_mod)), Some((right_type, right_mod))) => {
                            let Ok(common) = self
                                .writer
                                .storage
                                .select_common_type(&[left_type, right_type], self.writer.txid)
                            else {
                                return Ok(None);
                            };
                            let common_mod = if left_type == common
                                && right_type == common
                                && left_mod == right_mod
                            {
                                left_mod
                            } else {
                                -1
                            };
                            (
                                Some(common),
                                common_mod,
                                left_type == common && left_mod == common_mod,
                                right_type == common && right_mod == common_mod,
                            )
                        }
                        (left, right) => {
                            (left.or(right).map(|(type_oid, _)| type_oid), -1, true, true)
                        }
                    };
                let plain = match join.kind {
                    JoinKind::Right if right_plain => Some(from_right),
                    JoinKind::Left if left_plain => Some(from_left),
                    JoinKind::Inner if left_plain => Some(from_left),
                    JoinKind::Inner if right_plain => Some(from_right),
                    _ => None,
                };
                coerced |= plain.is_none();
                merged
                    .push(Column {
                        name,
                        type_oid,
                        type_mod,
                        merged: Some(plain.map_or((None, name), target)),
                    })
                    .map_err(full)?;
            }
            let mut hides = 0u64;
            for index in first..self.entries.len() {
                hides |= 1 << index;
            }
            let alias = join.using.and_then(|using| using.alias);
            let entry = self.push(
                Joined {
                    name: alias.unwrap_or(""),
                    printed: alias.unwrap_or(""),
                    columns: Columns::Derived(merged.as_slice()),
                    unqualified: true,
                    addressable: alias.is_some(),
                    level: 0,
                    row_type: Some(oid::RECORD),
                    hides,
                    cte: false,
                    column_names: ColumnNames::OWN,
                },
                Source::Merged,
            )?;
            let mut part = ArenaList::new(self.arena);
            for column in 0..names.len() {
                part.push((entry, column as u16)).map_err(full)?;
            }
            for &(item, column) in left.iter().chain(right) {
                let name = self.entries.as_slice()[usize::from(item)]
                    .columns
                    .name(usize::from(column));
                if !names.contains(&name) {
                    part.push((item, column)).map_err(full)?;
                }
            }
            left = part.as_slice();
            node = self.join(JoinNode {
                left: node,
                right: right_node,
                merged: Some(entry),
                using: using.as_slice(),
                output: left,
                named: None,
                aliases: &[],
                coerced,
            })?;
        }
        Ok(Some((left, node)))
    }

    fn join(&mut self, join: JoinNode<'x>) -> Result<Node, SqlError> {
        let index = self.joins.len();
        if index >= MAX_LEVEL_ITEMS {
            return Err(arena_full());
        }
        self.joins.push(join).map_err(full)?;
        Ok(Node::Join(index as u16))
    }

    fn item(&mut self, item: &'x TableRef<'x>) -> Result<Option<(Part<'x>, Node)>, SqlError> {
        if item.cte.is_some() || item.bound_table.is_some() || item.view_access.is_some() {
            return Ok(None);
        }
        if item.join_members.is_some() {
            let Some(Select {
                from: Some(inner), ..
            }) = item.subquery
            else {
                return Ok(None);
            };
            let start = self.entries.len();
            let mut parts = ArenaList::new(self.arena);
            for segment in segments(inner, self.arena)? {
                let Some(part) = self.segment(segment.0, segment.1)? else {
                    return Ok(None);
                };
                parts.push(part).map_err(full)?;
            }
            let [(part, node)] = parts.as_slice() else {
                return Ok(None);
            };
            let Some(alias) = item.alias else {
                return Ok(Some((part, *node)));
            };
            // The alias names the outermost join of the parentheses.
            let Node::Join(join) = *node else {
                return Ok(None);
            };
            // An alias hides the members; their names stay reserved.
            let entries = self.entries.as_mut_slice().map_err(full)?;
            for entry in &mut entries[start..] {
                entry.unqualified = false;
                entry.addressable = false;
            }
            let entries = self.entries.as_slice();
            let mut columns = ArenaList::new(self.arena);
            for &(entry, column) in *part {
                let joined = &entries[usize::from(entry)];
                columns
                    .push(Column {
                        name: joined.columns.name(usize::from(column)),
                        type_oid: match joined.columns {
                            Columns::Derived(columns) => columns[usize::from(column)].type_oid,
                            Columns::Table(_) => None,
                        },
                        merged: None,
                        type_mod: match joined.columns {
                            Columns::Derived(columns) => columns[usize::from(column)].type_mod,
                            Columns::Table(_) => -1,
                        },
                    })
                    .map_err(full)?;
            }
            let aliases = item.col_alias.unwrap_or(&[]);
            let Some(columns) = rename(columns.as_slice(), aliases, self.arena)? else {
                return Ok(None);
            };
            let named = self.derived(Some(alias), alias, columns, Source::Join(join))?;
            if let Some((_, Node::Entry(entry))) = named {
                let joins = self.joins.as_mut_slice().map_err(full)?;
                joins[usize::from(join)].named = Some(entry);
                joins[usize::from(join)].aliases = aliases;
            }
            return Ok(named.map(|(part, _)| (part, Node::Join(join))));
        }
        if let Some(subquery) = item.subquery {
            let scope = self.inner_scope()?;
            let Some(columns) = self.writer.output_columns(scope, subquery, self.arena)? else {
                return Ok(None);
            };
            let aliases = item.col_alias.unwrap_or(&[]);
            let Some(columns) = rename(columns, aliases, self.arena)? else {
                return Ok(None);
            };
            return self.derived(
                item.alias,
                "unnamed_subquery",
                columns,
                Source::Derived {
                    written: !aliases.is_empty(),
                },
            );
        }
        if item.is_function_source() {
            return self.function(item);
        }
        // A `WITH` query of this level or one around it.
        if item.schema.is_none()
            && let Some(cte) = self
                .around
                .iter()
                .find(|joined| joined.cte && joined.name == item.table)
        {
            let Columns::Derived(columns) = cte.columns else {
                return Ok(None);
            };
            let aliases = item.col_alias.unwrap_or(&[]);
            let Some(columns) = rename(columns, aliases, self.arena)? else {
                return Ok(None);
            };
            if item.sample.is_some() {
                return Ok(None);
            }
            return self.derived(
                item.alias,
                item.table,
                columns,
                Source::Derived {
                    written: !aliases.is_empty(),
                },
            );
        }
        let Some(relation) = self.relation(item)? else {
            return Ok(None);
        };
        let Some(columns) = rename(relation.columns, item.col_alias.unwrap_or(&[]), self.arena)?
        else {
            return Ok(None);
        };
        let printed = self.named(item.alias, relation.name)?;
        let entry = self.push(
            Joined {
                name: item.alias.unwrap_or(item.table),
                printed,
                columns: Columns::Derived(columns),
                unqualified: true,
                addressable: true,
                level: 0,
                row_type: Some(relation.row_type),
                hides: 0,
                cte: false,
                column_names: ColumnNames::OWN,
            },
            Source::Relation(relation.columns),
        )?;
        Ok(Some((self.whole(entry)?, Node::Entry(entry))))
    }

    fn relation(&self, item: &TableRef<'_>) -> Result<Option<Relation<'x>>, SqlError> {
        let storage = self.writer.storage;
        let txid = self.writer.txid;
        let captured = self
            .writer
            .dependencies
            .and_then(|dependencies| {
                dependencies.entries().iter().find(|dependency| {
                    matches!(
                        dependency.class,
                        crate::storage::DependencyClass::Table
                            | crate::storage::DependencyClass::View
                    ) && dependency.referenced_schema.as_str() == item.schema.unwrap_or("")
                        && dependency.referenced_name.as_str() == item.table
                })
            })
            .map(|dependency| storage.resolve_stored_query_relation(dependency, txid))
            .transpose()?;
        let arena = self.arena;
        let alloc = |text: &str| arena.alloc_str(text).map_err(full);
        // A system catalog or information schema relation; `pg_catalog`
        // precedes the search path for an unqualified name.
        let information = item.schema == Some("information_schema");
        if captured.is_none()
            && (information
                || item.schema == Some("pg_catalog")
                || (item.schema.is_none()
                    && crate::sql::catalog::catalog_relation(item.table).is_some()))
            && let Ok(synthesized) =
                crate::sql::catalog::synthesize_definition(item.schema, item.table, arena)
        {
            let definition = synthesized.def;
            let mut columns = ArenaList::new(arena);
            for column in definition.columns() {
                columns
                    .push(Column {
                        name: alloc(column.name.as_str())?,
                        type_oid: Some(column.ctype.oid()),
                        merged: None,
                        type_mod: -1,
                    })
                    .map_err(full)?;
            }
            let schema = if information {
                "information_schema"
            } else {
                "pg_catalog"
            };
            return Ok(Some(Relation {
                schema,
                name: alloc(item.table)?,
                columns: columns.as_slice(),
                row_type: oid::RECORD,
                schema_visible: !information
                    || crate::storage::SqlName::parse(schema)
                        .is_ok_and(|name| storage.schema_is_on_path(name, txid)),
            }));
        }
        let resolved = match captured {
            Some(resolved) => Some(resolved),
            None => storage.resolve_relation(item.schema, item.table, txid),
        };
        Ok(match resolved {
            Some(crate::storage::ResolvedRelation::Table(slot)) => {
                let definition = storage.table_def(slot, txid);
                let mut columns = ArenaList::new(arena);
                for column in definition.columns() {
                    columns
                        .push(Column {
                            name: alloc(column.name.as_str())?,
                            type_oid: Some(super::super::catalog_column_type_oid(
                                storage, column, txid,
                            )?),
                            merged: None,
                            type_mod: column.type_mod,
                        })
                        .map_err(full)?;
                }
                Some(Relation {
                    schema: alloc(definition.schema.as_str())?,
                    name: alloc(definition.name.as_str())?,
                    columns: columns.as_slice(),
                    row_type: super::super::table_row_type_oid(storage, slot, false),
                    schema_visible: storage.schema_is_on_path(definition.schema, txid),
                })
            }
            Some(crate::storage::ResolvedRelation::View(slot)) => {
                let view = storage.view(slot);
                let names = view.columns_for(txid).names();
                let types = view.columns_for(txid).types();
                let mut columns = ArenaList::new(arena);
                for (index, name) in names.iter().enumerate() {
                    columns
                        .push(Column {
                            name: alloc(name.as_str())?,
                            type_oid: types.get(index).map(|column| column.oid()),
                            merged: None,
                            type_mod: types.get(index).map_or(-1, |column| column.type_mod()),
                        })
                        .map_err(full)?;
                }
                let schema = view.schema_for(txid);
                Some(Relation {
                    schema: alloc(schema.as_str())?,
                    name: alloc(view.name_for(txid).as_str())?,
                    columns: columns.as_slice(),
                    row_type: super::super::view_row_type_oid(storage, slot, false),
                    schema_visible: storage.schema_is_on_path(schema, txid),
                })
            }
            _ => None,
        })
    }

    /// A function in FROM whose result is one scalar column per function.
    fn function(&mut self, item: &'x TableRef<'x>) -> Result<Option<(Part<'x>, Node)>, SqlError> {
        let scope = self.inner_scope()?;
        let context = self.writer.context(scope, true, 0, self.arena);
        let mut columns = ArenaList::new(self.arena);
        let functions: &[TableRef<'x>] = match item.rows_from {
            Some(functions) => functions,
            None => core::slice::from_ref(item),
        };
        for function in functions {
            if item.rows_from.is_none() && unqualified_name(function.table) == "json_table" {
                if let Some(Expr::Call {
                    name: "__json_table_columns",
                    args,
                    ..
                }) = function.func_args.and_then(|args| args.get(4))
                    && json_table_output_columns(&context, args, &mut columns)?
                {
                    continue;
                }
                return Ok(None);
            }
            // A record function's column definition list.
            if let Some(definitions) = column_definitions(function) {
                for definition in definitions {
                    let Some((name, type_oid, _)) = column_definition(&context, definition) else {
                        return Ok(None);
                    };
                    columns
                        .push(Column {
                            name,
                            type_oid: Some(type_oid),
                            merged: None,
                            type_mod: -1,
                        })
                        .map_err(full)?;
                }
                continue;
            }
            let call = self
                .writer
                .bind(function_call(function, self.arena)?, self.arena)?;
            let type_oid = context.type_of(call)?;
            let Some(type_oid) = type_oid else {
                return Ok(None);
            };
            if type_oid == oid::RECORD
                || crate::storage::NamedTypeKind::from_oid(type_oid)
                    .is_some_and(|(kind, ..)| kind == crate::storage::NamedTypeKind::Composite)
                // A relation's row type.
                || (crate::sql::types::ColType::from_oid(type_oid).is_none()
                    && crate::storage::NamedTypeKind::from_oid(type_oid).is_none())
            {
                let arena = self.arena;
                let found = context.record_fields(call, type_oid, &mut |name, field_type| {
                    columns
                        .push(Column {
                            name: arena.alloc_str(name).map_err(full)?,
                            type_oid: Some(field_type),
                            merged: None,
                            type_mod: -1,
                        })
                        .map_err(full)
                })?;
                if found.is_none_or(|count| count == 0) {
                    return Ok(None);
                }
                continue;
            }
            let name = if item.rows_from.is_none() {
                item.alias.unwrap_or(function.table)
            } else {
                function.table
            };
            columns
                .push(Column {
                    name: unqualified_name(name),
                    type_oid: Some(type_oid),
                    merged: None,
                    type_mod: -1,
                })
                .map_err(full)?;
        }
        if item.with_ordinality {
            columns
                .push(Column {
                    name: "ordinality",
                    type_oid: Some(oid::INT8),
                    merged: None,
                    type_mod: -1,
                })
                .map_err(full)?;
        }
        let Some(columns) = rename(
            columns.as_slice(),
            item.col_alias.unwrap_or(&[]),
            self.arena,
        )?
        else {
            return Ok(None);
        };
        let name = match item.rows_from {
            Some(_) => "rows_from",
            None => unqualified_name(item.table),
        };
        let source = if item.rows_from.is_none() && name == "json_table" {
            Source::TableFunction
        } else {
            Source::Function
        };
        self.derived(item.alias, name, columns, source)
    }
}

/// A `JSON_TABLE`'s output columns in written order, nested ones in place;
/// false when one cannot be typed.
fn json_table_output_columns<'x>(
    context: &Context<'_>,
    columns: &'x [&'x Expr<'x>],
    output: &mut ArenaList<'x, Column<'x>>,
) -> Result<bool, SqlError> {
    for column in columns {
        let (name, type_oid) = match column {
            Expr::Call {
                name: "__json_table_ordinality",
                args: [Expr::Str(name)],
                ..
            } => (*name, oid::INT4),
            Expr::Call {
                name: "__json_table_value" | "__json_table_exists",
                args,
                ..
            } => match args {
                [Expr::Str(name), Expr::Str(type_name), ..] => {
                    let Some(type_oid) = context.named_type(type_name) else {
                        return Ok(false);
                    };
                    (*name, type_oid)
                }
                _ => return Ok(false),
            },
            Expr::Call {
                name: "__json_table_nested",
                args: [_, _, Expr::Call { args: nested, .. }],
                ..
            } => {
                if !json_table_output_columns(context, nested, output)? {
                    return Ok(false);
                }
                continue;
            }
            _ => return Ok(false),
        };
        output
            .push(Column {
                name,
                type_oid: Some(type_oid),
                merged: None,
                type_mod: -1,
            })
            .map_err(full)?;
    }
    Ok(true)
}

/// The column definition list the parser keeps as a record function's
/// last argument (`json_to_record(...) AS r(a int, b text)`).
fn column_definitions<'x>(function: &TableRef<'x>) -> Option<&'x [&'x Expr<'x>]> {
    match function.func_args?.last()? {
        Expr::Call {
            name: "__json_record_columns",
            args,
            ..
        } => Some(args),
        _ => None,
    }
}

/// One column definition: its name, type and type modifier.
fn column_definition<'x>(
    context: &Context<'_>,
    definition: &Expr<'x>,
) -> Option<(&'x str, i32, i32)> {
    let Expr::Call {
        name: "__json_record_column",
        args: [Expr::Str(name), Expr::Str(type_name), Expr::Int(type_mod)],
        ..
    } = definition
    else {
        return None;
    };
    Some((
        name,
        context.named_type(type_name)?,
        i32::try_from(*type_mod).ok()?,
    ))
}

fn unqualified_name(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(_, name)| name)
}

struct Relation<'x> {
    schema: &'x str,
    name: &'x str,
    columns: &'x [Column<'x>],
    row_type: i32,
    schema_visible: bool,
}

/// The part column named `name`, when exactly one has that name.
fn find(entries: &[Joined<'_>], part: Part<'_>, name: &str) -> Option<(u16, u16)> {
    let mut found = None;
    for &(entry, column) in part {
        if entries[usize::from(entry)]
            .columns
            .name(usize::from(column))
            == name
        {
            if found.is_some() {
                return None;
            }
            found = Some((entry, column));
        }
    }
    found
}

/// `NAMEDATALEN`: a chosen column name is shorter.
const NAME_LENGTH: usize = 64;

/// The columns a name must differ from (a `deparse_columns`).
#[derive(Clone, Copy)]
enum Names<'x> {
    /// An entry's columns.
    Entry(usize),
    /// An unaliased join's output columns.
    Pairs(Part<'x>),
}

/// One query level's column names, chosen as ruleutils'
/// `set_deparse_for_query` chooses them: `set_using_names` walks the FROM
/// list's join trees from the top, naming each `USING` column and pushing
/// the name down to the input columns it merges; then
/// `set_relation_column_names` and `set_join_column_names` name the other
/// columns of each entry, inputs before the joins over them. A name already
/// taken in its item, by a `USING` column above it, or, when an unaliased
/// join merges a column into a new value (`unique_using`), by any `USING`
/// column of the level gets the first free `_N` suffix.
struct ColumnPass<'x, 's> {
    scope: &'s [Joined<'x>],
    sources: &'s [Source<'x>],
    joins: &'s [JoinNode<'x>],
    /// Where each entry's columns start in `names`.
    starts: &'x [usize],
    /// Each column's chosen name.
    names: &'x mut [Option<&'x str>],
    /// The `USING` names of the joins above each entry and each join
    /// (`parentUsing`).
    entry_parents: &'x mut [&'x [&'x str]],
    join_parents: &'x mut [&'x [&'x str]],
    /// `using_names`: with `unique_using`, every `USING` name of the level.
    using_names: ArenaList<'x, &'x str>,
    unique_using: bool,
    arena: &'x Arena,
}

impl<'x, 's> ColumnPass<'x, 's> {
    /// Names the columns of `scope`'s level entries: its own entries (the
    /// front of `scope`, one per source) and a rule's rows around them.
    /// False when the join trees do not cover the entries.
    fn run(
        scope: &mut [Joined<'x>],
        sources: &[Source<'x>],
        joins: &[JoinNode<'x>],
        roots: &[Node],
        arena: &'x Arena,
    ) -> Result<bool, SqlError> {
        let named = |scope: &[Joined<'_>], entry: usize| {
            entry < sources.len() || (scope[entry].level == 0 && !scope[entry].cte)
        };
        let mut total = 0;
        let starts = arena
            .alloc_slice_with(scope.len(), |entry| {
                let start = total;
                if named(scope, entry) {
                    total += scope[entry].columns.len();
                }
                start
            })
            .map_err(full)?;
        let mut pass = ColumnPass {
            scope,
            sources,
            joins,
            starts,
            names: arena.alloc_slice_with(total, |_| None).map_err(full)?,
            entry_parents: arena
                .alloc_slice_with(scope.len(), |_| &[][..])
                .map_err(full)?,
            join_parents: arena
                .alloc_slice_with(joins.len(), |_| &[][..])
                .map_err(full)?,
            using_names: ArenaList::new(arena),
            unique_using: joins
                .iter()
                .any(|join| join.named.is_none() && join.merged.is_some() && join.coerced),
            arena,
        };
        for root in roots {
            pass.using(*root, &[])?;
        }
        let mut chosen = ArenaList::new(arena);
        for entry in 0..scope.len() {
            if !named(scope, entry) {
                chosen.push(None).map_err(full)?;
                continue;
            }
            let Some(names) = pass.entry(entry)? else {
                return Ok(false);
            };
            chosen.push(Some(names)).map_err(full)?;
        }
        for (joined, names) in scope.iter_mut().zip(chosen.as_slice()) {
            let Some((names, listed)) = *names else {
                continue;
            };
            let own = (0..joined.columns.len())
                .all(|column| names[column] == joined.columns.name(column));
            joined.column_names = ColumnNames {
                printed: (!own).then_some(names),
                listed,
            };
            // A merged column printed as an input's column or as itself
            // reads its chosen name.
            if let Columns::Derived(columns) = joined.columns
                && columns.iter().any(|column| column.merged.is_some())
            {
                let columns = arena
                    .alloc_slice_with(columns.len(), |column| Column {
                        merged: columns[column]
                            .merged
                            .map(|(qualifier, _)| (qualifier, names[column])),
                        ..columns[column]
                    })
                    .map_err(full)?;
                joined.columns = Columns::Derived(columns);
            }
        }
        Ok(true)
    }

    fn slot(&self, (entry, column): (u16, u16)) -> usize {
        self.starts[usize::from(entry)] + usize::from(column)
    }

    /// Where a join's output column's name is kept: an aliased join's
    /// entry, or the column of an input the unaliased join passes through.
    fn join_slot(&self, join: &JoinNode<'x>, column: usize) -> usize {
        match join.named {
            Some(entry) => self.starts[usize::from(entry)] + column,
            None => self.slot(join.output[column]),
        }
    }

    fn join_names(join: &JoinNode<'x>) -> Names<'x> {
        match join.named {
            Some(entry) => Names::Entry(usize::from(entry)),
            None => Names::Pairs(join.output),
        }
    }

    /// `colname_is_unique`, negated.
    fn taken(&self, set: Names<'_>, parents: &[&str], name: &str) -> bool {
        let in_set = match set {
            Names::Entry(entry) => {
                let start = self.starts[entry];
                self.names[start..start + self.scope[entry].columns.len()].contains(&Some(name))
            }
            Names::Pairs(pairs) => pairs
                .iter()
                .any(|&pair| self.names[self.slot(pair)] == Some(name)),
        };
        in_set || parents.contains(&name) || self.using_names.as_slice().contains(&name)
    }

    /// `make_colname_unique`: `name`, or `name_N` for the first free `N`,
    /// dropping characters from `name` to keep the result under
    /// `NAMEDATALEN`.
    fn unique(&self, name: &'x str, set: Names<'_>, parents: &[&str]) -> Result<&'x str, SqlError> {
        if !self.taken(set, parents, name) {
            return Ok(name);
        }
        let mut length = name.len();
        for suffix in 1u32.. {
            let candidate = loop {
                let candidate = crate::stack_format!(160, "{}_{}", &name[..length], suffix);
                if candidate.len() < NAME_LENGTH {
                    break candidate;
                }
                length -= 1;
                while !name.is_char_boundary(length) {
                    length -= 1;
                }
            };
            if !self.taken(set, parents, candidate.as_str()) {
                return self.arena.alloc_str(candidate.as_str()).map_err(full);
            }
        }
        unreachable!("an unused suffix exists")
    }

    /// `set_using_names` of `node`, under the `USING` names above it.
    fn using(&mut self, node: Node, parents: &'x [&'x str]) -> Result<(), SqlError> {
        let index = match node {
            Node::Entry(entry) => {
                self.entry_parents[usize::from(entry)] = parents;
                return Ok(());
            }
            Node::Join(index) => usize::from(index),
        };
        self.join_parents[index] = parents;
        let join = self.joins[index];
        let mut below = parents;
        if let Some(merged) = join.merged {
            let mut chosen = ArenaList::new(self.arena);
            for name in parents {
                chosen.push(*name).map_err(full)?;
            }
            for (column, &(written, left, right)) in join.using.iter().enumerate() {
                let at = self.join_slot(&join, column);
                // A name pushed down from a join above, else the join's
                // alias for the column or its written name.
                let name = match self.names[at] {
                    Some(pushed) => pushed,
                    None => {
                        let preferred = join.aliases.get(column).copied().unwrap_or(written);
                        let name = self.unique(preferred, Self::join_names(&join), parents)?;
                        if self.unique_using {
                            self.using_names.push(name).map_err(full)?;
                        }
                        self.names[at] = Some(name);
                        name
                    }
                };
                for pair in [(merged, column as u16), left, right] {
                    let slot = self.slot(pair);
                    self.names[slot] = Some(name);
                }
                chosen.push(name).map_err(full)?;
            }
            below = chosen.into_mut_slice().map_err(full)?;
        }
        self.using(join.left, below)?;
        self.using(join.right, below)
    }

    /// `set_relation_column_names` or `set_join_column_names` of `entry`:
    /// its columns' names and whether it prints them as an alias list.
    fn entry(&mut self, entry: usize) -> Result<Option<(&'x [&'x str], bool)>, SqlError> {
        let joined = self.scope[entry];
        let source = self.sources.get(entry).copied().unwrap_or(Source::RuleRow);
        let start = self.starts[entry];
        let width = joined.columns.len();
        let mut changed = false;
        match source {
            // Every `USING` column was named from the top.
            Source::Merged => {}
            Source::Join(index) => {
                let join = self.joins[usize::from(index)];
                if join.output.len() != width {
                    return Ok(None);
                }
                let parents = self.join_parents[usize::from(index)];
                // The merged columns were named from the top; each other
                // column is its input's, unless pushed down or aliased.
                for column in join.using.len()..width {
                    let Some(input) = self.names[self.slot(join.output[column])] else {
                        return Ok(None);
                    };
                    let name = match self.names[start + column] {
                        Some(pushed) => pushed,
                        None => {
                            let preferred = join.aliases.get(column).copied().unwrap_or(input);
                            let name = self.unique(preferred, Names::Entry(entry), parents)?;
                            self.names[start + column] = Some(name);
                            name
                        }
                    };
                    changed |= name != input;
                }
            }
            _ => {
                let parents = self.entry_parents[entry];
                for column in 0..width {
                    // A written alias, else the column's own name.
                    let own = joined.columns.name(column);
                    let real = match source {
                        Source::Relation(columns) => {
                            columns.get(column).map_or(own, |real| real.name)
                        }
                        _ => own,
                    };
                    let name = match self.names[start + column] {
                        Some(pushed) => pushed,
                        None => {
                            let name = self.unique(own, Names::Entry(entry), parents)?;
                            self.names[start + column] = Some(name);
                            name
                        }
                    };
                    changed |= name != real;
                }
            }
        }
        let mut names = ArenaList::new(self.arena);
        for chosen in &self.names[start..start + width] {
            let Some(name) = *chosen else {
                return Ok(None);
            };
            names.push(name).map_err(full)?;
        }
        let listed = match source {
            Source::Relation(_) | Source::RuleRow | Source::Join(_) => changed,
            Source::Function => true,
            Source::TableFunction | Source::Merged => false,
            Source::Derived { written } => written || changed,
        };
        Ok(Some((names.into_mut_slice().map_err(full)?, listed)))
    }
}

/// A FROM function as the call it makes.
fn function_call<'x>(function: &TableRef<'x>, arena: &'x Arena) -> Result<&'x Expr<'x>, SqlError> {
    let args = function.func_args.unwrap_or(&[]);
    // The parser keeps a qualified function's schema beside its name; a call
    // names it as `schema.name`.
    let name = match function.schema {
        Some(schema) => {
            use core::fmt::Write as _;
            let mut name = ArenaString::new(arena);
            write!(name, "{schema}.{}", function.table).map_err(full)?;
            name.as_str()
        }
        None => function.table,
    };
    arena
        .alloc(Expr::Call {
            kind: if crate::sql::eval::sql_syntax_call_name(function.table) {
                crate::sql::ast::CallKind::SqlSyntax
            } else {
                crate::sql::ast::CallKind::Routine
            },
            name,
            bound_oid: None,
            bound_strict: None,
            source_position: function.func_source_position,
            args,
            argument_names: function.func_argument_names,
            variadic: function.func_variadic,
            star: false,
            distinct: false,
            order_by: &[],
            over: None,
            filter: None,
        })
        .map(|call| &*call)
        .map_err(full)
}

/// The entries `item` adds to its level, as [`Builder::item`] adds them.
fn item_entries<'x>(item: &'x TableRef<'x>, arena: &'x Arena) -> Result<usize, SqlError> {
    let (
        Some(_),
        Some(Select {
            from: Some(inner), ..
        }),
    ) = (item.join_members, item.subquery)
    else {
        return Ok(1);
    };
    let mut count = usize::from(item.alias.is_some());
    for (base, joins) in segments(inner, arena)? {
        count += item_entries(base, arena)?;
        for join in *joins {
            count += item_entries(&join.table, arena)?;
            count += usize::from(join.using.is_some() || join.natural);
        }
    }
    Ok(count)
}

/// Marks in `visible` the entries an aliased join's conditions read: its
/// members from `start`, but of an inner aliased join only its own entry.
/// Returns the position after them.
fn members<'x>(
    level: &[(&'x TableRef<'x>, &'x [crate::sql::ast::Join<'x>])],
    start: usize,
    visible: &mut u64,
    arena: &'x Arena,
) -> Result<usize, SqlError> {
    let mark = |visible: &mut u64, position: usize| {
        if position < MAX_LEVEL_ITEMS {
            *visible |= 1 << position;
        }
    };
    let mut position = start;
    for (base, joins) in level {
        let items = core::iter::once(*base).chain(joins.iter().map(|join| &join.table));
        for (index, item) in items.enumerate() {
            match (item.join_members, item.subquery) {
                (
                    Some(_),
                    Some(Select {
                        from: Some(inner), ..
                    }),
                ) if item.alias.is_none() => {
                    position = members(segments(inner, arena)?, position, visible, arena)?;
                }
                (Some(_), _) => {
                    position += item_entries(item, arena)?;
                    mark(visible, position - 1);
                }
                _ => {
                    mark(visible, position);
                    position += 1;
                }
            }
            // A `USING` join's merged columns follow its right input.
            if index != 0 && (joins[index - 1].using.is_some() || joins[index - 1].natural) {
                mark(visible, position);
                position += 1;
            }
        }
    }
    Ok(position)
}

/// Prints a level's FROM items, reading their entries in build order.
struct Printer<'r, 'c, 'x> {
    writer: Writer<'r>,
    context: &'c Context<'x>,
    scope: &'x [Joined<'x>],
    next: usize,
    arena: &'x Arena,
}

impl<'r: 'x, 'c, 'x> Printer<'r, 'c, 'x> {
    fn take(&mut self) -> Joined<'x> {
        let entry = self.scope[self.next];
        self.next += 1;
        entry
    }

    fn segment(
        &mut self,
        base: &'x TableRef<'x>,
        joins: &'x [crate::sql::ast::Join<'x>],
        output: &mut Output<'_>,
    ) -> Result<(), SqlError> {
        let pretty = self.writer.pretty;
        if !pretty {
            for _ in joins {
                output.push("(")?;
            }
        }
        self.item(base, output)?;
        for join in joins {
            let keyword = match join.kind {
                JoinKind::Inner if join.on.is_none() && join.using.is_none() && !join.natural => {
                    " CROSS JOIN "
                }
                JoinKind::Inner => " JOIN ",
                JoinKind::Cross => " CROSS JOIN ",
                JoinKind::Left => " LEFT JOIN ",
                JoinKind::Right => " RIGHT JOIN ",
                JoinKind::Full => " FULL JOIN ",
                // A pulled-up subquery's join exists only in a planned query.
                JoinKind::Comma | JoinKind::Semi | JoinKind::Anti => return output.unsupported(),
            };
            output.keyword(keyword, -STD, STD, JOIN)?;
            // A pretty right side that is itself an unaliased join needs
            // parentheses the unpretty form prints on its own.
            let paren = pretty && join.table.join_members.is_some() && join.table.alias.is_none();
            if paren {
                output.push("(")?;
            }
            self.item(&join.table, output)?;
            if paren {
                output.push(")")?;
            }
            let names = join.using.map(|using| (using.columns, using.alias));
            if join.using.is_some() || join.natural {
                // The names chosen for the merged columns (`usingNames`).
                let merged = self.take();
                output.push(" USING (")?;
                for index in 0..merged.columns.len() {
                    if index != 0 {
                        output.push(", ")?;
                    }
                    push_name(output, merged.printed_column(index))?;
                }
                output.push(")")?;
                if let Some((_, Some(alias))) = names {
                    output.push(" AS ")?;
                    push_name(output, alias)?;
                }
            } else if let Some(condition) = join.on {
                output.push(" ON ")?;
                if !pretty {
                    output.push("(")?;
                }
                self.context.write(condition, Some(oid::BOOL), output)?;
                if !pretty {
                    output.push(")")?;
                }
            } else if join.kind != JoinKind::Inner && join.kind != JoinKind::Cross {
                output.push(" ON TRUE")?;
            }
            if !pretty {
                output.push(")")?;
            }
        }
        Ok(())
    }

    /// Whether a function's arguments reference this level's items.
    fn reads_level(&self, item: &TableRef<'_>) -> bool {
        fn reads(context: &Context<'_>, expression: &Expr<'_>) -> bool {
            let own = match expression {
                Expr::Column { qualifier, name } => context
                    .joined_source(*qualifier, name)
                    .is_some_and(|(source, _)| source.level == 0),
                Expr::WholeRow(name) => context
                    .joined
                    .iter()
                    .any(|joined| joined.level == 0 && joined.addressable && joined.name == *name),
                _ => false,
            };
            let mut found = own;
            if !found {
                let _ = crate::sql::query::walk_children(expression, &mut |child| {
                    found |= reads(context, child);
                    Ok(())
                });
            }
            found
        }
        let functions: &[TableRef<'_>] = match item.rows_from {
            Some(functions) => functions,
            None => core::slice::from_ref(item),
        };
        functions.iter().any(|function| {
            function
                .func_args
                .unwrap_or(&[])
                .iter()
                .any(|argument| reads(self.context, argument))
        })
    }

    /// `get_column_alias_list`: the item's column names.
    fn column_aliases(&self, entry: &Joined<'_>, output: &mut Output<'_>) -> Result<(), SqlError> {
        output.push("(")?;
        for index in 0..entry.columns.len() {
            if index != 0 {
                output.push(", ")?;
            }
            push_name(output, entry.printed_column(index))?;
        }
        output.push(")")
    }

    fn item(&mut self, item: &'x TableRef<'x>, output: &mut Output<'_>) -> Result<(), SqlError> {
        if item.join_members.is_some() {
            let Some(Select {
                from: Some(inner), ..
            }) = item.subquery
            else {
                return output.unsupported();
            };
            let [(base, joins)] = segments(inner, self.arena)? else {
                return output.unsupported();
            };
            let aliased = item.alias.is_some();
            if aliased && self.writer.pretty {
                output.push("(")?;
            }
            if aliased {
                // The join's conditions read the items its alias hides.
                let mut visible = 0u64;
                members(
                    segments(inner, self.arena)?,
                    self.next,
                    &mut visible,
                    self.arena,
                )?;
                let joined = self
                    .arena
                    .alloc_slice_with(self.context.joined.len(), |index| {
                        let mut joined = self.context.joined[index];
                        if index < MAX_LEVEL_ITEMS && visible & (1 << index) != 0 {
                            joined.unqualified = true;
                            joined.addressable = !joined.name.is_empty();
                        }
                        joined
                    })
                    .map_err(full)?;
                let context = Context {
                    joined,
                    ..*self.context
                };
                let mut printer = Printer {
                    writer: self.writer,
                    context: &context,
                    scope: self.scope,
                    next: self.next,
                    arena: self.arena,
                };
                printer.segment(base, joins, output)?;
                self.next = printer.next;
            } else {
                self.segment(base, joins, output)?;
            }
            if aliased && self.writer.pretty {
                output.push(")")?;
            }
            if aliased {
                let entry = self.take();
                output.push(" ")?;
                push_name(output, entry.printed)?;
                if entry.column_names.listed {
                    self.column_aliases(&entry, output)?;
                }
            }
            return Ok(());
        }
        let entry = self.take();
        // A function reading this level's items is implicitly LATERAL.
        if (item.lateral && (item.subquery.is_some() || item.is_function_source()))
            || (item.is_function_source() && self.reads_level(item))
        {
            output.push("LATERAL ")?;
        }
        if let Some(subquery) = item.subquery {
            output.push("(")?;
            let scope = outward(self.scope, self.arena)?;
            self.writer.query(
                scope,
                subquery,
                Naming {
                    names: None,
                    visible: true,
                    unknown: false,
                },
                true,
                self.arena,
                output,
            )?;
            output.push(") ")?;
            push_name(output, entry.printed)?;
            if entry.column_names.listed {
                self.column_aliases(&entry, output)?;
            }
            return Ok(());
        }
        if item.is_function_source() {
            if item.rows_from.is_none() && unqualified_name(item.table) == "json_table" {
                self.json_table(item.func_args.unwrap_or(&[]), output)?;
                output.push(" ")?;
                return push_name(output, entry.printed);
            }
            match item.rows_from {
                Some(functions) => {
                    output.push("ROWS FROM(")?;
                    for (index, function) in functions.iter().enumerate() {
                        if index != 0 {
                            output.push(", ")?;
                        }
                        let call = self
                            .writer
                            .bind(function_call(function, self.arena)?, self.arena)?;
                        self.context.write(call, None, output)?;
                    }
                    output.push(")")?;
                }
                None => {
                    let call = self
                        .writer
                        .bind(function_call(item, self.arena)?, self.arena)?;
                    let call = match (call, column_definitions(item)) {
                        // The definition list is not an argument.
                        (Expr::Call { args, .. }, Some(_)) => {
                            let mut copy = *call;
                            if let Expr::Call { args: written, .. } = &mut copy {
                                *written = &args[..args.len() - 1];
                            }
                            &*self.arena.alloc(copy).map_err(full)?
                        }
                        _ => call,
                    };
                    self.context.write(call, None, output)?;
                }
            }
            if item.with_ordinality {
                output.push(" WITH ORDINALITY")?;
            }
            output.push(" ")?;
            push_name(output, entry.printed)?;
            if let (None, Some(definitions)) = (item.rows_from, column_definitions(item)) {
                output.push("(")?;
                for (index, definition) in definitions.iter().enumerate() {
                    let Some((_, type_oid, type_mod)) = column_definition(self.context, definition)
                    else {
                        return output.unsupported();
                    };
                    if index != 0 {
                        output.push(", ")?;
                    }
                    // The definition list names the columns as the level does.
                    push_name(output, entry.printed_column(index))?;
                    output.push(" ")?;
                    self.context.type_name_mod(type_oid, type_mod, output)?;
                }
                return output.push(")");
            }
            // A function's column list is always printed.
            return self.column_aliases(&entry, output);
        }
        if item.schema.is_none()
            && self.scope[self.next..]
                .iter()
                .any(|joined| joined.cte && joined.name == item.table)
        {
            push_name(output, item.table)?;
            if item.alias.is_some() || entry.column_names.listed || entry.printed != item.table {
                output.push(" ")?;
                push_name(output, entry.printed)?;
            }
            if entry.column_names.listed {
                self.column_aliases(&entry, output)?;
            }
            return Ok(());
        }
        let Some(relation) = Builder::new(self.writer, &[], self.arena).relation(item)? else {
            return output.unsupported();
        };
        if item.inheritance == RelationInheritance::Only {
            output.push("ONLY ")?;
        }
        if !relation.schema_visible {
            push_name(output, relation.schema)?;
            output.push(".")?;
        }
        push_name(output, relation.name)?;
        if item.alias.is_some() || entry.column_names.listed || entry.printed != relation.name {
            output.push(" ")?;
            push_name(output, entry.printed)?;
        }
        if entry.column_names.listed {
            self.column_aliases(&entry, output)?;
        }
        if let Some(sample) = item.sample {
            output.push(match sample.method {
                TableSampleMethod::System => " TABLESAMPLE system (",
                TableSampleMethod::Bernoulli => " TABLESAMPLE bernoulli (",
            })?;
            self.context.write(sample.percentage, None, output)?;
            output.push(")")?;
            if let Some(seed) = sample.repeatable {
                output.push(" REPEATABLE (")?;
                self.context.write(seed, None, output)?;
                output.push(")")?;
            }
        }
        Ok(())
    }
}

/// The type of a `VALUES` column: the common type of its rows' values.
fn values_type(
    context: &Context<'_>,
    rows: &[&Select<'_>],
    column: usize,
) -> Result<Option<i32>, SqlError> {
    let mut found: Option<i32> = None;
    for row in rows {
        let Some(SelectItem::Expr { expression, .. }) = row.items.get(column) else {
            return Ok(None);
        };
        if matches!(expression, Expr::Str(_) | Expr::Null) {
            continue;
        }
        let Some(type_oid) = context.type_of(expression)? else {
            return Ok(None);
        };
        found = Some(match found {
            None => type_oid,
            Some(current) => match (super::numeric_rank(current), super::numeric_rank(type_oid)) {
                (Some(left), Some(right)) if right > left => type_oid,
                _ => current,
            },
        });
    }
    Ok(Some(found.unwrap_or(oid::TEXT)))
}

/// `get_values_def`.
fn values_list(
    context: &Context<'_>,
    rows: &[&Select<'_>],
    output: &mut Output<'_>,
) -> Result<(), SqlError> {
    let width = rows[0].items.len();
    output.push("VALUES ")?;
    for (index, row) in rows.iter().enumerate() {
        if row.items.len() != width {
            return output.unsupported();
        }
        output.push(if index == 0 { "(" } else { ", (" })?;
        for (column, item) in row.items.iter().enumerate() {
            let SelectItem::Expr { expression, .. } = item else {
                return output.unsupported();
            };
            if column != 0 {
                output.push(",")?;
            }
            if matches!(expression, Expr::DefaultMarker) {
                output.push("DEFAULT")?;
            } else if matches!(expression, Expr::Str(_) | Expr::Null) {
                let type_oid = values_type(context, rows, column)?;
                context.write(expression, type_oid, output)?;
            } else {
                // `get_values_def` hides the implicit coercion to the
                // column's common type.
                context.write(expression, None, output)?;
            }
        }
        output.push(")")?;
    }
    Ok(())
}

/// `get_rule_sortgroupclause`.
fn sort_group(
    context: &Context<'_>,
    expression: &Expr<'_>,
    output: &mut Output<'_>,
) -> Result<(), SqlError> {
    let natural = context.type_of(expression)?;
    sort_group_typed(context, expression, natural, output)
}

/// `get_rule_sortgroupclause` of a key coerced to `expected`: a constant
/// always shows its type, so that it is not read back as a position.
pub(super) fn sort_group_typed(
    context: &Context<'_>,
    expression: &Expr<'_>,
    expected: Option<i32>,
    output: &mut Output<'_>,
) -> Result<(), SqlError> {
    if context.is_constant(expression) {
        return context.labeled_constant(expression, expected, output);
    }
    let natural = context.type_of(expression)?;
    let coerced =
        matches!((natural, expected), (Some(natural), Some(expected)) if natural != expected);
    if matches!(expression, Expr::Column { .. }) && !coerced {
        return context.sort_column(expression, output);
    }
    if matches!(expression, Expr::WholeRow(_)) && !coerced {
        return context.write(expression, None, output);
    }
    let paren = context.pretty
        || coerced
        || matches!(
            expression,
            Expr::Call {
                kind: crate::sql::ast::CallKind::Routine,
                ..
            }
        );
    if paren {
        output.push("(")?;
    }
    context.write(expression, expected.or(natural), output)?;
    if paren {
        output.push(")")?;
    }
    Ok(())
}

/// `get_rule_orderby`'s direction: the default `<` ordering prints nothing.
pub(super) fn order_direction(
    order: &OrderBy<'_>,
    output: &mut Output<'_>,
) -> Result<(), SqlError> {
    if order.descending {
        output.push(" DESC")?;
        if !order.nulls_first {
            output.push(" NULLS LAST")?;
        }
    } else if order.nulls_first {
        output.push(" NULLS FIRST")?;
    }
    Ok(())
}

/// `get_rule_groupingset`.
fn grouping_element(
    context: &Context<'_>,
    items: &[&Expr<'_>],
    element: &GroupingElement<'_>,
    omit_parens: bool,
    output: &mut Output<'_>,
) -> Result<(), SqlError> {
    let item = |index: u16| items.get(usize::from(index)).copied();
    let list = |members: &[u16], output: &mut Output<'_>| -> Result<(), SqlError> {
        let paren = !omit_parens || members.len() != 1;
        if paren {
            output.push("(")?;
        }
        for (position, member) in members.iter().enumerate() {
            if position != 0 {
                output.push(", ")?;
            }
            let Some(expression) = item(*member) else {
                return output.unsupported();
            };
            sort_group(context, expression, output)?;
        }
        if paren {
            output.push(")")?;
        }
        Ok(())
    };
    let (keyword, members, omit) = match element {
        GroupingElement::Expression(index) => return list(core::slice::from_ref(index), output),
        GroupingElement::List(members) => return list(members, output),
        GroupingElement::Rollup(members) => ("ROLLUP(", *members, true),
        GroupingElement::Cube(members) => ("CUBE(", *members, true),
        GroupingElement::Sets(members) => ("GROUPING SETS (", *members, false),
    };
    output.push(keyword)?;
    for (index, member) in members.iter().enumerate() {
        if index != 0 {
            output.push(", ")?;
        }
        grouping_element(context, items, member, omit, output)?;
    }
    output.push(")")
}

/// `get_rule_windowspec`.
pub(super) fn window_spec(
    context: &Context<'_>,
    window: &WindowSpec<'_>,
    output: &mut Output<'_>,
) -> Result<(), SqlError> {
    output.push("(")?;
    let mut space = false;
    if let Some(base) = window.base {
        push_name(output, base)?;
        space = true;
    }
    if !window.partition_by.is_empty() && window.base.is_none() {
        output.push("PARTITION BY ")?;
        for (index, expression) in window.partition_by.iter().enumerate() {
            if index != 0 {
                output.push(", ")?;
            }
            sort_group(context, expression, output)?;
        }
        space = true;
    }
    if !window.order_by.is_empty() && !window.copied_order {
        if space {
            output.push(" ")?;
        }
        output.push("ORDER BY ")?;
        for (index, order) in window.order_by.iter().enumerate() {
            if index != 0 {
                output.push(", ")?;
            }
            sort_group(context, order.expression, output)?;
            order_direction(order, output)?;
        }
        space = true;
    }
    if let Some(frame) = window.frame {
        if space {
            output.push(" ")?;
        }
        output.push(match frame.units {
            FrameUnits::Rows => "ROWS ",
            FrameUnits::Range => "RANGE ",
            FrameUnits::Groups => "GROUPS ",
        })?;
        if frame.between {
            output.push("BETWEEN ")?;
        }
        let bound = |bound: &FrameBound<'_>, output: &mut Output<'_>| -> Result<(), SqlError> {
            match bound {
                FrameBound::UnboundedPreceding => output.push("UNBOUNDED PRECEDING"),
                FrameBound::UnboundedFollowing => output.push("UNBOUNDED FOLLOWING"),
                FrameBound::CurrentRow => output.push("CURRENT ROW"),
                FrameBound::Preceding(offset) | FrameBound::Following(offset) => {
                    context.write(offset, None, output)?;
                    output.push(if matches!(bound, FrameBound::Preceding(_)) {
                        " PRECEDING"
                    } else {
                        " FOLLOWING"
                    })
                }
            }
        };
        bound(&frame.start, output)?;
        if frame.between {
            output.push(" AND ")?;
            bound(&frame.end, output)?;
        }
        output.push(match frame.exclusion {
            FrameExclusion::NoOthers => "",
            FrameExclusion::CurrentRow => " EXCLUDE CURRENT ROW",
            FrameExclusion::Group => " EXCLUDE GROUP",
            FrameExclusion::Ties => " EXCLUDE TIES",
        })?;
    }
    output.push(")")
}

/// The type of a sublink query's first output column, read under the
/// scope of the expression that holds it.
pub(super) fn sublink_type<'x>(
    context: &Context<'x>,
    select: &'x Select<'x>,
) -> Result<Option<i32>, SqlError> {
    let writer = Writer {
        storage: context.storage,
        txid: context.txid,
        pretty: context.pretty,
        dependencies: context.dependencies,
        qualify: false,
    };
    let scope = outward(context.joined, context.arena)?;
    Ok(writer
        .output_columns(scope, select, context.arena)?
        .and_then(|columns| columns.first())
        .and_then(|column| column.type_oid))
}

/// A sublink's query (`get_sublink_expr`): printed under the scope of the
/// expression that holds it, its columns named only by their own names.
pub(super) fn sublink<'x>(
    context: &Context<'x>,
    select: &'x Select<'x>,
    output: &mut Output<'_>,
) -> Result<(), SqlError> {
    let arena = output.arena;
    let writer = Writer {
        storage: context.storage,
        txid: context.txid,
        pretty: context.pretty,
        dependencies: context.dependencies,
        qualify: false,
    };
    // Expressions outside a query layout start the query at no indentation.
    let scope = outward(context.joined, arena)?;
    writer.query(
        scope,
        select,
        Naming {
            names: None,
            visible: false,
            unknown: false,
        },
        true,
        arena,
        output,
    )
}

/// `get_json_table`: a `JSON_TABLE` FROM item in PostgreSQL's layout, its
/// paths canonical and named (`json_table_path_N` in written order when
/// unnamed), its regular columns before its nested ones, and only the
/// clauses that differ from each column's defaults.
impl<'r: 'x, 'c, 'x> Printer<'r, 'c, 'x> {
    fn json_table(
        &self,
        args: &'x [&'x Expr<'x>],
        output: &mut Output<'_>,
    ) -> Result<(), SqlError> {
        let [
            document,
            Expr::Str(path),
            path_name,
            Expr::Call {
                name: "__json_table_passing",
                args: passing,
                ..
            },
            Expr::Call {
                name: "__json_table_columns",
                args: columns,
                ..
            },
            Expr::Str(behavior),
        ] = args
        else {
            return output.unsupported();
        };
        let mut names = 0u32;
        output.push("JSON_TABLE(")?;
        output.indent += VAR;
        output.keyword("", 0, 0, 0)?;
        let document = self.writer.bind(document, self.arena)?;
        self.context.write(document, Some(oid::JSONB), output)?;
        output.push(", ")?;
        self.json_path(path, path_name, &mut names, output)?;
        if !passing.is_empty() {
            output.push(" ")?;
            output.keyword("PASSING ", 0, 0, 0)?;
            output.indent += VAR;
            for (index, pair) in passing.chunks(2).enumerate() {
                let [value, Expr::Str(name)] = pair else {
                    return output.unsupported();
                };
                if index != 0 {
                    output.push(", ")?;
                }
                output.keyword("", 0, 0, 0)?;
                let value = self.writer.bind(value, self.arena)?;
                self.context.write(value, None, output)?;
                output.push(" AS ")?;
                push_name(output, name)?;
            }
            output.indent -= VAR;
        }
        self.json_table_columns(columns, &mut names, output)?;
        if *behavior == "error" {
            output.push(" ERROR ON ERROR")?;
        }
        output.indent -= VAR;
        output.keyword(")", 0, 0, 0)
    }

    /// A path literal and its name.
    fn json_path(
        &self,
        path: &str,
        name: &Expr<'_>,
        names: &mut u32,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError> {
        super::quote_literal(
            output,
            crate::sql::jsonpath::canonicalize(path, self.arena)?,
        )?;
        output.push(" AS ")?;
        match name {
            Expr::Str(name) => push_name(output, name)?,
            _ => output.push(crate::stack_format!(32, "json_table_path_{}", *names).as_str())?,
        }
        if !matches!(name, Expr::Str(_)) {
            *names += 1;
        }
        Ok(())
    }

    /// `get_json_table_columns`.
    fn json_table_columns(
        &self,
        columns: &'x [&'x Expr<'x>],
        names: &mut u32,
        output: &mut Output<'_>,
    ) -> Result<(), SqlError> {
        output.push(" ")?;
        output.keyword("COLUMNS (", 0, 0, 0)?;
        output.indent += VAR;
        let mut regular = false;
        for column in columns {
            let Expr::Call { name, args, .. } = column else {
                return output.unsupported();
            };
            if *name == "__json_table_nested" {
                continue;
            }
            if regular {
                output.push(", ")?;
            }
            regular = true;
            output.keyword("", 0, 0, 0)?;
            self.json_table_column(name, args, output)?;
        }
        let mut comma = regular;
        for column in columns {
            let Expr::Call {
                name: "__json_table_nested",
                args: [Expr::Str(path), path_name, Expr::Call { args: nested, .. }],
                ..
            } = column
            else {
                continue;
            };
            if comma {
                output.push(",")?;
            }
            comma = true;
            output.push(" ")?;
            output.keyword("NESTED PATH ", 0, 0, 0)?;
            self.json_path(path, path_name, names, output)?;
            self.json_table_columns(nested, names, output)?;
        }
        output.indent -= VAR;
        output.keyword(")", 0, 0, 0)
    }

    fn json_table_column(
        &self,
        kind: &str,
        args: &'x [&'x Expr<'x>],
        output: &mut Output<'_>,
    ) -> Result<(), SqlError> {
        match (kind, args) {
            ("__json_table_ordinality", [Expr::Str(name)]) => {
                push_name(output, name)?;
                output.push(" FOR ORDINALITY")
            }
            (
                "__json_table_exists",
                [
                    Expr::Str(name),
                    Expr::Str(type_name),
                    Expr::Int(type_mod),
                    Expr::Str(path),
                    Expr::Str(behavior),
                ],
            ) => {
                let Some(type_oid) = self.context.named_type(type_name) else {
                    return output.unsupported();
                };
                push_name(output, name)?;
                output.push(" ")?;
                self.context.type_name_mod(
                    type_oid,
                    i32::try_from(*type_mod).unwrap_or(-1),
                    output,
                )?;
                output.push(" EXISTS PATH ")?;
                super::quote_literal(
                    output,
                    crate::sql::jsonpath::canonicalize(path, self.arena)?,
                )?;
                match *behavior {
                    "false" => Ok(()),
                    "true" => output.push(" TRUE ON ERROR"),
                    "unknown" => output.push(" UNKNOWN ON ERROR"),
                    "error" => output.push(" ERROR ON ERROR"),
                    _ => output.unsupported(),
                }
            }
            (
                "__json_table_value",
                [
                    Expr::Str(name),
                    Expr::Str(type_name),
                    Expr::Int(type_mod),
                    Expr::Str(path),
                    Expr::Str(format),
                    Expr::Str(wrapper),
                    Expr::Str(quotes),
                    empty_default,
                    error_default,
                    Expr::Str(empty_code),
                    Expr::Str(error_code),
                ],
            ) => {
                let Some(type_oid) = self.context.named_type(type_name) else {
                    return output.unsupported();
                };
                push_name(output, name)?;
                output.push(" ")?;
                self.context.type_name_mod(
                    type_oid,
                    i32::try_from(*type_mod).unwrap_or(-1),
                    output,
                )?;
                // `transformJsonTableColumn`'s `JSON_QUERY` columns.
                let query = *format == "json"
                    || *wrapper != "unspecified"
                    || *quotes != "unspecified"
                    || ColType::from_sql_name(type_name).is_some_and(|ctype| {
                        matches!(
                            ctype,
                            ColType::Json | ColType::Jsonb | ColType::Array(_) | ColType::Record
                        )
                    })
                    || crate::storage::NamedTypeKind::from_oid(type_oid).is_some_and(
                        |(kind, _, array)| {
                            array || kind == crate::storage::NamedTypeKind::Composite
                        },
                    );
                // A string-category type's query column names its format.
                if query && matches!(type_oid, oid::TEXT | oid::VARCHAR | oid::BPCHAR | oid::NAME) {
                    output.push(" FORMAT JSON")?;
                }
                output.push(" PATH ")?;
                super::quote_literal(
                    output,
                    crate::sql::jsonpath::canonicalize(path, self.arena)?,
                )?;
                if query {
                    output.push(match *wrapper {
                        "conditional" => " WITH CONDITIONAL WRAPPER",
                        "unconditional" => " WITH UNCONDITIONAL WRAPPER",
                        _ => " WITHOUT WRAPPER",
                    })?;
                    output.push(if *quotes == "omit" {
                        " OMIT QUOTES"
                    } else {
                        " KEEP QUOTES"
                    })?;
                }
                for (code, default, on) in [
                    (empty_code, empty_default, " ON EMPTY"),
                    (error_code, error_default, " ON ERROR"),
                ] {
                    match *code {
                        "null" => continue,
                        "error" => output.push(" ERROR")?,
                        "array" => output.push(" EMPTY ARRAY")?,
                        "object" => output.push(" EMPTY OBJECT")?,
                        "default" => {
                            output.push(" DEFAULT ")?;
                            let default = self.writer.bind(default, self.arena)?;
                            self.context.write(default, Some(type_oid), output)?;
                        }
                        _ => return output.unsupported(),
                    }
                    output.push(on)?;
                }
                Ok(())
            }
            _ => output.unsupported(),
        }
    }
}
