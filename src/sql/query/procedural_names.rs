//! The `plpgsql.variable_conflict` rule for a statement a PL/pgSQL body runs.
//!
//! PostgreSQL's parse analysis asks PL/pgSQL about every column reference of
//! such a statement, at every query level. Under the default rule (`error`)
//! a name that is both a table column and a PL/pgSQL variable is reported as
//! ambiguous before any row is read; under `use_variable` the variable wins.
//! Execution here resolves names as rows arrive, so this pass walks the
//! statement once, in PostgreSQL's analysis order, against each level's FROM
//! schema. A level whose FROM clause does not resolve is left to the
//! statement's own analysis, which reports that error.
//!
//! Under `use_variable` each colliding reference is replaced by the
//! variable's current value as a typed constant, so aggregate inputs,
//! grouping keys and every other site that binds names to columns see the
//! variable. `use_column` matches execution's own precedence.
//!
//! A `WITH` query or a derived table in FROM runs apart from the row its
//! statement reads, so every variable it names is bound to its value here,
//! as PostgreSQL passes variables to the whole statement as parameters.

use crate::mem::arena::{Arena, ArenaFull};
use crate::sql::ast::{
    Cte, Delete, Expr, FromClause, Insert, Join, OnConflict, Returning, Select, SelectItem,
    SetTree, Stmt, TableRef, Update,
};
use crate::sql::eval::{ColumnLookup, SqlError};
use crate::sql::guc::VariableConflict;
use crate::storage::Storage;

use super::QueryScope;

/// One query level's FROM schema, linked to the level enclosing it.
struct Level<'s, 'a> {
    scope: Option<&'s QueryScope<'a>>,
    parent: Option<&'s Level<'s, 'a>>,
    /// A query level, whose FROM items a nested query's `name.*` may name;
    /// false only for the statement level outside any query.
    query: bool,
}

impl<'s, 'a> Level<'s, 'a> {
    /// The statement level, outside any FROM clause.
    const fn root() -> Self {
        Self {
            scope: None,
            parent: None,
            query: false,
        }
    }

    /// A query level reading `scope`, inside `parent`.
    const fn query(scope: Option<&'s QueryScope<'a>>, parent: Option<&'s Level<'s, 'a>>) -> Self {
        Self {
            scope,
            parent,
            query: true,
        }
    }

    fn has_column(&self, qualifier: Option<&str>, name: &str) -> bool {
        let mut level = Some(self);
        while let Some(current) = level {
            if current.scope.is_some_and(|scope| {
                crate::sql::error_position::preserving_pending(|| {
                    match scope.find_column(qualifier, name) {
                        Ok(_) => true,
                        Err(error) => {
                            error.sqlstate == crate::sql::eval::sqlstate::AMBIGUOUS_COLUMN
                        }
                    }
                })
            }) {
                return true;
            }
            level = current.parent;
        }
        false
    }

    /// Whether `name` is a FROM item of this level or an enclosing one.
    fn has_source(&self, name: &str) -> bool {
        let mut level = Some(self);
        while let Some(current) = level {
            if current
                .scope
                .is_some_and(|scope| scope.qualified_star_columns(name).is_ok())
            {
                return true;
            }
            level = current.parent;
        }
        false
    }
}

/// A failure while rebuilding: an SQL error or an exhausted statement arena.
struct Failure(SqlError);

impl From<SqlError> for Failure {
    fn from(error: SqlError) -> Self {
        Self(error)
    }
}

impl From<ArenaFull> for Failure {
    fn from(_: ArenaFull) -> Self {
        Self(super::arena_full())
    }
}

type Bound<T> = Result<T, Failure>;

/// Rebuilds statements in `'a`; storage, variables and each level's FROM
/// schema are only consulted, for the shorter `'s`.
struct Check<'a, 's> {
    storage: &'s Storage,
    txid: u32,
    arena: &'a Arena,
    variables: &'s dyn ColumnLookup<'a>,
    /// Inside a query that runs apart from the statement's row (a `WITH`
    /// query or a derived table): the earlier `WITH` queries its FROM items
    /// may name. `None` where the statement's row is in scope.
    detached: core::cell::Cell<Option<&'a [Cte<'a>]>>,
    /// Only resolves `name.*` of row and record variables, leaving every
    /// reference as written: the pass analysis runs on a statement before
    /// its execution binds the variables.
    wildcards_only: bool,
    pass: Pass,
    /// The probe met a nested query's `name.*`.
    nested_star: core::cell::Cell<bool>,
}

/// What a walk over a statement does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// Binds PL/pgSQL variables, and expands nested `name.*`.
    Procedural,
    /// Only finds whether a nested query has a `name.*` select item, without
    /// resolving any FROM schema.
    Probe,
    /// Only expands nested `name.*` select items naming an enclosing
    /// query's FROM item.
    OuterStars,
}

/// Applies `plpgsql.variable_conflict` to `statement`: reports the first
/// reference that names both a column and a variable whose rule is `error`
/// (PostgreSQL's ambiguity error), and returns the statement with each such
/// reference under `use_variable` replaced by the variable's value. An
/// unchanged statement is returned as given.
pub(crate) fn bind_statement<'a>(
    statement: &'a Stmt<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    variables: &dyn ColumnLookup<'a>,
) -> Result<&'a Stmt<'a>, SqlError> {
    Check {
        storage,
        txid,
        arena,
        variables,
        detached: core::cell::Cell::new(None),
        wildcards_only: false,
        pass: Pass::Procedural,
        nested_star: core::cell::Cell::new(false),
    }
    .statement(statement)
    .map_err(|Failure(error)| error)
}

/// [`bind_statement`] for a PL/pgSQL expression, whose only query levels
/// are the subqueries it contains.
pub(crate) fn bind_expression<'a>(
    expression: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    variables: &dyn ColumnLookup<'a>,
) -> Result<&'a Expr<'a>, SqlError> {
    Check {
        storage,
        txid,
        arena,
        variables,
        detached: core::cell::Cell::new(None),
        wildcards_only: false,
        pass: Pass::Procedural,
        nested_star: core::cell::Cell::new(false),
    }
    .expression(expression, &Level::root())
    .map_err(|Failure(error)| error)
}

/// Resolves each `name.*` of a PL/pgSQL row or record variable in
/// `statement` to a record expansion of the variable, at every query
/// level, for the analysis that runs before the statement executes.
pub(crate) fn bind_variable_wildcards<'a>(
    statement: &'a Stmt<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    variables: &dyn ColumnLookup<'a>,
) -> Result<&'a Stmt<'a>, SqlError> {
    Check {
        storage,
        txid,
        arena,
        variables,
        detached: core::cell::Cell::new(None),
        wildcards_only: true,
        pass: Pass::Procedural,
        nested_star: core::cell::Cell::new(false),
    }
    .statement(statement)
    .map_err(|Failure(error)| error)
}

/// [`bind_variable_wildcards`] for a PL/pgSQL expression.
pub(crate) fn bind_expression_wildcards<'a>(
    expression: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    variables: &dyn ColumnLookup<'a>,
) -> Result<&'a Expr<'a>, SqlError> {
    Check {
        storage,
        txid,
        arena,
        variables,
        detached: core::cell::Cell::new(None),
        wildcards_only: true,
        pass: Pass::Procedural,
        nested_star: core::cell::Cell::new(false),
    }
    .expression(expression, &Level::root())
    .map_err(|Failure(error)| error)
}

/// Expands each `name.*` select item of a nested query that names a FROM
/// item of an enclosing query, not one of its own, into that item's columns
/// as outer references, as PostgreSQL's parse analysis does. A statement
/// without such an item is returned as given, after a walk that resolves
/// nothing.
pub(crate) fn expand_outer_table_stars<'a>(
    statement: &'a Stmt<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a Stmt<'a>, SqlError> {
    outer_stars(storage, txid, arena, |check| check.statement(statement))
}

/// [`expand_outer_table_stars`] for a query.
pub(crate) fn expand_outer_query_stars<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a Select<'a>, SqlError> {
    outer_stars(storage, txid, arena, |check| {
        check.select(select, &Level::root())
    })
}

/// Runs `walk` as the probe, then, when it met a nested `name.*`, as the
/// expansion; the probe resolves and allocates nothing.
fn outer_stars<'a, T: Copy>(
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    walk: impl Fn(&Check<'a, '_>) -> Bound<T>,
) -> Result<T, SqlError> {
    let check = |pass| Check {
        storage,
        txid,
        arena,
        variables: &crate::sql::eval::NoColumns,
        detached: core::cell::Cell::new(None),
        wildcards_only: true,
        pass,
        nested_star: core::cell::Cell::new(false),
    };
    let probe = check(Pass::Probe);
    let unchanged = walk(&probe).map_err(|Failure(error)| error)?;
    if !probe.nested_star.get() {
        return Ok(unchanged);
    }
    walk(&check(Pass::OuterStars)).map_err(|Failure(error)| error)
}

/// [`keep`] for a query level, whose rebuilt copy keeps the original's
/// identity, by which errors find their position and `EXPLAIN ANALYZE`
/// counts its operators.
fn keep_select<'a>(
    original: &'a Select<'a>,
    mut rebuilt: Select<'a>,
    changed: bool,
    arena: &'a Arena,
) -> Bound<&'a Select<'a>> {
    if changed {
        rebuilt.instrument_origin = Some(original.instrument_identity());
    }
    keep(original, rebuilt, changed, arena)
}

/// The rebuilt value, or the original when nothing inside it changed.
fn keep<'a, T: Copy>(original: &'a T, rebuilt: T, changed: bool, arena: &'a Arena) -> Bound<&'a T> {
    Ok(if changed {
        arena.alloc(rebuilt)?
    } else {
        original
    })
}

impl<'a: 's, 's> Check<'a, 's> {
    /// A schema whose resolution fails is left to the statement's analysis;
    /// its error and any position it recorded are discarded here.
    fn quietly<T>(&self, resolve: impl FnOnce() -> Result<T, SqlError>) -> Option<T> {
        crate::sql::error_position::preserving_pending(|| resolve().ok())
    }

    /// A level's FROM schema, which the probe for nested `name.*` never
    /// resolves.
    fn resolved<T>(&self, resolve: impl FnOnce() -> Result<T, SqlError>) -> Option<T> {
        if self.pass == Pass::Probe {
            return None;
        }
        self.quietly(resolve)
    }

    fn statement(&self, statement: &'a Stmt<'a>) -> Bound<&'a Stmt<'a>> {
        Ok(match statement {
            Stmt::Select(select) => {
                let rebuilt = self.select(select, &Level::root())?;
                if core::ptr::eq(rebuilt, select) {
                    statement
                } else {
                    self.arena.alloc(Stmt::Select(*rebuilt))?
                }
            }
            Stmt::Insert(insert) => {
                let rebuilt = self.insert(insert)?;
                if core::ptr::eq(rebuilt, insert) {
                    statement
                } else {
                    self.arena.alloc(Stmt::Insert(*rebuilt))?
                }
            }
            Stmt::Update(update) => {
                let rebuilt = self.update(update)?;
                if core::ptr::eq(rebuilt, update) {
                    statement
                } else {
                    self.arena.alloc(Stmt::Update(*rebuilt))?
                }
            }
            Stmt::Delete(delete) => {
                let rebuilt = self.delete(delete)?;
                if core::ptr::eq(rebuilt, delete) {
                    statement
                } else {
                    self.arena.alloc(Stmt::Delete(*rebuilt))?
                }
            }
            Stmt::Merge(merge) => {
                let rebuilt = self.merge(merge)?;
                if core::ptr::eq(rebuilt, merge) {
                    statement
                } else {
                    self.arena.alloc(Stmt::Merge(*rebuilt))?
                }
            }
            Stmt::Explain {
                options,
                statement: explained,
            } => {
                let rebuilt = self.statement(explained)?;
                if core::ptr::eq(rebuilt, *explained) {
                    statement
                } else {
                    self.arena.alloc(Stmt::Explain {
                        options: *options,
                        statement: rebuilt,
                    })?
                }
            }
            Stmt::With {
                ctes,
                statement: main,
            } => {
                let mut changed = false;
                let rebuilt_ctes = self.ctes(ctes, &Level::root(), &mut changed)?;
                let rebuilt_main = self.statement(main)?;
                if !changed && core::ptr::eq(rebuilt_main, *main) {
                    statement
                } else {
                    self.arena.alloc(Stmt::With {
                        ctes: rebuilt_ctes,
                        statement: rebuilt_main,
                    })?
                }
            }
            _ => statement,
        })
    }

    fn insert(&self, insert: &'a Insert<'a>) -> Bound<&'a Insert<'a>> {
        let mut rebuilt = *insert;
        let mut changed = false;
        if let Some(select) = insert.select {
            rebuilt.select = Some(self.select(select, &Level::root())?);
            changed |= !core::ptr::eq(rebuilt.select.unwrap(), select);
        }
        let mut rows: Option<&'a mut [&'a [&'a Expr<'a>]]> = None;
        for (index, row) in insert.rows.iter().enumerate() {
            let expanded = self.expand_row_variables(row)?;
            changed |= !core::ptr::eq(expanded, *row);
            let values = self.expressions(expanded, &Level::root(), &mut changed)?;
            if !core::ptr::eq(values, *row) && rows.is_none() {
                rows = Some(self.arena.alloc_slice_copy(insert.rows)?);
            }
            if let Some(copy) = rows.as_deref_mut() {
                copy[index] = values;
            }
        }
        if let Some(copy) = rows {
            rebuilt.rows = copy;
        }
        let scope = self.dml_scope(insert.table, insert.alias, None);
        if scope.is_some() || self.pass == Pass::Probe {
            let target = Level::query(scope.as_ref(), None);
            if let Some(conflict) = insert.on_conflict {
                let mut conflict_changed = false;
                let update = conflict
                    .update
                    .map(|assignments| {
                        self.assignments(assignments, &target, &mut conflict_changed)
                    })
                    .transpose()?;
                let update_where =
                    self.optional(conflict.update_where, &target, &mut conflict_changed)?;
                if conflict_changed {
                    changed = true;
                    rebuilt.on_conflict = Some(OnConflict {
                        update,
                        update_where,
                        ..conflict
                    });
                }
            }
            rebuilt.returning = self.returning(insert.returning, &target, &mut changed)?;
        }
        keep(insert, rebuilt, changed, self.arena)
    }

    /// Expands each `r.*` of a VALUES row whose `r` is a row or record
    /// variable into its fields, as PostgreSQL expands a VALUES list.
    fn expand_row_variables(&self, row: &'a [&'a Expr<'a>]) -> Bound<&'a [&'a Expr<'a>]> {
        let variable = |expression: &Expr<'a>| match *expression {
            Expr::WholeRow(name) if self.variables.procedural_variable(None, name).is_some() => {
                Some(name)
            }
            _ => None,
        };
        if !row.iter().any(|expression| variable(expression).is_some()) {
            return Ok(row);
        }
        let catalog = super::storage_catalog(self.storage, self.arena, self.txid);
        let hooks = crate::sql::eval::EvalHooks {
            catalog: Some(&catalog),
            ..crate::sql::eval::NO_HOOKS
        };
        let mut expanded = crate::mem::arena::ArenaList::new(self.arena);
        for &expression in row {
            let Some(name) = variable(expression) else {
                expanded.push(expression)?;
                continue;
            };
            let base = &*self.arena.alloc(Expr::Column {
                qualifier: None,
                name,
            })?;
            let fields = match self.variables.lookup(None, name)? {
                crate::sql::types::Datum::Record(fields)
                | crate::sql::types::Datum::Composite { fields, .. } => fields,
                _ => {
                    let type_oid =
                        crate::sql::eval::expression_type_identity(base, self.variables, &hooks)?
                            .record_field_oid();
                    catalog_fields(&catalog, type_oid, name, self.arena)?
                }
            };
            for field in fields {
                expanded.push(&*self.arena.alloc(Expr::Column {
                    qualifier: Some(name),
                    name: field.name,
                })?)?;
            }
        }
        Ok(expanded.as_slice())
    }

    fn update(&self, update: &'a Update<'a>) -> Bound<&'a Update<'a>> {
        let scope = self.dml_scope(update.table, update.alias, update.from);
        if scope.is_none() && self.pass != Pass::Probe {
            return Ok(update);
        }
        let target = Level::query(scope.as_ref(), None);
        let mut rebuilt = *update;
        let mut changed = false;
        if let Some(from) = update.from {
            rebuilt.from = Some(self.relation_sources(from, &Level::root(), &mut changed)?);
        }
        rebuilt.assignments = self.assignments(update.assignments, &target, &mut changed)?;
        rebuilt.where_clause = self.optional(update.where_clause, &target, &mut changed)?;
        rebuilt.returning = self.returning(update.returning, &target, &mut changed)?;
        keep(update, rebuilt, changed, self.arena)
    }

    fn delete(&self, delete: &'a Delete<'a>) -> Bound<&'a Delete<'a>> {
        let scope = self.dml_scope(delete.table, delete.alias, delete.using);
        if scope.is_none() && self.pass != Pass::Probe {
            return Ok(delete);
        }
        let target = Level::query(scope.as_ref(), None);
        let mut rebuilt = *delete;
        let mut changed = false;
        if let Some(using) = delete.using {
            rebuilt.using = Some(self.relation_sources(using, &Level::root(), &mut changed)?);
        }
        rebuilt.where_clause = self.optional(delete.where_clause, &target, &mut changed)?;
        rebuilt.returning = self.returning(delete.returning, &target, &mut changed)?;
        keep(delete, rebuilt, changed, self.arena)
    }

    /// A `MERGE` as PostgreSQL's `transformMergeStmt` analyses it: the
    /// source, the join condition over target and source, each `WHEN`
    /// clause with the relations its kind can see (`NOT MATCHED [BY TARGET]`
    /// sees only the source, `NOT MATCHED BY SOURCE` only the target), and
    /// `RETURNING`.
    fn merge(
        &self,
        merge: &'a crate::sql::ast::Merge<'a>,
    ) -> Bound<&'a crate::sql::ast::Merge<'a>> {
        use crate::sql::ast::{MergeSourceAction, MergeTargetAction, MergeWhen};
        let mut changed = false;
        let source = self.table(merge.source, &Level::root(), &mut changed, None)?;
        let source_from: &'a FromClause<'a> = self.arena.alloc(FromClause {
            base: source,
            joins: &[],
        })?;
        let scopes = (
            self.dml_scope(merge.target, merge.target_alias, Some(source_from)),
            self.dml_scope(merge.target, merge.target_alias, None),
            self.resolved(|| {
                QueryScope::resolve_schema(
                    self.storage,
                    source_from,
                    self.txid,
                    self.arena,
                    Some(self.variables),
                )
            }),
        );
        if self.pass != Pass::Probe
            && (scopes.0.is_none() || scopes.1.is_none() || scopes.2.is_none())
        {
            return Ok(merge);
        }
        let (both, target_only, source_only) = (
            Level::query(scopes.0.as_ref(), None),
            Level::query(scopes.1.as_ref(), None),
            Level::query(scopes.2.as_ref(), None),
        );
        let mut rebuilt = *merge;
        rebuilt.source = source;
        rebuilt.on = self.expression(merge.on, &both)?;
        changed |= !core::ptr::eq(rebuilt.on, merge.on);
        let mut whens: Option<&'a mut [MergeWhen<'a>]> = None;
        for (index, when) in merge.whens.iter().enumerate() {
            let mut when_changed = false;
            let target_action = |action: MergeTargetAction<'a>,
                                 visible: &Level<'_, 's>,
                                 changed: &mut bool|
             -> Bound<MergeTargetAction<'a>> {
                Ok(match action {
                    MergeTargetAction::Update(assignments) => MergeTargetAction::Update(
                        self.assignments(assignments, visible, changed)?,
                    ),
                    other => other,
                })
            };
            let new = match *when {
                MergeWhen::Matched { cond, action } => MergeWhen::Matched {
                    cond: self.optional(cond, &both, &mut when_changed)?,
                    action: target_action(action, &both, &mut when_changed)?,
                },
                MergeWhen::NotMatchedBySource { cond, action } => MergeWhen::NotMatchedBySource {
                    cond: self.optional(cond, &target_only, &mut when_changed)?,
                    action: target_action(action, &target_only, &mut when_changed)?,
                },
                MergeWhen::NotMatchedByTarget { cond, action } => MergeWhen::NotMatchedByTarget {
                    cond: self.optional(cond, &source_only, &mut when_changed)?,
                    action: match action {
                        MergeSourceAction::Insert {
                            columns,
                            values,
                            default_values,
                            overriding,
                        } => MergeSourceAction::Insert {
                            columns,
                            values: self.expressions(values, &source_only, &mut when_changed)?,
                            default_values,
                            overriding,
                        },
                        MergeSourceAction::DoNothing => MergeSourceAction::DoNothing,
                    },
                },
            };
            if when_changed {
                let copy = match whens.as_deref_mut() {
                    Some(copy) => copy,
                    None => whens.insert(self.arena.alloc_slice_copy(merge.whens)?),
                };
                copy[index] = new;
                changed = true;
            }
        }
        if let Some(copy) = whens {
            rebuilt.whens = copy;
        }
        rebuilt.returning = self.returning(merge.returning, &both, &mut changed)?;
        keep(merge, rebuilt, changed, self.arena)
    }

    fn dml_scope(
        &self,
        target: crate::sql::ast::QualName<'a>,
        alias: Option<&'a str>,
        extra: Option<&'a FromClause<'a>>,
    ) -> Option<QueryScope<'s>> {
        self.resolved(|| {
            super::dependencies::dml_dependency_scope(
                self.storage,
                target,
                alias,
                extra,
                self.txid,
                self.arena,
                Some(self.variables),
            )
        })
    }

    /// The replacement for a reference: PostgreSQL's ambiguity error under
    /// `error`, the variable's value under `use_variable`.
    fn reference(
        &self,
        reference: &'a Expr<'a>,
        qualifier: Option<&'a str>,
        name: &'a str,
        level: &Level<'_, 's>,
    ) -> Bound<Option<&'a Expr<'a>>> {
        if self.wildcards_only {
            return Ok(None);
        }
        match self.variables.procedural_variable(qualifier, name) {
            Some(VariableConflict::Error) if level.has_column(qualifier, name) => Err(Failure(
                crate::sql::eval::ambiguous_procedural_reference(qualifier, name),
            )),
            Some(VariableConflict::UseVariable) if level.has_column(qualifier, name) => {
                self.variable_value(reference, qualifier, name).map(Some)
            }
            // A record variable stays a reference: its fields are typed by
            // the enclosing row the query reads, which a constant loses.
            Some(_)
                if self.detached.get().is_some()
                    && !level.has_column(qualifier, name)
                    && !matches!(
                        self.variables.col_type(qualifier, name),
                        Some(
                            crate::sql::types::ColType::Record
                                | crate::sql::types::ColType::Composite(_)
                        )
                    ) =>
            {
                self.variable_value(reference, qualifier, name).map(Some)
            }
            // A trigger's `NEW` and `OLD` rows are variables too.
            None if self.detached.get().is_some()
                && matches!(qualifier, Some("new" | "old"))
                && self.variables.col_type(qualifier, name).is_some()
                && !level.has_column(qualifier, name) =>
            {
                self.variable_value(reference, qualifier, name).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// The variable's current value as a constant of its declared type,
    /// typmod and collation; the reference stays its source.
    fn variable_value(
        &self,
        reference: &'a Expr<'a>,
        qualifier: Option<&'a str>,
        name: &'a str,
    ) -> Bound<&'a Expr<'a>> {
        let value = self.variables.lookup(qualifier, name)?;
        let catalog = super::storage_catalog(self.storage, self.arena, self.txid);
        let hooks = crate::sql::eval::EvalHooks {
            catalog: Some(&catalog),
            ..crate::sql::eval::NO_HOOKS
        };
        let type_oid =
            crate::sql::eval::expression_type_identity(reference, self.variables, &hooks)?
                .record_field_oid();
        let collation = self.variables.collation(qualifier, name);
        Ok(self.arena.alloc(Expr::BoundLiteral {
            value: crate::sql::ast::BoundLiteralValue::CachedDefault(
                crate::sql::exec::encode_projected_pub(&[value], self.arena)?,
            ),
            type_oid,
            type_mod: self.variables.column_type_mod(qualifier, name),
            collation: (collation != crate::sql::ast::Collation::None).then_some(collation),
            source: reference,
        })?)
    }

    fn expression(&self, expression: &'a Expr<'a>, level: &Level<'_, 's>) -> Bound<&'a Expr<'a>> {
        crate::sql::ast::rewrite_expression(expression, self.arena, &mut |node| match node {
            Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::ArraySubquery(_)
            | Expr::RowSubquery { .. }
            | Expr::InSubquery { .. }
            | Expr::QuantifiedSubquery { .. } => self.subquery_node(node, level),
            _ if self.pass != Pass::Procedural => Ok(None),
            Expr::Column { qualifier, name } => self.reference(node, *qualifier, name, level),
            Expr::Field {
                base:
                    Expr::Column {
                        qualifier: None,
                        name,
                    },
                field,
            } if !level.has_column(None, name)
                && anonymous_record_variable(self.variables, name) =>
            {
                // A `.*` outside a target list or `ROW(...)` expands nothing.
                Err(Failure(crate::sql::error_position::expression_error(
                    if *field == "*" {
                        crate::sql_err!(
                            crate::sql::eval::sqlstate::FEATURE_NOT_SUPPORTED,
                            "row expansion via \"*\" is not supported here"
                        )
                    } else {
                        crate::sql::exec::could_not_identify(field)
                    },
                    node,
                )))
            }
            // `ROW(...)` expands a `.*` argument's fields, which needs the
            // record's type.
            Expr::Call {
                kind: crate::sql::ast::CallKind::SqlSyntax,
                name: row,
                args,
                ..
            } if row.eq_ignore_ascii_case("row")
                && args.iter().any(|argument| {
                    matches!(argument, Expr::Field {
                        base: Expr::Column { qualifier: None, name },
                        field: "*",
                    } if !level.has_column(None, name)
                        && unregistered_record_variable(self.variables, name))
                }) =>
            {
                Err(Failure(record_type_not_registered()))
            }
            // `ROW(name.*)` expands a row variable's fields.
            Expr::Call {
                kind: crate::sql::ast::CallKind::SqlSyntax,
                name: row,
                args,
                ..
            } if row.eq_ignore_ascii_case("row")
                && args.iter().any(
                    |argument| matches!(argument, Expr::WholeRow(name) if !level.has_source(name)),
                ) =>
            {
                let copy = self.arena.alloc_slice_copy(args)?;
                let mut changed = false;
                for argument in copy.iter_mut() {
                    let new = match *argument {
                        Expr::WholeRow(name) => match self.row_variable_star(name, level)? {
                            Some(variable) => self.arena.alloc(Expr::Field {
                                base: variable,
                                field: "*",
                            })?,
                            None => *argument,
                        },
                        other => self.expression(other, level)?,
                    };
                    changed |= !core::ptr::eq(new, *argument);
                    *argument = new;
                }
                if !changed {
                    return Ok(None);
                }
                let mut call = *node;
                if let Expr::Call { args, .. } = &mut call {
                    *args = copy;
                }
                Ok(Some(&*self.arena.alloc(call)?))
            }
            // `name.*` of a row variable elsewhere is its whole value.
            Expr::WholeRow(name) => self.row_variable_star(name, level),
            _ => Ok(None),
        })
    }

    /// A subquery expression, its query walked as a level inside `level`.
    fn subquery_node(
        &self,
        node: &'a Expr<'a>,
        level: &Level<'_, 's>,
    ) -> Bound<Option<&'a Expr<'a>>> {
        match node {
            Expr::Subquery(select) => self.subquery(select, level, Expr::Subquery),
            Expr::Exists(select) => self.subquery(select, level, Expr::Exists),
            Expr::ArraySubquery(select) => self.subquery(select, level, Expr::ArraySubquery),
            Expr::RowSubquery { select, arity } => {
                let arity = *arity;
                self.subquery(select, level, |select| Expr::RowSubquery { select, arity })
            }
            Expr::InSubquery {
                operand,
                select,
                negated,
            } => {
                let new_operand = self.expression(operand, level)?;
                let new_select = self.select(select, level)?;
                Ok(
                    (!core::ptr::eq(new_operand, *operand) || !core::ptr::eq(new_select, *select))
                        .then(|| {
                            self.arena.alloc(Expr::InSubquery {
                                operand: new_operand,
                                select: new_select,
                                negated: *negated,
                            })
                        })
                        .transpose()?
                        .map(|node| &*node),
                )
            }
            Expr::QuantifiedSubquery {
                operand,
                operator,
                select,
                all,
            } => {
                let new_operand = self.expression(operand, level)?;
                let new_select = self.select(select, level)?;
                Ok(
                    (!core::ptr::eq(new_operand, *operand) || !core::ptr::eq(new_select, *select))
                        .then(|| {
                            self.arena.alloc(Expr::QuantifiedSubquery {
                                operand: new_operand,
                                operator: *operator,
                                select: new_select,
                                all: *all,
                            })
                        })
                        .transpose()?
                        .map(|node| &*node),
                )
            }
            _ => Ok(None),
        }
    }

    fn subquery(
        &self,
        select: &'a Select<'a>,
        level: &Level<'_, 's>,
        node: impl FnOnce(&'a Select<'a>) -> Expr<'a>,
    ) -> Bound<Option<&'a Expr<'a>>> {
        let rebuilt = self.select(select, level)?;
        if core::ptr::eq(rebuilt, select) {
            return Ok(None);
        }
        Ok(Some(self.arena.alloc(node(rebuilt))?))
    }

    fn expressions(
        &self,
        expressions: &'a [&'a Expr<'a>],
        level: &Level<'_, 's>,
        changed: &mut bool,
    ) -> Bound<&'a [&'a Expr<'a>]> {
        crate::sql::ast::rewrite_expressions(
            expressions,
            self.arena,
            &mut |node| {
                let rebuilt = self.expression(node, level)?;
                Ok((!core::ptr::eq(rebuilt, node)).then_some(rebuilt))
            },
            changed,
        )
    }

    fn optional(
        &self,
        expression: Option<&'a Expr<'a>>,
        level: &Level<'_, 's>,
        changed: &mut bool,
    ) -> Bound<Option<&'a Expr<'a>>> {
        let Some(expression) = expression else {
            return Ok(None);
        };
        let rebuilt = self.expression(expression, level)?;
        *changed |= !core::ptr::eq(rebuilt, expression);
        Ok(Some(rebuilt))
    }

    fn assignments(
        &self,
        assignments: &'a [(&'a str, &'a Expr<'a>)],
        level: &Level<'_, 's>,
        changed: &mut bool,
    ) -> Bound<&'a [(&'a str, &'a Expr<'a>)]> {
        let mut rebuilt: Option<&'a mut [(&'a str, &'a Expr<'a>)]> = None;
        for (index, (_, value)) in assignments.iter().enumerate() {
            let new = self.expression(value, level)?;
            if !core::ptr::eq(new, *value) && rebuilt.is_none() {
                rebuilt = Some(self.arena.alloc_slice_copy(assignments)?);
            }
            if let Some(copy) = rebuilt.as_deref_mut() {
                copy[index].1 = new;
            }
        }
        Ok(match rebuilt {
            Some(copy) => {
                *changed = true;
                copy
            }
            None => assignments,
        })
    }

    fn items(
        &self,
        items: &'a [SelectItem<'a>],
        level: &Level<'_, 's>,
        changed: &mut bool,
    ) -> Bound<&'a [SelectItem<'a>]> {
        if let Some(expanded) = self.outer_stars(items, level)? {
            *changed = true;
            return self.items(expanded, level, changed);
        }
        let mut rebuilt: Option<&'a mut [SelectItem<'a>]> = None;
        for (index, item) in items.iter().enumerate() {
            let new = match item {
                SelectItem::Expr { expression, alias } => {
                    let new = self.expression(expression, level)?;
                    (!core::ptr::eq(new, *expression)).then_some(SelectItem::Expr {
                        expression: new,
                        alias: *alias,
                    })
                }
                SelectItem::RecordStar(expression) => self
                    .record_star(expression, level)?
                    .map(SelectItem::RecordStar),
                SelectItem::TableWildcard(name) => match self.row_variable_star(name, level)? {
                    Some(expression) => Some(SelectItem::RecordStar(
                        self.record_star(expression, level)?.unwrap_or(expression),
                    )),
                    None => None,
                },
                SelectItem::Wildcard(_) => None,
            };
            if let Some(new) = new {
                let copy = match rebuilt.as_deref_mut() {
                    Some(copy) => copy,
                    None => rebuilt.insert(self.arena.alloc_slice_copy(items)?),
                };
                copy[index] = new;
            }
        }
        Ok(match rebuilt {
            Some(copy) => {
                *changed = true;
                copy
            }
            None => items,
        })
    }

    /// `items` with each `name.*` that names no FROM item of `level` but one
    /// of an enclosing query replaced by that item's columns, qualified by
    /// `name`; `None` when there is none. The probe only notes such an item.
    fn outer_stars(
        &self,
        items: &'a [SelectItem<'a>],
        level: &Level<'_, 's>,
    ) -> Bound<Option<&'a [SelectItem<'a>]>> {
        let Some(enclosing) = level.parent.filter(|parent| parent.query) else {
            return Ok(None);
        };
        if !items
            .iter()
            .any(|item| matches!(item, SelectItem::TableWildcard(_)))
        {
            return Ok(None);
        }
        if self.pass == Pass::Probe {
            self.nested_star.set(true);
            return Ok(None);
        }
        let names = |scope: &QueryScope<'_>, name: &str| {
            self.quietly(|| scope.qualified_star_columns(name))
        };
        let mut expanded: Option<crate::mem::arena::ArenaList<'a, SelectItem<'a>>> = None;
        for (index, item) in items.iter().enumerate() {
            let source = match item {
                SelectItem::TableWildcard(name)
                    if level.scope.is_none_or(|scope| names(scope, name).is_none())
                        && self.variables.whole_row_type(name).is_none() =>
                {
                    let mut current = Some(enclosing);
                    let mut found = None;
                    while let Some(candidate) = current {
                        if let Some(scope) = candidate.scope
                            && let Some(width) = names(scope, name)
                        {
                            found = Some((scope, *name, width));
                            break;
                        }
                        current = candidate.parent;
                    }
                    found
                }
                _ => None,
            };
            let Some((scope, name, width)) = source else {
                if let Some(list) = expanded.as_mut() {
                    list.push(*item)?;
                }
                continue;
            };
            let list = match expanded.as_mut() {
                Some(list) => list,
                None => {
                    let mut list = crate::mem::arena::ArenaList::new(self.arena);
                    for earlier in &items[..index] {
                        list.push(*earlier)?;
                    }
                    expanded.insert(list)
                }
            };
            for column in 0..width {
                let entry = scope.qualified_star_entry(name, column).map_err(Failure)?;
                let column = self.arena.alloc_str(scope.output_name(entry))?;
                list.push(SelectItem::Expr {
                    expression: self.arena.alloc(Expr::Column {
                        qualifier: Some(name),
                        name: column,
                    })?,
                    alias: None,
                })?;
            }
        }
        Ok(expanded.map(|list| list.as_slice()))
    }

    /// The rebuilt `(expression).*` select item, or `None` when unchanged.
    fn record_star(
        &self,
        expression: &'a Expr<'a>,
        level: &Level<'_, 's>,
    ) -> Bound<Option<&'a Expr<'a>>> {
        // Expanding a record variable's fields needs its type, which an
        // anonymous record does not register.
        if let Expr::Column {
            qualifier: None,
            name,
        } = expression
            && !level.has_column(None, name)
            && unregistered_record_variable(self.variables, name)
        {
            return Err(Failure(record_type_not_registered()));
        }
        let new = self.expression(expression, level)?;
        Ok((!core::ptr::eq(new, expression)).then_some(new))
    }

    /// `name.*` naming a PL/pgSQL row or record variable rather than a FROM
    /// item: the variable as the base of a record expansion, as PL/pgSQL's
    /// column reference hook resolves it. A name that is both is ambiguous
    /// under `error`, the variable under `use_variable` and the FROM item
    /// under `use_column`.
    fn row_variable_star(
        &self,
        name: &'a str,
        level: &Level<'_, 's>,
    ) -> Bound<Option<&'a Expr<'a>>> {
        let conflict = self.variables.procedural_variable(None, name);
        let row = match conflict {
            Some(_) => matches!(
                self.variables.col_type(None, name),
                Some(crate::sql::types::ColType::Record | crate::sql::types::ColType::Composite(_))
            ),
            // A trigger's `NEW` and `OLD` rows are row variables too.
            None => self.variables.whole_row_type(name).is_some(),
        };
        if !row {
            return Ok(None);
        }
        if level.has_source(name) {
            match conflict.unwrap_or(VariableConflict::UseColumn) {
                VariableConflict::Error => {
                    crate::sql::eval::stash_diagnostic(
                        Some(crate::sql::eval::DiagnosticText::copy(
                            "It could refer to either a PL/pgSQL variable or a table column.",
                        )),
                        None,
                    );
                    return Err(Failure(crate::sql::error_position::at_reference(
                        crate::sql_err!(
                            crate::sql::eval::sqlstate::AMBIGUOUS_COLUMN,
                            "column reference \"{}.*\" is ambiguous",
                            name
                        ),
                        name,
                    )));
                }
                VariableConflict::UseColumn => return Ok(None),
                VariableConflict::UseVariable => {}
            }
        }
        Ok(Some(self.arena.alloc(Expr::Column {
            qualifier: None,
            name,
        })?))
    }

    fn returning(
        &self,
        returning: Returning<'a>,
        level: &Level<'_, 's>,
        changed: &mut bool,
    ) -> Bound<Returning<'a>> {
        Ok(Returning {
            items: self.items(returning.items, level, changed)?,
            ..returning
        })
    }

    fn ctes(
        &self,
        ctes: &'a [Cte<'a>],
        parent: &Level<'_, 's>,
        changed: &mut bool,
    ) -> Bound<&'a [Cte<'a>]> {
        let mut rebuilt: Option<&'a mut [Cte<'a>]> = None;
        let outer = self.detached.get();
        for (index, cte) in ctes.iter().enumerate() {
            self.detached.set(Some(&ctes[..index]));
            let new = match cte.dml {
                Some(statement) => {
                    let new = self.statement(statement)?;
                    (!core::ptr::eq(new, statement)).then_some(Cte {
                        dml: Some(new),
                        ..*cte
                    })
                }
                None => {
                    let new = self.select(cte.query, parent)?;
                    (!core::ptr::eq(new, cte.query)).then_some(Cte { query: new, ..*cte })
                }
            };
            if let Some(new) = new {
                let copy = match rebuilt.as_deref_mut() {
                    Some(copy) => copy,
                    None => rebuilt.insert(self.arena.alloc_slice_copy(ctes)?),
                };
                copy[index] = new;
            }
        }
        self.detached.set(outer);
        Ok(match rebuilt {
            Some(copy) => {
                *changed = true;
                copy
            }
            None => ctes,
        })
    }

    fn set_tree(&self, tree: &'a SetTree<'a>, parent: &Level<'_, 's>) -> Bound<&'a SetTree<'a>> {
        match tree {
            SetTree::Select(select) => {
                let new = self.select(select, parent)?;
                if core::ptr::eq(new, *select) {
                    return Ok(tree);
                }
                Ok(self.arena.alloc(SetTree::Select(new))?)
            }
            SetTree::Op {
                syntax,
                operator,
                all,
                left,
                right,
            } => {
                let new_left = self.set_tree(left, parent)?;
                let new_right = self.set_tree(right, parent)?;
                if core::ptr::eq(new_left, *left) && core::ptr::eq(new_right, *right) {
                    return Ok(tree);
                }
                Ok(self.arena.alloc(SetTree::Op {
                    syntax: *syntax,
                    operator: *operator,
                    all: *all,
                    left: new_left,
                    right: new_right,
                })?)
            }
        }
    }

    /// A FROM item's subquery and function arguments. `preceding` is the
    /// query whose FROM items before this one a `LATERAL` subquery reads.
    fn table(
        &self,
        table: TableRef<'a>,
        parent: &Level<'_, 's>,
        changed: &mut bool,
        preceding: Option<&'a Select<'a>>,
    ) -> Bound<TableRef<'a>> {
        let mut rebuilt = table;
        if let Some(subquery) = table.subquery {
            // A LATERAL subquery may name the FROM items before it. Variable
            // binding does not resolve them, and keeps reading the row; the
            // outer-star passes read them as a level enclosing the subquery.
            let outer = self.detached.get();
            if !table.lateral {
                self.detached.set(Some(outer.unwrap_or(&[])));
            }
            let preceding = (table.lateral && self.pass != Pass::Procedural)
                .then(|| preceding.and_then(|owner| self.level_scope(owner)));
            let beside = preceding
                .as_ref()
                .map(|scope| Level::query(scope.as_ref(), Some(parent)));
            let new = self.select(subquery, beside.as_ref().unwrap_or(parent));
            self.detached.set(outer);
            let new = new?;
            *changed |= !core::ptr::eq(new, subquery);
            rebuilt.subquery = Some(new);
        }
        if let Some(arguments) = table.func_args {
            rebuilt.func_args = Some(self.expressions(arguments, parent, changed)?);
        }
        Ok(rebuilt)
    }

    /// The subqueries and function arguments of FROM items, which see only
    /// the enclosing levels.
    fn relation_sources(
        &self,
        from: &'a FromClause<'a>,
        parent: &Level<'_, 's>,
        changed: &mut bool,
    ) -> Bound<&'a FromClause<'a>> {
        let mut from_changed = false;
        let rebuilt = self.join_sources(*from, parent, &mut from_changed, None)?;
        *changed |= from_changed;
        keep(from, rebuilt, from_changed, self.arena)
    }

    /// The FROM items of `owner`, when they belong to a query level whose
    /// `LATERAL` subqueries may read the items before them.
    fn join_sources(
        &self,
        from: FromClause<'a>,
        parent: &Level<'_, 's>,
        changed: &mut bool,
        owner: Option<&'a Select<'a>>,
    ) -> Bound<FromClause<'a>> {
        let base = self.table(from.base, parent, changed, None)?;
        let mut joins: Option<&'a mut [Join<'a>]> = None;
        for (index, join) in from.joins.iter().enumerate() {
            let mut join_changed = false;
            let preceding = match owner {
                Some(owner) if join.table.lateral && self.pass == Pass::OuterStars => {
                    Some(&*self.arena.alloc(Select {
                        from: Some(FromClause {
                            base: from.base,
                            joins: &from.joins[..index],
                        }),
                        ..*owner
                    })?)
                }
                _ => None,
            };
            let table = self.table(join.table, parent, &mut join_changed, preceding)?;
            if join_changed {
                let copy = match joins.as_deref_mut() {
                    Some(copy) => copy,
                    None => joins.insert(self.arena.alloc_slice_copy(from.joins)?),
                };
                copy[index].table = table;
                *changed = true;
            }
        }
        Ok(FromClause {
            base,
            joins: match joins {
                Some(copy) => copy,
                None => from.joins,
            },
        })
    }

    /// The FROM schema of `select`, or `None` when it does not resolve (the
    /// statement's own analysis reports that) or the pass is the probe.
    fn level_scope(&self, select: &'a Select<'a>) -> Option<QueryScope<'s>> {
        self.resolved(|| {
            let select = match self.detached.get() {
                Some(earlier) if !earlier.is_empty() => {
                    // The earlier queries of the enclosing clause
                    // resolve this level's FROM items.
                    let mut with = crate::mem::arena::ArenaList::new(self.arena);
                    for cte in earlier.iter().chain(select.with) {
                        with.push(*cte).map_err(|_| super::arena_full())?;
                    }
                    &*self
                        .arena
                        .alloc(Select {
                            with: with.as_slice(),
                            ..*select
                        })
                        .map_err(|_| super::arena_full())?
                }
                _ => select,
            };
            let select = super::cte::expand_ctes_in(
                select,
                self.storage,
                self.txid,
                Some(self.variables),
                self.arena,
            )?;
            let from = select.from.as_ref().expect("expansion keeps FROM");
            let from = super::cte::expand_from_schema(from, self.storage, self.txid, self.arena)?;
            QueryScope::resolve_schema(
                self.storage,
                from,
                self.txid,
                self.arena,
                Some(self.variables),
            )
        })
    }

    /// One query level, in PostgreSQL's analysis order: WITH, FROM, the
    /// output list, WHERE, HAVING, ORDER BY, GROUP BY, DISTINCT ON, LIMIT
    /// and OFFSET.
    fn select(&self, select: &'a Select<'a>, parent: &Level<'_, 's>) -> Bound<&'a Select<'a>> {
        let mut rebuilt = *select;
        let mut changed = false;
        rebuilt.with = self.ctes(select.with, parent, &mut changed)?;
        if let Some(body) = select.set_body {
            // A set operation's ORDER BY names its output columns.
            let new = self.set_tree(body, parent)?;
            changed |= !core::ptr::eq(new, body);
            rebuilt.set_body = Some(new);
            return keep_select(select, rebuilt, changed, self.arena);
        }
        let scope = match &select.from {
            Some(from) => {
                rebuilt.from =
                    Some(self.join_sources(*from, parent, &mut changed, Some(select))?);
                // The level's FROM schema is that of its rebuilt items, whose
                // derived tables may expand variables.
                let select: &'a Select<'a> = if changed {
                    self.arena.alloc(Select {
                        from: rebuilt.from,
                        ..*select
                    })?
                } else {
                    select
                };
                let expanded = self.level_scope(select);
                match expanded {
                    Some(scope) => Some(scope),
                    None if self.pass == Pass::Probe => None,
                    // The statement's own analysis reports this level.
                    None => return keep_select(select, rebuilt, changed, self.arena),
                }
            }
            None => None,
        };
        let level = Level::query(scope.as_ref(), Some(parent));
        if let Some(from) = rebuilt.from {
            let mut joins: Option<&'a mut [Join<'a>]> = None;
            for (index, join) in from.joins.iter().enumerate() {
                let Some(on) = join.on else {
                    continue;
                };
                let new = self.expression(on, &level)?;
                if !core::ptr::eq(new, on) {
                    let copy = match joins.as_deref_mut() {
                        Some(copy) => copy,
                        None => joins.insert(self.arena.alloc_slice_copy(from.joins)?),
                    };
                    copy[index].on = Some(new);
                }
            }
            if let Some(copy) = joins {
                changed = true;
                rebuilt.from = Some(FromClause {
                    joins: copy,
                    ..from
                });
            }
        }
        rebuilt.items = self.items(select.items, &level, &mut changed)?;
        rebuilt.where_clause = self.optional(select.where_clause, &level, &mut changed)?;
        rebuilt.having = self.optional(select.having, &level, &mut changed)?;
        let mut order: Option<&'a mut [crate::sql::ast::OrderBy<'a>]> = None;
        for (index, key) in select.order_by.iter().enumerate() {
            // A bare name that is an output column sorts by that column.
            if let Expr::Column {
                qualifier: None,
                name,
            } = key.expression
                && select.items.iter().any(|item| {
                    matches!(item, SelectItem::Expr { alias: Some(alias), .. } if alias == name)
                })
            {
                continue;
            }
            let new = self.expression(key.expression, &level)?;
            if !core::ptr::eq(new, key.expression) {
                let copy = match order.as_deref_mut() {
                    Some(copy) => copy,
                    None => order.insert(self.arena.alloc_slice_copy(select.order_by)?),
                };
                copy[index].expression = new;
            }
        }
        if let Some(copy) = order {
            changed = true;
            rebuilt.order_by = copy;
        }
        rebuilt.group_by = self.expressions(select.group_by, &level, &mut changed)?;
        rebuilt.distinct_on = self.expressions(select.distinct_on, &level, &mut changed)?;
        rebuilt.limit = self.optional(select.limit, &level, &mut changed)?;
        rebuilt.offset = self.optional(select.offset, &level, &mut changed)?;
        keep_select(select, rebuilt, changed, self.arena)
    }
}

/// Whether `name` is a `record` variable holding an anonymous record
/// (`ROW(...)`, a `SELECT ... INTO`): PL/pgSQL passes it to a query as a
/// parameter of type `record`, whose fields parse analysis cannot name, so
/// `(name).field` fails there. A variable holding a named composite value
/// passes that type.
pub(crate) fn anonymous_record_variable<'a>(variables: &dyn ColumnLookup<'a>, name: &str) -> bool {
    variables.procedural_variable(None, name).is_some()
        && variables.col_type(None, name) == Some(crate::sql::types::ColType::Record)
        && matches!(
            variables.lookup(None, name),
            Ok(crate::sql::types::Datum::Record(_))
        )
}

/// Whether `name` is a `record` variable without a named composite value:
/// one holding an anonymous record or none. PL/pgSQL passes it to a query
/// as a parameter of type `record`, so expanding its fields (`(name).*`)
/// fails parse analysis (`get_expr_result_tupdesc`).
pub(crate) fn unregistered_record_variable<'a>(
    variables: &dyn ColumnLookup<'a>,
    name: &str,
) -> bool {
    variables.procedural_variable(None, name).is_some()
        && variables.col_type(None, name) == Some(crate::sql::types::ColType::Record)
        && !matches!(
            variables.lookup_unsuggested(None, name),
            Ok(crate::sql::types::Datum::Composite { .. }
                | crate::sql::types::Datum::CompositeText { .. })
        )
}

/// PostgreSQL's error expanding the fields of a `record` value whose type
/// it cannot look up.
pub(crate) fn record_type_not_registered() -> SqlError {
    crate::sql_err!(
        crate::sql::eval::sqlstate::WRONG_OBJECT_TYPE,
        "record type has not been registered"
    )
}

/// The declared fields of an unassigned row variable `name` of type
/// `type_oid`; a record variable without a value has none to expand.
fn catalog_fields<'a>(
    catalog: &dyn crate::sql::eval::CatalogAccess,
    type_oid: i32,
    name: &str,
    arena: &'a Arena,
) -> Result<&'a [crate::sql::types::RecordField<'a>], SqlError> {
    match catalog.null_composite_fields(type_oid, arena)? {
        Some(fields) => Ok(fields),
        None => Err(crate::sql::error_position::with_detail(
            crate::sql_err!(
                crate::sql::eval::sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "record \"{}\" is not assigned yet",
                name
            ),
            format_args!("The tuple structure of a not-yet-assigned record is indeterminate."),
        )),
    }
}
