//! EXPLAIN of a statement that rewrite rules or an auto-updatable view
//! change: the queries PostgreSQL's rewriter produces, each as a statement
//! the planner explains.
//!
//! Each rule action reads the rewritten statement's rows as PostgreSQL's
//! `rewriteRuleAction` joins them in: an `INSERT`'s single `VALUES` row is
//! substituted for `NEW`, several rows become the `*VALUES*` list, a
//! query PostgreSQL cannot pull up is read as the `*SELECT*` subquery, and
//! an `UPDATE` or `DELETE` joins its target relation (and its own `FROM`
//! or `USING` items) into the action. Every action is rewritten again by
//! the rules of its own target, in PostgreSQL's order.

use crate::mem::arena::{Arena, ArenaList};
use crate::sql::ast::{
    CaseOrigin, Delete, Expr, FromClause, Insert, Join, JoinKind, QualName, Select, SelectItem,
    SetOp, SetOperationSyntax, SetTree, Stmt, TableRef, Update,
};
use crate::sql::eval::{SqlError, arena_full, sqlstate};
use crate::sql::query;
use crate::sql::rule_rewrite;
use crate::sql_err;
use crate::storage::{ResolvedRelation, RewriteEvent, RewriteMode, RuleTarget, Storage};

use super::{
    BlockId, Plan, PlanNode, RewriteFailure, Segment, plan_derived, plan_select, selects_aggregate,
};
use crate::util::StackStr;

/// The statements a statement is rewritten into.
pub(super) struct Rewritten<'a> {
    /// The statements, in PostgreSQL's order.
    pub(super) statements: &'a [&'a Stmt<'a>],
    /// The set operations that rule actions' queries are, whose range
    /// tables hold the actions' `OLD` and `NEW` ahead of their inputs.
    pub(super) action_sets: &'a [&'a SetTree<'a>],
}

/// The statements `statement` is rewritten into, or None when no rule or
/// view rewrite applies.
pub(super) fn rewritten_statements<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Stmt<'a>,
    arena: &'a Arena,
) -> Result<Option<Rewritten<'a>>, SqlError> {
    let role = crate::sql::guc::active_session_replication_role()?;
    if !rule_rewrite::statement_is_rewritten(storage, txid, role, statement) {
        return Ok(None);
    }
    // The rewriter's own errors (recursion, views it cannot update, RETURNING
    // lists) come before anything is planned.
    rule_rewrite::walk_rewritten(storage, txid, role, statement, arena, &mut |_| Ok(()))?;
    let mut out = ArenaList::new(arena);
    let rewriter = Rewriter {
        storage,
        txid,
        role,
        arena,
        action_sets: core::cell::RefCell::new(ArenaList::new(arena)),
    };
    rewriter.query(statement, &mut out)?;
    let out = out.as_slice();
    if let [only] = out
        && core::ptr::eq(*only, statement)
    {
        return Ok(None);
    }
    Ok(Some(Rewritten {
        statements: out,
        action_sets: rewriter.action_sets.into_inner().as_slice(),
    }))
}

struct Rewriter<'s, 'a> {
    storage: &'s Storage,
    txid: u32,
    role: crate::sql::guc::SessionReplicationRole,
    arena: &'a Arena,
    /// The set operations of the actions' queries.
    action_sets: core::cell::RefCell<ArenaList<'a, &'a SetTree<'a>>>,
}

/// How an `INSERT`'s `NEW` row is read.
#[derive(Clone, Copy)]
enum Inserted<'a> {
    /// A single `VALUES` row, in the statement's column order.
    Row(&'a [&'a Expr<'a>]),
    /// A query's output expressions over its own FROM items.
    Query {
        items: &'a [&'a Expr<'a>],
        from: Option<&'a FromClause<'a>>,
        where_clause: Option<&'a Expr<'a>>,
    },
}

/// The statement a rule rewrites, as its actions read it.
struct Original<'a> {
    statement: &'a Stmt<'a>,
    event: RewriteEvent,
    /// The name the statement's target is exposed as.
    exposed: &'a str,
    /// The target relation's columns, and each one's default.
    columns: &'a [&'a str],
    defaults: &'a [Option<&'a Expr<'a>>],
    /// The INSERT's column list, in order.
    inserted_columns: &'a [&'a str],
    inserted: Option<Inserted<'a>>,
    /// UPDATE and DELETE: the target as a FROM item, its other FROM or
    /// USING items, and its qualified condition.
    target: Option<TableRef<'a>>,
    extras: Option<FromClause<'a>>,
    condition: Option<&'a Expr<'a>>,
}

/// How an UPDATE or DELETE action joins the original's target relation
/// (PostgreSQL's `keeporig` and the OLD entry the rule's parse added).
#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetJoin {
    /// The action reads OLD (or NEW of an UPDATE): the target joins last.
    Last,
    /// Only the conditions read it: the original's FROM list comes first.
    First,
    /// Nothing reads it.
    None,
}

fn alloc<T: Copy>(arena: &Arena, value: T) -> Result<&T, SqlError> {
    arena
        .alloc(value)
        .map(|value| &*value)
        .map_err(|_| arena_full())
}

fn column<'a>(
    arena: &'a Arena,
    qualifier: &'a str,
    name: &'a str,
) -> Result<&'a Expr<'a>, SqlError> {
    alloc(
        arena,
        Expr::Column {
            qualifier: Some(qualifier),
            name,
        },
    )
}

/// The FROM list of `parts` in order, each joined to the ones before it by
/// a comma.
fn concat_from<'a>(
    parts: &[Option<FromClause<'a>>],
    arena: &'a Arena,
) -> Result<Option<FromClause<'a>>, SqlError> {
    let mut base = None;
    let mut joins = ArenaList::new(arena);
    for part in parts.iter().flatten() {
        match base {
            None => base = Some(part.base),
            Some(_) => joins
                .push(Join {
                    table: part.base,
                    kind: JoinKind::Comma,
                    on: None,
                    using: None,
                    natural: false,
                })
                .map_err(|_| arena_full())?,
        }
        for join in part.joins {
            joins.push(*join).map_err(|_| arena_full())?;
        }
    }
    Ok(base.map(|base| FromClause {
        base,
        joins: joins.as_slice(),
    }))
}

fn single_from(table: TableRef<'_>) -> FromClause<'_> {
    FromClause {
        base: table,
        joins: &[],
    }
}

/// Whether `expression` names a column of `qualifier` (any of `names`), or
/// an unqualified column in `columns` when given.
fn mentions(expression: &Expr<'_>, qualifiers: &[&str], columns: &[&str]) -> bool {
    let mut found = false;
    expression.for_each_column_reference(&mut |qualifier, name| {
        found |= match qualifier {
            Some(qualifier) => qualifiers
                .iter()
                .any(|known| known.eq_ignore_ascii_case(qualifier)),
            None => columns.contains(&name),
        };
    });
    found
}

/// Every expression of a rule action, for [`mentions`].
fn action_expressions<'a>(statement: &Stmt<'a>, visit: &mut dyn FnMut(&'a Expr<'a>)) {
    fn select<'a>(select: &Select<'a>, visit: &mut dyn FnMut(&'a Expr<'a>)) {
        for item in select.items {
            if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
                visit(expression);
            }
        }
        select.where_clause.into_iter().for_each(&mut *visit);
        select.having.into_iter().for_each(&mut *visit);
        select.group_by.iter().copied().for_each(&mut *visit);
        if let Some(from) = &select.from {
            from.joins
                .iter()
                .filter_map(|join| join.on)
                .for_each(&mut *visit);
        }
    }
    match statement {
        Stmt::Insert(insert) => {
            for row in insert.rows {
                row.iter().copied().for_each(&mut *visit);
            }
            if let Some(query) = insert.select {
                select(query, visit);
            }
        }
        Stmt::Update(update) => {
            update
                .assignments
                .iter()
                .for_each(|(_, value)| visit(value));
            update.where_clause.into_iter().for_each(&mut *visit);
        }
        Stmt::Delete(delete) => delete.where_clause.into_iter().for_each(&mut *visit),
        Stmt::Select(query) => select(query, visit),
        _ => {}
    }
}

/// PostgreSQL's name of a query's output column (`FigureColname`).
pub(super) fn output_name<'a>(item: &SelectItem<'a>) -> &'a str {
    fn figure<'a>(expression: &Expr<'a>) -> Option<&'a str> {
        match expression {
            Expr::Column { name, .. } => Some(name),
            Expr::Call { name, .. } => Some(name),
            Expr::Cast {
                operand, type_name, ..
            } => figure(operand).or(Some(type_name)),
            _ => None,
        }
    }
    match item {
        SelectItem::Expr {
            alias: Some(alias), ..
        } => alias,
        SelectItem::Expr { expression, .. } => figure(expression).unwrap_or("?column?"),
        _ => "?column?",
    }
}

/// Whether PostgreSQL pulls `select` up into the query reading it
/// (`is_simple_subquery`), so its FROM items are read in place.
pub(super) fn pulled_up(
    storage: &Storage,
    txid: u32,
    select: &Select<'_>,
    arena: &Arena,
) -> Result<bool, SqlError> {
    Ok(!select.distinct
        && select.distinct_on.is_empty()
        && select.windows.is_empty()
        && select.group_by.is_empty()
        && select.grouping_sets.is_empty()
        && select.having.is_none()
        && select.order_by.is_empty()
        && select.limit.is_none()
        && select.offset.is_none()
        && select.with.is_empty()
        && select.set_body.is_none()
        && select.locking.is_empty()
        // Parse analysis expanded `*` into the columns it names.
        && select.items.iter().all(|item| {
            matches!(
                item,
                SelectItem::Expr { .. } | SelectItem::Wildcard(_) | SelectItem::TableWildcard(_)
            )
        })
        && !selects_aggregate(select, storage, txid, arena)?)
}

/// A derived table read as `alias`, as a FROM item.
fn derived<'a>(
    body: &'a Select<'a>,
    alias: &'a str,
    columns: Option<&'a [&'a str]>,
) -> TableRef<'a> {
    TableRef {
        subquery: Some(body),
        col_alias: columns,
        ..query::rule_relation_ref(
            QualName {
                schema: None,
                name: alias,
            },
            Some(alias),
        )
    }
}

/// A `VALUES` list of `rows` as a query.
fn values_query<'a>(
    rows: &[&'a [&'a Expr<'a>]],
    arena: &'a Arena,
) -> Result<&'a Select<'a>, SqlError> {
    let mut tree: Option<&'a SetTree<'a>> = None;
    for row in rows {
        let items = arena
            .alloc_slice_with(row.len(), |index| SelectItem::Expr {
                expression: row[index],
                alias: None,
            })
            .map_err(|_| arena_full())?;
        let leaf = alloc(
            arena,
            SetTree::Select(alloc(arena, query::rule_select(items, None, None))?),
        )?;
        tree = Some(match tree {
            None => leaf,
            Some(left) => alloc(
                arena,
                SetTree::Op {
                    syntax: SetOperationSyntax::Values,
                    operator: SetOp::Union,
                    all: true,
                    left,
                    right: leaf,
                },
            )?,
        });
    }
    let tree =
        tree.ok_or_else(|| sql_err!(sqlstate::INTERNAL_ERROR, "a VALUES list has no rows"))?;
    alloc(
        arena,
        Select {
            set_body: Some(tree),
            ..query::rule_select(&[], None, None)
        },
    )
}

fn values_column_name(index: usize, arena: &Arena) -> Result<&str, SqlError> {
    let name = crate::stack_format!(16, "column{}", index + 1);
    arena.alloc_str(name.as_str()).map_err(|_| arena_full())
}

impl<'a> Rewriter<'_, 'a> {
    /// PostgreSQL's `RewriteQuery`: `statement`'s rule actions and view
    /// rewrite, each rewritten again, with the statement itself first for
    /// INSERT and last otherwise unless an INSTEAD rule replaces it.
    fn query(
        &self,
        statement: &'a Stmt<'a>,
        out: &mut ArenaList<'a, &'a Stmt<'a>>,
    ) -> Result<(), SqlError> {
        let storage = self.storage;
        let txid = self.txid;
        let push = |out: &mut ArenaList<'a, &'a Stmt<'a>>, statement| {
            out.push(statement).map_err(|_| arena_full())
        };
        let Some((name, event)) = rule_rewrite::statement_target(statement) else {
            return push(out, statement);
        };
        let (relation, target) = match storage.resolve_relation(name.schema, name.name, txid) {
            Some(ResolvedRelation::Table(slot)) => (
                ResolvedRelation::Table(slot),
                RuleTarget::Table(slot as u16),
            ),
            Some(ResolvedRelation::View(slot)) => {
                (ResolvedRelation::View(slot), RuleTarget::View(slot as u16))
            }
            _ => return push(out, statement),
        };
        let rewritten = match relation {
            ResolvedRelation::View(_) => true,
            _ => storage
                .firing_rules_for(target, event, self.role, txid)
                .next()
                .is_some(),
        };
        if !rewritten {
            return push(out, statement);
        }
        let original = self.original(statement, relation, event)?;
        let mut products = ArenaList::new(self.arena);
        let mut instead = false;
        let mut exclusions: Option<&'a Expr<'a>> = None;
        rule_rewrite::rules_in_order(
            storage,
            target,
            event,
            self.role,
            txid,
            |slot, definition| {
                let condition = match definition.condition_sql() {
                    Some(sql) => {
                        let sql = self.arena.alloc_str(sql).map_err(|_| arena_full())?;
                        Some(crate::sql::parser::parse_expr(sql, self.arena)?)
                    }
                    None => None,
                };
                let substituted = condition
                    .map(|condition| self.substitute(&original, condition))
                    .transpose()?;
                if definition.mode == RewriteMode::Instead {
                    match substituted {
                        None => instead = true,
                        // `AddInvertedQual`: the original keeps the rows for
                        // which the condition is not true.
                        Some(condition) => {
                            let whens = self
                                .arena
                                .alloc_slice_copy(&[(condition, &Expr::Bool(false))])
                                .map_err(|_| arena_full())?;
                            let not_true = alloc(
                                self.arena,
                                Expr::Case {
                                    operand: None,
                                    whens,
                                    otherwise: Some(&Expr::Bool(true)),
                                    origin: CaseOrigin::BooleanTest {
                                        value: true,
                                        negated: true,
                                    },
                                },
                            )?;
                            exclusions = query::and_where(exclusions, Some(not_true), self.arena)?;
                        }
                    }
                }
                let dependencies = storage.snapshot_rule_dependencies(slot, txid, self.arena)?;
                for sql in definition.action_sql() {
                    let action = query::parse_stored_rule_statement(
                        &definition,
                        sql,
                        storage,
                        txid,
                        dependencies.view(),
                        self.arena,
                    )?;
                    let action = self.bind_action_target(action, dependencies.view())?;
                    let product = self.action(&original, action, condition, substituted)?;
                    let action_set = match product {
                        Stmt::Insert(Insert {
                            select: Some(select),
                            ..
                        }) => select.set_body,
                        Stmt::Select(select) => select.set_body,
                        Stmt::SetQuery(set_query) => Some(set_query.body),
                        _ => None,
                    };
                    if let Some(set) = action_set {
                        self.action_sets
                            .borrow_mut()
                            .push(set)
                            .map_err(|_| arena_full())?;
                    }
                    products.push(product).map_err(|_| arena_full())?;
                }
                Ok(())
            },
        )?;
        let base = match relation {
            ResolvedRelation::View(view)
                if !instead
                    && !rule_rewrite::view_has_instead_trigger(storage, view, event, txid) =>
            {
                instead = true;
                Some(self.view_base(statement)?)
            }
            _ => None,
        };
        let kept = if instead {
            None
        } else if let Some(exclusions) = exclusions {
            Some(self.restricted(&original, exclusions)?)
        } else {
            Some(statement)
        };
        let insert = event == RewriteEvent::Insert;
        if insert && let Some(kept) = kept {
            push(out, kept)?;
        }
        if insert && let Some(base) = base {
            self.query(base, out)?;
        }
        for product in products.as_slice() {
            self.query(product, out)?;
        }
        if !insert && let Some(base) = base {
            self.query(base, out)?;
        }
        if !insert && let Some(kept) = kept {
            push(out, kept)?;
        }
        Ok(())
    }

    /// A stored action's target under its current name, as execution
    /// binds it through the rule's dependencies.
    fn bind_action_target(
        &self,
        action: &'a Stmt<'a>,
        dependencies: crate::storage::StoredQueryDependencyView<'_>,
    ) -> Result<&'a Stmt<'a>, SqlError> {
        let Some((name, _)) = rule_rewrite::statement_target(action) else {
            return Ok(action);
        };
        let Some(relation) =
            rule_rewrite::rule_action_target(self.storage, self.txid, dependencies, name)?
        else {
            return Ok(action);
        };
        let (schema, relation) = match relation {
            ResolvedRelation::Table(slot) => {
                let definition = self.storage.table_def(slot, self.txid);
                (definition.schema, definition.name)
            }
            ResolvedRelation::View(slot) => {
                let view = self.storage.view(slot);
                (view.schema_for(self.txid), view.name_for(self.txid))
            }
            ResolvedRelation::Catalog => return Ok(action),
        };
        let bound = QualName {
            schema: Some(
                self.arena
                    .alloc_str(schema.as_str())
                    .map_err(|_| arena_full())?,
            ),
            name: self
                .arena
                .alloc_str(relation.as_str())
                .map_err(|_| arena_full())?,
        };
        // The action's own references to its target keep the written name.
        let exposed = |alias: Option<&'a str>| alias.or(Some(name.name));
        alloc(
            self.arena,
            match action {
                Stmt::Insert(insert) => Stmt::Insert(Insert {
                    table: bound,
                    ..*insert
                }),
                Stmt::Update(update) => Stmt::Update(Update {
                    table: bound,
                    alias: exposed(update.alias).filter(|alias| *alias != bound.name),
                    ..*update
                }),
                Stmt::Delete(delete) => Stmt::Delete(Delete {
                    table: bound,
                    alias: exposed(delete.alias).filter(|alias| *alias != bound.name),
                    ..*delete
                }),
                _ => return Ok(action),
            },
        )
    }

    /// The statement as its rule actions read it.
    fn original(
        &self,
        statement: &'a Stmt<'a>,
        relation: ResolvedRelation,
        event: RewriteEvent,
    ) -> Result<Original<'a>, SqlError> {
        let arena = self.arena;
        let (columns, defaults): (&'a [&'a str], &'a [Option<&'a Expr<'a>>]) = match relation {
            ResolvedRelation::Table(slot) => {
                let definition = self.storage.table_def(slot, self.txid);
                let columns = definition.columns();
                let names = arena
                    .alloc_slice_with(columns.len(), |_| "")
                    .map_err(|_| arena_full())?;
                let defaults = arena
                    .alloc_slice_with(columns.len(), |_| None)
                    .map_err(|_| arena_full())?;
                for (index, column) in columns.iter().enumerate() {
                    names[index] = arena
                        .alloc_str(column.name.as_str())
                        .map_err(|_| arena_full())?;
                    if !column.default.is_generated()
                        && let Some(sql) = column.default.expression()
                    {
                        let sql = arena.alloc_str(sql.as_str()).map_err(|_| arena_full())?;
                        defaults[index] = Some(crate::sql::parser::parse_expr(sql, arena)?);
                    }
                }
                (&*names, &*defaults)
            }
            ResolvedRelation::View(slot) => {
                let mut descriptions =
                    [crate::sql::types::ColDesc::new("", 0, 0); crate::sql::exec::MAX_PROJ];
                let count = crate::sql::catalog::describe_view(
                    &self.storage.view(slot),
                    self.txid,
                    arena,
                    &mut descriptions,
                )?;
                let names = arena
                    .alloc_slice_with(count, |index| descriptions[index].name)
                    .map_err(|_| arena_full())?;
                let defaults = arena
                    .alloc_slice_with(count, |_| None)
                    .map_err(|_| arena_full())?;
                (&*names, &*defaults)
            }
            ResolvedRelation::Catalog => unreachable!("rules target tables and views"),
        };
        let mut original = Original {
            statement,
            event,
            exposed: "",
            columns,
            defaults,
            inserted_columns: columns,
            inserted: None,
            target: None,
            extras: None,
            condition: None,
        };
        match statement {
            Stmt::Insert(insert) => {
                original.exposed = insert.alias.unwrap_or(insert.table.name);
                if !insert.columns.is_empty() {
                    original.inserted_columns = insert.columns;
                }
                original.inserted = Some(self.inserted(insert, &original)?);
            }
            Stmt::Update(update) => {
                original.exposed = update.alias.unwrap_or(update.table.name);
                original.target = Some(query::rule_relation_ref(update.table, update.alias));
                original.extras = update.from.copied();
                original.condition = update
                    .where_clause
                    .map(|condition| self.qualify(&original, condition))
                    .transpose()?;
            }
            Stmt::Delete(delete) => {
                original.exposed = delete.alias.unwrap_or(delete.table.name);
                original.target = Some(query::rule_relation_ref(delete.table, delete.alias));
                original.extras = delete.using.copied();
                original.condition = delete
                    .where_clause
                    .map(|condition| self.qualify(&original, condition))
                    .transpose()?;
            }
            _ => unreachable!("only INSERT, UPDATE and DELETE are rewritten"),
        }
        Ok(original)
    }

    /// How the INSERT's rows read as `NEW`.
    fn inserted(
        &self,
        insert: &Insert<'a>,
        original: &Original<'a>,
    ) -> Result<Inserted<'a>, SqlError> {
        let arena = self.arena;
        if let Some(select) = insert.select {
            // Views the query reads are read through their queries.
            let probe = if self.storage.has_any_view() {
                query::expand_views(select, self.storage, self.txid, arena)?
            } else {
                select
            };
            if pulled_up(self.storage, self.txid, probe, arena)? {
                let items = arena
                    .alloc_slice_with(select.items.len(), |index| match select.items[index] {
                        SelectItem::Expr { expression, .. } => expression,
                        _ => &Expr::Null,
                    })
                    .map_err(|_| arena_full())?;
                return Ok(Inserted::Query {
                    items,
                    from: select.from.as_ref(),
                    where_clause: select.where_clause,
                });
            }
            // PostgreSQL reads a query it cannot pull up as the `*SELECT*`
            // subquery; `*` items take the target's column names.
            let named = select
                .items
                .iter()
                .all(|item| matches!(item, SelectItem::Expr { .. }));
            let names: &'a [&'a str] = if named {
                arena
                    .alloc_slice_with(select.items.len(), |index| {
                        output_name(&select.items[index])
                    })
                    .map_err(|_| arena_full())?
            } else {
                original.inserted_columns
            };
            let columns = (!named).then_some(names);
            let items = arena
                .alloc_slice_with(names.len(), |_| &Expr::Null)
                .map_err(|_| arena_full())?;
            for (item, name) in items.iter_mut().zip(names) {
                *item = column(arena, "*SELECT*", name)?;
            }
            return Ok(Inserted::Query {
                items,
                from: Some(alloc(
                    arena,
                    single_from(derived(select, "*SELECT*", columns)),
                )?),
                where_clause: None,
            });
        }
        let defaulted = |row: &'a [&'a Expr<'a>]| -> Result<&'a [&'a Expr<'a>], SqlError> {
            let values = arena
                .alloc_slice_with(row.len(), |index| row[index])
                .map_err(|_| arena_full())?;
            for (index, value) in values.iter_mut().enumerate() {
                if matches!(value, Expr::DefaultMarker) {
                    *value = original
                        .inserted_columns
                        .get(index)
                        .and_then(|name| self.default_of(original, name))
                        .unwrap_or(&Expr::Null);
                }
            }
            Ok(values)
        };
        match insert.rows {
            [row] => Ok(Inserted::Row(defaulted(row)?)),
            rows => {
                // Several rows are scanned from their `*VALUES*` list.
                let mut defaulted_rows = ArenaList::new(arena);
                for row in rows {
                    defaulted_rows
                        .push(defaulted(row)?)
                        .map_err(|_| arena_full())?;
                }
                let width = rows.first().map_or(0, |row| row.len());
                let names = arena
                    .alloc_slice_with(width, |_| "")
                    .map_err(|_| arena_full())?;
                let items = arena
                    .alloc_slice_with(width, |_| &Expr::Null)
                    .map_err(|_| arena_full())?;
                for index in 0..width {
                    names[index] = values_column_name(index, arena)?;
                    items[index] = column(arena, "*VALUES*", names[index])?;
                }
                let body = values_query(defaulted_rows.as_slice(), arena)?;
                Ok(Inserted::Query {
                    items,
                    from: Some(alloc(
                        arena,
                        single_from(derived(body, "*VALUES*", Some(names))),
                    )?),
                    where_clause: None,
                })
            }
        }
    }

    fn default_of(&self, original: &Original<'a>, name: &str) -> Option<&'a Expr<'a>> {
        original
            .columns
            .iter()
            .position(|column| *column == name)
            .and_then(|index| original.defaults[index])
    }

    /// The original's unqualified target columns, named through its target.
    fn qualify(
        &self,
        original: &Original<'a>,
        expression: &'a Expr<'a>,
    ) -> Result<&'a Expr<'a>, SqlError> {
        qualify_columns(expression, original.columns, original.exposed, self.arena)
    }

    fn old_value(&self, original: &Original<'a>, name: &'a str) -> Result<&'a Expr<'a>, SqlError> {
        column(self.arena, original.exposed, name)
    }

    fn new_value(&self, original: &Original<'a>, name: &'a str) -> Result<&'a Expr<'a>, SqlError> {
        match original.statement {
            Stmt::Update(update) => match update
                .assignments
                .iter()
                .find(|(assigned, _)| *assigned == name)
            {
                Some((_, value)) => self.qualify(original, value),
                None => self.old_value(original, name),
            },
            Stmt::Insert(_) => {
                let position = original
                    .inserted_columns
                    .iter()
                    .position(|column| *column == name);
                let value = match (original.inserted, position) {
                    (Some(Inserted::Row(row)), Some(position)) => row.get(position).copied(),
                    (Some(Inserted::Query { items, .. }), Some(position)) => {
                        items.get(position).copied()
                    }
                    _ => None,
                };
                Ok(value
                    .or_else(|| self.default_of(original, name))
                    .unwrap_or(&Expr::Null))
            }
            _ => Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a DELETE rule cannot read NEW"
            )),
        }
    }

    /// `expression` with the rule's OLD and NEW replaced by the original's
    /// row.
    fn substitute(
        &self,
        original: &Original<'a>,
        expression: &'a Expr<'a>,
    ) -> Result<&'a Expr<'a>, SqlError> {
        crate::sql::ast::rewrite_expression(
            expression,
            self.arena,
            &mut |node: &'a Expr<'a>| -> Result<Option<&'a Expr<'a>>, RewriteFailure> {
                match node {
                    Expr::Column {
                        qualifier: Some(qualifier),
                        name,
                    } if qualifier.eq_ignore_ascii_case("old") => self
                        .old_value(original, name)
                        .map(Some)
                        .map_err(RewriteFailure),
                    Expr::Column {
                        qualifier: Some(qualifier),
                        name,
                    } if qualifier.eq_ignore_ascii_case("new") => self
                        .new_value(original, name)
                        .map(Some)
                        .map_err(RewriteFailure),
                    _ => Ok(None),
                }
            },
        )
        .map_err(|RewriteFailure(error)| error)
    }

    fn substitute_all(
        &self,
        original: &Original<'a>,
        values: &'a [&'a Expr<'a>],
    ) -> Result<&'a [&'a Expr<'a>], SqlError> {
        let substituted = self
            .arena
            .alloc_slice_with(values.len(), |index| values[index])
            .map_err(|_| arena_full())?;
        for value in substituted.iter_mut() {
            *value = self.substitute(original, value)?;
        }
        Ok(substituted)
    }

    fn substitute_items(
        &self,
        original: &Original<'a>,
        items: &'a [SelectItem<'a>],
    ) -> Result<&'a [SelectItem<'a>], SqlError> {
        let substituted = self
            .arena
            .alloc_slice_with(items.len(), |index| items[index])
            .map_err(|_| arena_full())?;
        for item in substituted.iter_mut() {
            if let SelectItem::Expr { expression, .. } = item {
                *expression = self.substitute(original, expression)?;
            }
        }
        Ok(substituted)
    }

    /// One rule action with the original's rows joined in, as PostgreSQL's
    /// `rewriteRuleAction` builds it.
    fn action(
        &self,
        original: &Original<'a>,
        action: &'a Stmt<'a>,
        written_condition: Option<&'a Expr<'a>>,
        condition: Option<&'a Expr<'a>>,
    ) -> Result<&'a Stmt<'a>, SqlError> {
        let arena = self.arena;
        // The original's rows: an INSERT's query, or an UPDATE's or DELETE's
        // FROM list with its target where the action reads it.
        let (prefix, suffix, original_condition): (
            Option<FromClause<'a>>,
            Option<FromClause<'a>>,
            Option<&'a Expr<'a>>,
        ) = match original.inserted {
            Some(Inserted::Query {
                from, where_clause, ..
            }) => (from.copied(), None, where_clause),
            Some(Inserted::Row(_)) => (None, None, None),
            None => {
                let transition: &[&str] = if original.event == RewriteEvent::Update {
                    &["old", "new"]
                } else {
                    &["old"]
                };
                let mut reads_target = false;
                action_expressions(action, &mut |expression| {
                    reads_target |= mentions(expression, transition, &[]);
                });
                let join = if reads_target {
                    TargetJoin::Last
                } else if written_condition
                    .is_some_and(|condition| mentions(condition, &["old", "new"], &[]))
                    || original
                        .condition
                        .is_some_and(|condition| mentions(condition, &[original.exposed], &[]))
                {
                    TargetJoin::First
                } else {
                    TargetJoin::None
                };
                let target = original.target.map(single_from);
                match join {
                    TargetJoin::Last => (original.extras, target, original.condition),
                    TargetJoin::First => (
                        concat_from(&[target, original.extras], arena)?,
                        None,
                        original.condition,
                    ),
                    TargetJoin::None => (original.extras, None, original.condition),
                }
            }
        };
        let filter = query::and_where(original_condition, condition, arena)?;
        let joined = |own: Option<FromClause<'a>>| concat_from(&[prefix, own, suffix], arena);
        let rewritten = match *action {
            Stmt::Notify { .. } => return Ok(action),
            Stmt::Insert(insert) if insert.select.is_none() => {
                let mut rows = ArenaList::new(arena);
                for row in insert.rows {
                    rows.push(self.substitute_all(original, row)?)
                        .map_err(|_| arena_full())?;
                }
                let rows = rows.as_slice();
                let from = joined(None)?;
                // Execution reads each row an action inserts from a query
                // over the statement's rows, as PostgreSQL's `Result`; several
                // rows append one such query each.
                if from.is_none() && filter.is_none() && rows.len() > 1 {
                    Stmt::Insert(Insert { rows, ..insert })
                } else {
                    let mut tree: Option<&SetTree<'a>> = None;
                    for row in rows {
                        let items = arena
                            .alloc_slice_with(row.len(), |index| SelectItem::Expr {
                                expression: row[index],
                                alias: None,
                            })
                            .map_err(|_| arena_full())?;
                        let leaf = alloc(
                            arena,
                            SetTree::Select(alloc(arena, query::rule_select(items, from, filter))?),
                        )?;
                        tree = Some(match tree {
                            None => leaf,
                            Some(left) => alloc(
                                arena,
                                SetTree::Op {
                                    syntax: SetOperationSyntax::Explicit,
                                    operator: SetOp::Union,
                                    all: true,
                                    left,
                                    right: leaf,
                                },
                            )?,
                        });
                    }
                    let select = match tree {
                        Some(SetTree::Select(select)) => *select,
                        Some(tree) => alloc(
                            arena,
                            Select {
                                set_body: Some(tree),
                                ..query::rule_select(&[], None, None)
                            },
                        )?,
                        None => {
                            return Err(sql_err!(
                                sqlstate::INTERNAL_ERROR,
                                "a rule action inserting no rows"
                            ));
                        }
                    };
                    Stmt::Insert(Insert {
                        rows: &[],
                        select: Some(select),
                        ..insert
                    })
                }
            }
            Stmt::Insert(insert) => {
                let select = insert.select.expect("matched above");
                Stmt::Insert(Insert {
                    select: Some(self.action_select(original, select, &joined, filter)?),
                    ..insert
                })
            }
            Stmt::Select(_) => {
                let Stmt::Select(select) = action else {
                    unreachable!("matched above");
                };
                Stmt::Select(*self.action_select(original, select, &joined, filter)?)
            }
            Stmt::Update(update) => {
                let target = update.alias.unwrap_or(update.table.name);
                let columns = self.relation_columns(update.table)?;
                let assignments = arena
                    .alloc_slice_with(update.assignments.len(), |index| update.assignments[index])
                    .map_err(|_| arena_full())?;
                for (_, value) in assignments.iter_mut() {
                    *value =
                        self.substitute(original, qualify_columns(value, columns, target, arena)?)?;
                }
                let own = update
                    .where_clause
                    .map(|own| {
                        self.substitute(original, qualify_columns(own, columns, target, arena)?)
                    })
                    .transpose()?;
                let from = joined(update.from.copied())?;
                Stmt::Update(Update {
                    assignments,
                    from: from.map(|from| alloc(arena, from)).transpose()?,
                    where_clause: query::and_where(own, filter, arena)?,
                    ..update
                })
            }
            Stmt::Delete(delete) => {
                let target = delete.alias.unwrap_or(delete.table.name);
                let columns = self.relation_columns(delete.table)?;
                let own = delete
                    .where_clause
                    .map(|own| {
                        self.substitute(original, qualify_columns(own, columns, target, arena)?)
                    })
                    .transpose()?;
                let using = joined(delete.using.copied())?;
                Stmt::Delete(Delete {
                    using: using.map(|using| alloc(arena, using)).transpose()?,
                    where_clause: query::and_where(own, filter, arena)?,
                    ..delete
                })
            }
            // A rule's grammar admits no other action.
            _ => {
                return Err(sql_err!(sqlstate::INTERNAL_ERROR, "unexpected rule action"));
            }
        };
        alloc(arena, rewritten)
    }

    /// An action's query (a SELECT action, or an INSERT action's source)
    /// over the original's rows.
    fn action_select(
        &self,
        original: &Original<'a>,
        select: &'a Select<'a>,
        joined: &dyn Fn(Option<FromClause<'a>>) -> Result<Option<FromClause<'a>>, SqlError>,
        filter: Option<&'a Expr<'a>>,
    ) -> Result<&'a Select<'a>, SqlError> {
        let from = joined(select.from)?;
        if select.set_body.is_some() {
            if from != select.from || filter.is_some() {
                return Err(sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "conditional UNION/INTERSECT/EXCEPT statements are not implemented"
                ));
            }
            return Ok(select);
        }
        let own = select
            .where_clause
            .map(|own| self.substitute(original, own))
            .transpose()?;
        alloc(
            self.arena,
            Select {
                items: self.substitute_items(original, select.items)?,
                from,
                where_clause: query::and_where(own, filter, self.arena)?,
                ..*select
            },
        )
    }

    fn relation_columns(&self, name: QualName<'a>) -> Result<&'a [&'a str], SqlError> {
        let arena = self.arena;
        match self
            .storage
            .resolve_relation(name.schema, name.name, self.txid)
        {
            Some(ResolvedRelation::Table(slot)) => {
                let definition = self.storage.table_def(slot, self.txid);
                let columns = definition.columns();
                let names = arena
                    .alloc_slice_with(columns.len(), |_| "")
                    .map_err(|_| arena_full())?;
                for (name, column) in names.iter_mut().zip(columns) {
                    *name = arena
                        .alloc_str(column.name.as_str())
                        .map_err(|_| arena_full())?;
                }
                Ok(names)
            }
            Some(ResolvedRelation::View(slot)) => {
                let mut descriptions =
                    [crate::sql::types::ColDesc::new("", 0, 0); crate::sql::exec::MAX_PROJ];
                let count = crate::sql::catalog::describe_view(
                    &self.storage.view(slot),
                    self.txid,
                    arena,
                    &mut descriptions,
                )?;
                arena
                    .alloc_slice_with(count, |index| descriptions[index].name)
                    .map(|names| &*names)
                    .map_err(|_| arena_full())
            }
            _ => Ok(&[]),
        }
    }

    /// The original restricted to the rows no qualified INSTEAD rule
    /// takes (PostgreSQL's `qual_product`).
    fn restricted(
        &self,
        original: &Original<'a>,
        exclusions: &'a Expr<'a>,
    ) -> Result<&'a Stmt<'a>, SqlError> {
        let arena = self.arena;
        let rewritten = match original.statement {
            Stmt::Update(update) => Stmt::Update(Update {
                where_clause: query::and_where(update.where_clause, Some(exclusions), arena)?,
                ..*update
            }),
            Stmt::Delete(delete) => Stmt::Delete(Delete {
                where_clause: query::and_where(delete.where_clause, Some(exclusions), arena)?,
                ..*delete
            }),
            Stmt::Insert(insert) => {
                let (items, from, where_clause) = match original.inserted {
                    Some(Inserted::Row(row)) => (row, None, None),
                    Some(Inserted::Query {
                        items,
                        from,
                        where_clause,
                    }) => (items, from.copied(), where_clause),
                    None => unreachable!("an INSERT reads its rows"),
                };
                let items = arena
                    .alloc_slice_with(items.len(), |index| SelectItem::Expr {
                        expression: items[index],
                        alias: None,
                    })
                    .map_err(|_| arena_full())?;
                let where_clause = query::and_where(where_clause, Some(exclusions), arena)?;
                Stmt::Insert(Insert {
                    rows: &[],
                    select: Some(alloc(arena, query::rule_select(items, from, where_clause))?),
                    ..*insert
                })
            }
            _ => unreachable!("only INSERT, UPDATE and DELETE are rewritten"),
        };
        alloc(arena, rewritten)
    }

    /// An auto-updatable view's statement on its base relation
    /// (PostgreSQL's `rewriteTargetView`).
    fn view_base(&self, statement: &'a Stmt<'a>) -> Result<&'a Stmt<'a>, SqlError> {
        let arena = self.arena;
        let Some((name, _)) = rule_rewrite::statement_target(statement) else {
            unreachable!("a view rewrite reads a data-changing statement");
        };
        let Some((_, event)) = rule_rewrite::statement_target(statement) else {
            unreachable!("a view rewrite reads a data-changing statement");
        };
        let view = query::resolve_view_for_dml(
            self.storage,
            name,
            self.txid,
            arena,
            rule_rewrite::view_write(event),
        )?
        .expect("a view target resolves as a view");
        Ok(
            query::rewrite_view_dml(statement, name.name, &view, self.storage, self.txid, arena)?
                .statement,
        )
    }
}

/// `expression` with its unqualified `columns` named through `exposed`.
fn qualify_columns<'a>(
    expression: &'a Expr<'a>,
    columns: &[&str],
    exposed: &'a str,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    crate::sql::ast::rewrite_expression(expression, arena, &mut |node: &'a Expr<'a>| -> Result<
        Option<&'a Expr<'a>>,
        RewriteFailure,
    > {
        Ok(match node {
            Expr::Column {
                qualifier: None,
                name,
            } if columns.contains(name) => Some(&*arena.alloc(Expr::Column {
                qualifier: Some(exposed),
                name,
            })?),
            _ => None,
        })
    })
    .map_err(|RewriteFailure(error)| error)
}

/// The plan of an `INSERT ... SELECT`'s source, and whether PostgreSQL
/// pulls the query up into the `INSERT`'s, whose top node then runs its
/// InitPlans. PostgreSQL reads a query it cannot pull up as the `*SELECT*`
/// subquery, whose `Subquery Scan` it drops when the scan only passes the
/// subquery's columns on unchanged to every target column in order. The
/// node computing the `INSERT`'s target list outputs it.
pub(super) fn insert_source_plan<'a>(
    storage: &Storage,
    txid: u32,
    insert: &Insert<'_>,
    select: &Select<'_>,
    block: BlockId,
    arena: &'a Arena,
) -> Result<(Plan<'a>, bool), SqlError> {
    // Execution runs the source in its own block.
    let source = block.child(Segment::Source);
    if let Some(tree) = select.set_body {
        return set_source_plan(storage, txid, insert, select, tree, source, arena)
            .map(|plan| (plan, false));
    }
    let (mut plan, wrapper) = if pulled_up(storage, txid, select, arena)?
        // PostgreSQL's `is_simple_subquery` keeps a source whose select
        // list calls a volatile function as a subquery.
        && !select.items.iter().any(|item| {
            matches!(item, SelectItem::Expr { expression, .. }
                if query::expression_contains_volatile(expression, storage, txid, false))
        }) {
        match lone_derived(select) {
            Some((alias, body)) => {
                let passes = passes_columns(storage, txid, insert, select, Some(body), arena)?;
                (
                    plan_derived(
                        storage,
                        txid,
                        body,
                        None,
                        source.child(Segment::Derived(0)),
                        arena,
                    )?,
                    (!passes).then_some(alias),
                )
            }
            None => {
                let plan = plan_select(storage, txid, select, None, source, arena)?;
                // Its top node computes the `INSERT`'s target list.
                match pulled_target_width(storage, txid, insert, select, arena)? {
                    Some(width) => plan.nodes[0].width = width,
                    None => plan.nodes[0].unmodeled_costs = true,
                }
                let unwrapped = plan.count;
                let plan = derived_source_plan(storage, txid, insert, select, plan, arena)?;
                if plan.count != unwrapped {
                    return Ok((plan, true));
                }
                let root = plan.nodes[0];
                let mut entries = [""; 64];
                let mut constants = [None; 64];
                let count = output_entries_into(&root.output, &mut entries);
                if !root.output_unprintable
                    && count == Some(select.items.len())
                    && select
                        .items
                        .iter()
                        .all(|item| matches!(item, SelectItem::Expr { .. }))
                {
                    for (constant, item) in constants.iter_mut().zip(select.items) {
                        if let SelectItem::Expr { expression, .. } = item
                            && expression.is_constant(false)
                            && !expression.calls_routine()
                        {
                            *constant = Some(*expression);
                        }
                    }
                    let output = inserted_output(
                        storage,
                        txid,
                        insert,
                        &entries[..select.items.len()],
                        &constants[..select.items.len()],
                        arena,
                    )?;
                    if output.is_some() {
                        plan.nodes[0].set_output(output);
                    }
                }
                return Ok((plan, true));
            }
        }
    } else {
        let passes = passes_columns(storage, txid, insert, select, None, arena)?;
        (
            plan_derived(storage, txid, select, None, source, arena)?,
            (!passes).then_some("*SELECT*"),
        )
    };
    let Some(alias) = wrapper else {
        return Ok((plan, false));
    };
    // The scan reads the query's columns by name, as the query names them.
    let output = if select
        .items
        .iter()
        .all(|item| matches!(item, SelectItem::Expr { .. }))
        && select.items.len() <= 64
    {
        let mut texts = [StackStr::<200>::new(); 64];
        let reads_derived = alias != "*SELECT*";
        for (text, item) in texts.iter_mut().zip(select.items) {
            crate::sql::catalog::write_identifier(text, alias);
            let _ = core::fmt::Write::write_char(text, '.');
            let name = match item {
                // A derived table's column as the query reads it.
                SelectItem::Expr {
                    expression: Expr::Column { name, .. },
                    ..
                } if reads_derived => name,
                item => output_name(item),
            };
            crate::sql::catalog::write_identifier(text, name);
        }
        let mut entries = [""; 64];
        for (entry, text) in entries.iter_mut().zip(&texts) {
            *entry = text.as_str();
        }
        let count = select.items.len();
        inserted_output(storage, txid, insert, &entries[..count], &[], arena)?
    } else {
        None
    };
    plan = wrapped(plan, "Subquery Scan", alias, output, arena)?;
    Ok((plan, false))
}

/// `plan` under a node named `name` on `alias` that reads every row of
/// it unchanged but for its `output`.
fn wrapped<'a>(
    plan: Plan<'a>,
    name: &str,
    alias: &str,
    output: Option<super::targets::Output>,
    arena: &'a Arena,
) -> Result<Plan<'a>, SqlError> {
    let mut wrapped = Plan::new(arena, plan.count + 1)?;
    wrapped.methods = plan.methods;
    let root = plan.nodes[0];
    let mut node = PlanNode {
        name: StackStr::from_str(name),
        alias: StackStr::from_str(alias),
        rows: root.rows,
        width: root.width,
        startup_cost: root.startup_cost,
        total_cost: root.total_cost + root.rows * 0.01,
        object_requests: root.object_requests,
        cache_blocks: root.cache_blocks,
        unmodeled_costs: root.unmodeled_costs,
        passthrough: true,
        ..PlanNode::EMPTY
    };
    node.set_output(output);
    wrapped.push(node)?;
    for node in &plan.nodes[..plan.count] {
        wrapped.push(PlanNode {
            depth: node.depth.saturating_add(1),
            ..*node
        })?;
    }
    Ok(wrapped)
}

/// The `INSERT`'s target list over its source's `entries`, or None for a
/// target this does not describe.
fn inserted_output(
    storage: &Storage,
    txid: u32,
    insert: &Insert<'_>,
    entries: &[&str],
    constants: &[Option<&Expr<'_>>],
    arena: &Arena,
) -> Result<Option<super::targets::Output>, SqlError> {
    let Some(ResolvedRelation::Table(slot)) =
        storage.resolve_relation(insert.table.schema, insert.table.name, txid)
    else {
        return Ok(None);
    };
    let definition = storage.table_def(slot, txid);
    let lists = super::targets::RelationTargets::returning_scope(
        storage,
        txid,
        &definition,
        insert.alias.unwrap_or(insert.table.name),
        insert.returning,
        true,
        arena,
    )?;
    lists.inserted_from(insert.columns, entries, constants)
}

/// Splits `output` into `entries`; None when it holds more.
fn output_entries_into<'o>(
    output: &'o super::targets::Output,
    entries: &mut [&'o str],
) -> Option<usize> {
    let mut count = 0;
    for entry in super::output_entries(output.as_str()) {
        *entries.get_mut(count)? = entry;
        count += 1;
    }
    Some(count)
}

/// An `INSERT`'s set-operation source. PostgreSQL pulls a simple
/// `UNION ALL` up into the `INSERT` (see [`simple_union_all`]), whose
/// `Append` a `Result` projects onto the target; it reads any other as the
/// `*SELECT*` subquery, whose scan does. Neither stays where the target
/// list is the source's output as is.
fn set_source_plan<'a>(
    storage: &Storage,
    txid: u32,
    insert: &Insert<'_>,
    select: &Select<'_>,
    tree: &SetTree<'_>,
    source: BlockId,
    arena: &'a Arena,
) -> Result<Plan<'a>, SqlError> {
    let simple = simple_union_all(storage, txid, select, tree, arena)?;
    let plan = plan_derived(storage, txid, select, None, source, arena)?;
    let mut described = [crate::sql::types::ColDesc::new("", 0, 0); crate::sql::exec::MAX_PROJ];
    let count = query::describe_set_body(
        storage,
        tree,
        txid,
        &mut described,
        arena,
        None,
        crate::sql::exec::DescriptionTarget::Sql,
        None,
    )?;
    let mut positions = [0; 64];
    if count > positions.len() {
        return Ok(plan);
    }
    for (at, position) in positions.iter_mut().enumerate() {
        *position = at;
    }
    projected_source(
        storage,
        txid,
        insert,
        plan,
        &described[..count],
        &positions[..count],
        simple,
        "*SELECT*",
        arena,
    )
}

/// Whether PostgreSQL pulls `select`, whose set operation is `tree`, up
/// into an append relation (`is_simple_union_all`): a simple `UNION ALL`
/// (see [`super::simple_union_tree`]) without `ORDER BY`, `LIMIT`, locking
/// or `WITH`.
fn simple_union_all(
    storage: &Storage,
    txid: u32,
    select: &Select<'_>,
    tree: &SetTree<'_>,
    arena: &Arena,
) -> Result<bool, SqlError> {
    if !(select.order_by.is_empty()
        && select.limit.is_none()
        && select.offset.is_none()
        && select.with.is_empty()
        && select.locking.is_empty())
    {
        return Ok(false);
    }
    let types = query::set_tree_types(storage, tree, txid, arena, None)?;
    Ok(super::simple_union_tree(tree, &types))
}

/// A pulled-up `INSERT` source reading only a derived table, whose
/// `Subquery Scan` the source's plan dropped: PostgreSQL keeps the scan
/// (or, over a pulled-up `UNION ALL`, adds a `Result`) where the plan's
/// top node cannot project the `INSERT`'s target list.
fn derived_source_plan<'a>(
    storage: &Storage,
    txid: u32,
    insert: &Insert<'_>,
    select: &Select<'_>,
    plan: Plan<'a>,
    arena: &'a Arena,
) -> Result<Plan<'a>, SqlError> {
    let projects = |node: &PlanNode| {
        !(matches!(
            node.name.as_str(),
            "Append"
                | "Merge Append"
                | "Sort"
                | "Incremental Sort"
                | "Limit"
                | "Unique"
                | "Materialize"
                | "LockRows"
                | "Recursive Union"
                | "Memoize"
        ) || node.name.as_str().starts_with("HashSetOp ")
            || node.name.as_str().starts_with("SetOp "))
    };
    let Some(from) = select.from.as_ref() else {
        return Ok(plan);
    };
    let Some(body) = from.base.subquery else {
        return Ok(plan);
    };
    if projects(&plan.nodes[0])
        || !from.joins.is_empty()
        || select.where_clause.is_some()
        || from.base.col_alias.is_some()
    {
        return Ok(plan);
    }
    let alias = from.base.alias.unwrap_or("unnamed_subquery");
    let mut described = [crate::sql::types::ColDesc::new("", 0, 0); crate::sql::exec::MAX_PROJ];
    let body_copy = arena.alloc(*body).map_err(|_| arena_full())?;
    let count = query::describe_select(
        body_copy,
        storage,
        txid,
        arena,
        &mut described,
        crate::sql::exec::DescriptionTarget::Sql,
        None,
    )?;
    // The source's columns, as positions among the derived table's.
    let mut positions = [0; 64];
    let mut used = 0;
    for item in select.items {
        let range = match item {
            SelectItem::Wildcard(_) => 0..count,
            SelectItem::Expr {
                expression: Expr::Column { qualifier, name },
                ..
            } if qualifier.is_none_or(|qualifier| qualifier == alias) => {
                let Some(at) = described[..count]
                    .iter()
                    .position(|column| column.name == *name)
                else {
                    return Ok(plan);
                };
                at..at + 1
            }
            _ => return Ok(plan),
        };
        for at in range {
            let Some(slot) = positions.get_mut(used) else {
                return Ok(plan);
            };
            *slot = at;
            used += 1;
        }
    }
    let simple = match body.set_body {
        Some(tree) => simple_union_all(storage, txid, body, tree, arena)?,
        None => false,
    };
    projected_source(
        storage,
        txid,
        insert,
        plan,
        &described[..count],
        &positions[..used],
        simple,
        alias,
        arena,
    )
}

/// `plan`, an `INSERT` source whose output columns are `columns`, of which
/// the `INSERT` reads those at `positions`, under the node computing the
/// target list from them (`trivial_subqueryscan` removes a scan whose list
/// reads every column in order, each of its target column's type): a
/// `Result` reading a pulled-up `UNION ALL`'s `Append` when `pulled`, else
/// a `Subquery Scan` reading `alias`.
#[expect(clippy::too_many_arguments, reason = "the source's description")]
fn projected_source<'a>(
    storage: &Storage,
    txid: u32,
    insert: &Insert<'_>,
    plan: Plan<'a>,
    columns: &[crate::sql::types::ColDesc<'_>],
    positions: &[usize],
    pulled: bool,
    alias: &str,
    arena: &'a Arena,
) -> Result<Plan<'a>, SqlError> {
    let Some(ResolvedRelation::Table(slot)) =
        storage.resolve_relation(insert.table.schema, insert.table.name, txid)
    else {
        return Ok(plan);
    };
    let definition = storage.table_def(slot, txid);
    let targets = definition.columns();
    let trivial = definition.attributes.dropped() == 0
        && positions.len() == targets.len()
        && positions
            .iter()
            .enumerate()
            .all(|(at, position)| at == *position)
        && (insert.columns.is_empty()
            || insert
                .columns
                .iter()
                .zip(targets)
                .all(|(named, column)| *named == column.name.as_str()))
        && positions.iter().zip(targets).all(|(position, column)| {
            let output = &columns[*position];
            Some(output.type_oid) == storage.routine_type_oid(column.ctype, column.user_type, txid)
                && (column.type_mod < 0 || column.type_mod == output.type_mod)
        });
    if trivial {
        return Ok(plan);
    }
    let root = plan.nodes[0];
    let mut read = [""; 64];
    let read_count = output_entries_into(&root.output, &mut read);
    let mut names = [StackStr::<200>::new(); 64];
    let mut entries = [""; 64];
    let printable = if pulled {
        // The `Result` reads the `Append`'s output.
        match read_count.filter(|_| !root.output_unprintable) {
            Some(read_count) => {
                for (entry, position) in entries.iter_mut().zip(positions) {
                    match read[..read_count].get(*position) {
                        Some(read) => *entry = read,
                        None => return Ok(plan),
                    }
                }
                true
            }
            None => false,
        }
    } else {
        for (name, position) in names.iter_mut().zip(positions) {
            crate::sql::catalog::write_identifier(name, alias);
            let _ = core::fmt::Write::write_char(name, '.');
            crate::sql::catalog::write_identifier(name, columns[*position].name);
        }
        for (entry, name) in entries.iter_mut().zip(&names) {
            *entry = name.as_str();
        }
        true
    };
    let output = if printable {
        inserted_output(
            storage,
            txid,
            insert,
            &entries[..positions.len()],
            &[],
            arena,
        )?
    } else {
        None
    };
    if pulled {
        wrapped(plan, "Result", "", output, arena)
    } else {
        wrapped(plan, "Subquery Scan", alias, output, arena)
    }
}

/// The width of the target list a pulled-up `INSERT` source computes
/// (`expand_insert_targetlist`): each target column's value coerced to the
/// column's type, a source column of that type as wide as it is analyzed,
/// any other value its type's `get_typavgwidth`, an omitted column its
/// default of the column's type and a dropped one a NULL `integer`. `None`
/// when a value is coerced while the query runs, at a cost this does not
/// model.
fn pulled_target_width(
    storage: &Storage,
    txid: u32,
    insert: &Insert<'_>,
    select: &Select<'_>,
    arena: &Arena,
) -> Result<Option<u32>, SqlError> {
    let Some(ResolvedRelation::Table(slot)) =
        storage.resolve_relation(insert.table.schema, insert.table.name, txid)
    else {
        return Ok(None);
    };
    let definition = storage.table_def(slot, txid);
    let scope = match &select.from {
        Some(from) => Some(query::QueryScope::resolve_schema(
            storage, from, txid, arena, None,
        )?),
        None => None,
    };
    let infer = |expression: &Expr<'_>| match &scope {
        Some(scope) => crate::sql::exec::infer_type_res(
            expression,
            &query::CatalogScopeCols {
                scope,
                outer: None,
                storage,
                txid,
                arena,
            },
        ),
        None => crate::sql::exec::infer_type_res(
            expression,
            &crate::sql::exec::CatalogCols {
                remote_ctid: false,
                definition: None,
                alias: None,
                output_aliases: &[],
                storage,
                txid,
                arena,
            },
        ),
    };
    let mut width = 4.0 * definition.attributes.dropped() as f64;
    for (index, column) in definition.columns().iter().enumerate() {
        let target_width = query::index_paths::type_average_width(column.ctype, column.type_mod);
        let at = if insert.columns.is_empty() {
            Some(index)
        } else {
            insert
                .columns
                .iter()
                .position(|named| *named == column.name.as_str())
        };
        let Some(item) = at.and_then(|at| select.items.get(at)) else {
            width += target_width;
            continue;
        };
        let SelectItem::Expr { expression, .. } = item else {
            return Ok(None);
        };
        if expression.is_constant(false) && !expression.calls_routine() {
            width += target_width;
            continue;
        }
        let Ok((type_oid, _)) = infer(expression) else {
            return Ok(None);
        };
        if Some(type_oid) != storage.routine_type_oid(column.ctype, column.user_type, txid)
            || column.type_mod != -1
        {
            return Ok(None);
        }
        width += match (expression, &scope) {
            (Expr::Column { qualifier, name }, Some(scope)) => {
                match scope.find_column(*qualifier, name) {
                    Ok(query::ResolvedColumn::Table(table, source_column))
                        if scope.slots[table] != usize::MAX =>
                    {
                        f64::from(query::index_paths::column_width(
                            storage,
                            txid,
                            scope.slots[table],
                            source_column,
                        ))
                    }
                    _ => target_width,
                }
            }
            _ => target_width,
        };
    }
    Ok(Some(width as u32))
}

/// A pulled-up query that only reads one derived table's columns: its
/// alias and query.
fn lone_derived<'s>(select: &'s Select<'s>) -> Option<(&'s str, &'s Select<'s>)> {
    let from = select.from.as_ref()?;
    let body = from.base.subquery?;
    (from.joins.is_empty()
        && select.where_clause.is_none()
        && super::values_list(body).is_none()
        && select.items.iter().all(|item| {
            matches!(
                item,
                SelectItem::Expr {
                    expression: Expr::Column { .. },
                    ..
                }
            )
        }))
    .then(|| (from.base.alias.unwrap_or("unnamed_subquery"), body))
}

/// Whether the INSERT's target columns are exactly `source`'s output (or,
/// for `derived`, the derived table's output the query names in order),
/// each of the target column's own type: PostgreSQL's
/// `trivial_subqueryscan`.
fn passes_columns(
    storage: &Storage,
    txid: u32,
    insert: &Insert<'_>,
    select: &Select<'_>,
    derived: Option<&Select<'_>>,
    arena: &Arena,
) -> Result<bool, SqlError> {
    let Some(ResolvedRelation::Table(slot)) =
        storage.resolve_relation(insert.table.schema, insert.table.name, txid)
    else {
        return Ok(false);
    };
    let definition = storage.table_def(slot, txid);
    let columns = definition.columns();
    if !insert.columns.is_empty()
        && (insert.columns.len() != columns.len()
            || insert
                .columns
                .iter()
                .zip(columns)
                .any(|(written, column)| *written != column.name.as_str()))
    {
        return Ok(false);
    }
    let source = derived.unwrap_or(select);
    if source.set_body.is_some() {
        return Ok(false);
    }
    // Its FROM items read its own `WITH` queries through their queries.
    let source = if source.with.is_empty() {
        source
    } else {
        query::expand_ctes(source, storage, txid, arena)?
    };
    if let Some(derived) = derived {
        // The query names the derived table's columns in order.
        if select.items.len() != derived.items.len() {
            return Ok(false);
        }
        for (item, inner) in select.items.iter().zip(derived.items) {
            let (
                SelectItem::Expr {
                    expression: Expr::Column { name, .. },
                    ..
                },
                SelectItem::Expr { .. },
            ) = (item, inner)
            else {
                return Ok(false);
            };
            if *name != output_name(inner) {
                return Ok(false);
            }
        }
    }
    if source.items.len() != columns.len() {
        return Ok(false);
    }
    let scope = match &source.from {
        Some(from) => Some(query::QueryScope::resolve_schema(
            storage, from, txid, arena, None,
        )?),
        None => None,
    };
    for (item, column) in source.items.iter().zip(columns) {
        let SelectItem::Expr { expression, .. } = item else {
            return Ok(false);
        };
        // An untyped literal is converted on the way into the target.
        if matches!(expression, Expr::Str(_) | Expr::Null) || column.type_mod != -1 {
            return Ok(false);
        }
        let inferred = match &scope {
            Some(scope) => crate::sql::exec::infer_type_res(
                expression,
                &query::CatalogScopeCols {
                    scope,
                    outer: None,
                    storage,
                    txid,
                    arena,
                },
            ),
            None => crate::sql::exec::infer_type_res(
                expression,
                &crate::sql::exec::CatalogCols {
                    remote_ctid: false,
                    definition: None,
                    alias: None,
                    output_aliases: &[],
                    storage,
                    txid,
                    arena,
                },
            ),
        };
        let Ok((type_oid, _)) = inferred else {
            return Ok(false);
        };
        if Some(type_oid) != storage.routine_type_oid(column.ctype, column.user_type, txid) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// An UPDATE's FROM or a DELETE's USING items with the simple queries among
/// them (the views read) merged into the statement, as PostgreSQL's
/// `pull_up_subqueries` does for the joined relations.
pub(super) fn pull_up_sources<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Stmt<'a>,
    arena: &'a Arena,
) -> Result<&'a Stmt<'a>, SqlError> {
    let (from, where_clause) = match statement {
        Stmt::Update(update) => (update.from, update.where_clause),
        Stmt::Delete(delete) => (delete.using, delete.where_clause),
        _ => return Ok(statement),
    };
    let Some(from) = from else {
        return Ok(statement);
    };
    if core::iter::once(&from.base)
        .chain(from.joins.iter().map(|join| &join.table))
        .all(|table| table.subquery.is_none())
    {
        return Ok(statement);
    }
    let probe = alloc(arena, query::rule_select(&[], Some(*from), where_clause))?;
    let pulled = query::pull_up_subqueries(probe, storage, txid, arena, None)?;
    let Some(pulled_from) = pulled.from else {
        return Ok(statement);
    };
    let pulled_from = alloc(arena, pulled_from)?;
    alloc(
        arena,
        match statement {
            Stmt::Update(update) => Stmt::Update(Update {
                from: Some(pulled_from),
                where_clause: pulled.where_clause,
                ..*update
            }),
            Stmt::Delete(delete) => Stmt::Delete(Delete {
                using: Some(pulled_from),
                where_clause: pulled.where_clause,
                ..*delete
            }),
            _ => unreachable!("matched above"),
        },
    )
}
