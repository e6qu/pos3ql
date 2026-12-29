//! SELECT execution: one pipeline for single tables and joins.
//!
//! Binds FROM sources, chooses the supported scan or join path, filters rows,
//! then streams results or materializes them for grouping, windows and sorting.
//! Hidden ORDER BY values travel with projected rows. SQL scans prepare
//! uncorrelated subqueries once and correlated subqueries per outer row;
//! procedural expressions evaluate only the subqueries they reach.

use crate::mem::arena::{Arena, ArenaIdentity, ArenaList};
use crate::pg::respond::{Responder, ResultFmt};
use crate::pg::wire::WireFull;
use crate::sql_err;
use crate::stack_format;
use crate::storage::{ColumnMeta, Storage, TableDef};

use super::ast::{
    Expr, FrameBound, FromClause, OrderBy, QualName, Select, SelectItem, SetQuery, SetTree, Stmt,
    TableRef, WindowFrame,
};
use super::eval::{
    CatalogAccess, ColumnLookup, EvalHooks, PrivilegeRelation, SequenceAccess, SqlError, eval_full,
    resolved_expression_collation, sqlstate,
};
use super::exec::{MAX_PROJ, describe_items};
use super::types::{ColDesc, ColType, Datum};

mod backward_scan;
pub(super) mod input_progress;
pub(crate) use backward_scan::{select_scans_backward, set_query_scans_backward};
pub(crate) mod index_key_calls;
mod invocation_results;
mod statement_events;
pub(crate) use statement_events::{
    EventFiring, FiringReached, keep_volatile_values, reach_event_firing, volatile_value,
};
mod suspended_invocations;
pub(crate) use invocation_results::OwnedRoutineResult;
use invocation_results::{RoutineInvocationResult, RoutineResults};
mod retained;
pub(crate) use retained::{
    LockedRow, RetainedSelect, RetainedUse, StreamSource, appended_select, cursor_query,
    retained_lateral_from, set_query_select, stream_query, union_all_leaves,
};

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod routine_contract_tests;

mod hashagg;
mod setops;
mod simplehash;
pub(crate) use cte::{CteEnclosing, RecursiveChunk, RecursiveCteQuery};
pub use setops::set_query;
pub(crate) use setops::set_query_into_rows;
pub(crate) use setops::unordered_values_body;
pub(crate) use setops::{SetTreeTypes, describe_set_body, set_tree_types};

pub(crate) mod generator;
pub(crate) mod join_exec;
pub(crate) use join_exec::{
    node_number as join_exec_node_number, scan_segment as join_exec_scan_segment,
};
mod joined_from;
#[cfg(test)]
pub(crate) use joined_from::target_hash_builds;
pub(crate) use joined_from::{
    JoinedFromRow, JoinedWriteJoin, JoinedWriteMethod, JoinedWritePairs, TargetHash,
    TargetHashPlan, joined_from_match, joined_write_join, joined_write_pairs, merge_join_plan,
    recheck_joined_from_match, target_hash_plan, with_joined_from_row,
};
mod bounded_sort;
mod materialize;
mod minmax;
pub(crate) use materialize::{ScopeSchema, expression_has_aggregate_use, locked_row_where_passes};
use materialize::{external_materialized_into, materialized_rows, materialized_select};
pub(crate) use minmax::local_minmax_subquery;

pub(crate) mod partition_prune;
mod scan;
pub(crate) use plan::{
    MAX_CONJUNCTS, flatten_and, order_qual, plan_time_bool, qual_cost, record_subplan_cost,
    reset_subplan_costs, restore_subplan_costs, rewind_subplan_costs, subplan_costs_mark,
    subplan_qual_cost, take_subplan_costs,
};
pub(crate) use scan::Chained;
#[cfg(test)]
pub(crate) use scan::JOIN_CANDIDATES;
pub use scan::JoinRow;
pub(crate) use scan::predicate_is_implied;
pub(crate) use scan::select_hash_join_plan;
pub(crate) use scan::{
    ChosenConditions, IndexAccessPlan, OrderedIndexAccessPlan, dml_condition_reaches_index,
    dml_index_access_plan, dml_indexed_candidates, index_access_plan, index_key_order,
    index_leading_columns, ordered_index_access_plan, parameterized_index_access_plan,
    rowless_one_time_filter_passes,
};
#[cfg(test)]
pub(crate) use scan::{PathReadColumns, PathScan};
use scan::{
    PaxReadDemand, pax_column_demand, scan_source_recycling_retaining_match_with_pax_columns,
    scan_source_recycling_with_indexed_candidates, scan_source_recycling_with_pax_columns,
    scan_source_with_pax_columns,
};
pub(crate) use scan::{
    RowSecurityExpression, RowSecurityPlan, conjoin_row_security, lead_row_security,
    leakproof_at_first_security_level, plan_row_security, row_security_off_error,
    row_security_passes,
};

pub(crate) mod index_paths;
mod scope;
pub(crate) use cte::{
    bind_dml_materialized_relations, bind_materialized_expression, bind_materialized_relations,
    bind_materialized_statement,
};
pub(crate) use scope::unreachable_entry;
pub use scope::{MergedColumn, QueryScope, ResolvedColumn};
pub(crate) use scope::{OuterColumnTypes, ScopeTypes};

mod catalog_images;
#[cfg(test)]
pub(crate) use catalog_images::IMAGE_BUILDS;
pub(crate) use catalog_images::{
    CatalogReads, enter_fresh as enter_fresh_catalog_reads,
    enter_statement as enter_catalog_snapshot,
};
pub(crate) use scope::prebuild_statement_catalog_images;
mod collation_check;
mod cte;
mod view_write;
pub(crate) use cte::set_tree_calls_volatile_builtin;
pub(crate) use cte::{
    CteReader, check_with_names, dml_cte_runs_after, select_relations, set_query_relations,
};
pub(crate) use cte::{bind_stored_level_expression, captured_type_oid};
pub(crate) use cte::{
    select_calls_user_routines, select_reads_repeatably, select_streams_with_calls,
    write_shares_query_with_calls,
};
pub(crate) use view_write::NotAutoUpdatable;
pub use view_write::{
    UpdatableView, ViewRewrite, ViewWrite, and_where, conditional_instead_view_error,
    function_view_write_error, resolve_view_for_dml, resolve_view_for_merge,
    view_column_is_updatable, view_is_auto_updatable,
};
mod dependencies;
mod procedural_names;
pub(crate) use procedural_names::{
    anonymous_record_variable, bind_expression as bind_procedural_expression,
    bind_expression_wildcards, bind_statement as bind_procedural_statement,
    bind_variable_wildcards, expand_outer_query_stars, expand_outer_table_stars,
    record_type_not_registered, unregistered_record_variable,
};
mod type_inputs;
pub(crate) use type_inputs::capture_contextual_expression_type_inputs;
pub(crate) use type_inputs::capture_procedural_statement_type_inputs;
pub(crate) use type_inputs::{
    capture_contextual_type_inputs, visit_planner_calls, visit_planner_expression,
};
mod aggregate_levels;
pub(super) mod predicate_safety;
pub(crate) use cte::expand_enclosed_ctes_exec;
pub(crate) use cte::expand_from_schema;
pub(crate) use cte::{
    PlannedCte, PlannedCteQuery, expand_ctes_for_plan, expand_dml_ctes_for_plan, wrap_set_tree_with,
};
pub(crate) use cte::{
    SharedCte, enter_shared_ctes, materialize_shared_ctes, writes_read_shared_query,
};
pub(crate) use cte::{expand_dml_views, expand_set_tree_views, expand_views};
mod exists_any;
pub(crate) mod instrument;
mod outer_joins;
pub(crate) mod postgres_memory;
pub(crate) mod postgres_values;
mod pullup;
pub(crate) use exists_any::{ExistsAny, costing, exists_as_any, simplified_exists, while_costing};
mod query_runs;
pub(crate) mod transition_memory;
use cte::expand_set_tree_exec;
pub(crate) use cte::filter_view_rows;
pub(crate) use cte::{
    RuleInsertTarget, RuleReturningRelation, RuleReturningSource, RuleTransitionType,
    TransitionReferences, attach_rule_source, check_rule_condition_aggregates,
    check_rule_insert_values, describe_stored_set_query, dml_parameter_scope_query,
    expand_stored_query, expand_stored_query_exec, expand_stored_rule_action_exec,
    expand_stored_rule_expression_exec, expand_stored_statement_exec, restrict_rule_original,
    rule_original_transition, rule_relation_ref, rule_returning_entries, rule_returning_items,
    rule_select, rule_transition_source,
};
pub use cte::{
    describe_set_query, expand_ctes, expand_ctes_exec, expand_ctes_under, expand_dml_ctes,
    rewrite_view_dml,
};
pub(crate) use pullup::pull_up_subqueries;

/// Whether `expression` calls a volatile function. With `except_nextval`,
/// `nextval` does not count (`contain_volatile_functions_not_nextval`).
pub(crate) fn expression_contains_volatile(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
    except_nextval: bool,
) -> bool {
    cte::expression_contains_function(expression, &|name, arguments| {
        let builtin = name.strip_prefix("pg_catalog.").unwrap_or(name);
        if except_nextval && builtin == "nextval" {
            return false;
        }
        crate::sql::ast::is_volatile_function(name)
            || storage.has_volatile_function_routine_candidate(name, arguments, txid)
    })
}

fn may_use_function_defaults(expression: &Expr<'_>, storage: &Storage, txid: u32) -> bool {
    cte::expression_contains_function(expression, &|name, arity| {
        storage.has_defaulted_function_routine_candidate(name, arity, txid)
    })
}

/// A scan gate uses the volatility of its selected overload and omitted
/// inputs when a function could supply a default.
pub(crate) fn scan_gate_is_nonvolatile(
    expression: &Expr<'_>,
    columns: &dyn super::exec::ColTypeResolver,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<bool, SqlError> {
    if may_use_function_defaults(expression, storage, txid) {
        crate::sql::planner_inputs::inline::expression_is_nonvolatile(
            expression, columns, storage, txid, arena,
        )
    } else {
        Ok(!expression_contains_volatile(
            expression, storage, txid, false,
        ))
    }
}

/// Whether `expression` calls a user-defined routine (outside subqueries).
pub(crate) fn expression_calls_user_routine(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
) -> bool {
    cte::expression_contains_function(expression, &|name, arity| {
        storage.has_non_aggregate_routine_candidate(name, arity, txid)
    })
}

/// Whether qualifying a target row of `UPDATE` or `DELETE` can call a user
/// routine or a volatile built-in: in its `WHERE`, its `FROM` or `USING`
/// items, or the row-security policies that filter it. PostgreSQL qualifies
/// each row just before changing it, so such calls interleave with the
/// change's own calls, triggers and `RETURNING`; the write then qualifies
/// its rows one at a time in its change loop. Other conditions select every
/// row first, which no client can tell apart.
pub(crate) fn dml_qualification_calls_routines(
    where_clause: Option<&Expr<'_>>,
    from: Option<&crate::sql::ast::FromClause<'_>>,
    row_security: Option<RowSecurityPlan<'_>>,
    storage: &Storage,
    txid: u32,
) -> bool {
    let matches = |name: &str, arity: usize| {
        crate::sql::ast::is_volatile_function(name)
            || storage.has_non_aggregate_routine_candidate(name, arity, txid)
    };
    where_clause.is_some_and(|condition| cte::expression_contains_function(condition, &matches))
        || from.is_some_and(|from| cte::from_contains_function(from, &matches))
        || row_security.is_some_and(|plan| {
            plan.any_predicate(|condition| cte::expression_contains_function(condition, &matches))
        })
}

pub(crate) fn stored_query_dependencies(
    sql: &str,
    storage: &Storage,
    txid: u32,
    path: crate::storage::PathContext,
    bindings: Option<crate::storage::StoredQueryDependencyView<'_>>,
    literal_inputs: &[super::type_inputs::Binding<'_>],
    arena: &Arena,
) -> Result<crate::storage::StoredQueryDependencies, SqlError> {
    let mut dependencies =
        dependencies::collect(sql, storage, txid, path, bindings, literal_inputs, arena)?;
    let inputs = storage.capture_stored_type_inputs(
        &[crate::storage::StoredInputSource {
            section: crate::storage::StoredInputSection::Query,
            sql,
            bindings: literal_inputs,
        }],
        dependencies.view(),
    )?;
    dependencies.set_type_inputs(inputs);
    Ok(dependencies)
}

pub(crate) fn parse_stored_query<'a>(
    sql: &'a str,
    input_source: &str,
    storage: &Storage,
    txid: u32,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    arena: &'a Arena,
) -> Result<&'a Select<'a>, SqlError> {
    super::eval::note_stored_definition(sql)?;
    let bindings =
        rebase_stored_query_inputs(input_source, sql, dependencies, storage, txid, arena)?;
    let select = super::parser::parse_query_with_type_inputs(sql, bindings, arena, |parser| {
        super::type_inputs::validate_restored_with(parser, |name| {
            if let Some(oid) = cte::captured_type_oid(name, dependencies) {
                return Ok(matches!(
                    crate::storage::NamedTypeKind::from_oid(oid),
                    Some((crate::storage::NamedTypeKind::Domain, _, true))
                )
                .then_some(oid));
            }
            Ok(super::type_inputs::target_oid(storage, txid, name))
        })
    })?;
    expand_outer_query_stars(select, storage, txid, arena)
}

pub(crate) fn rebase_stored_query_inputs<'a>(
    old: &str,
    new: &str,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a [super::type_inputs::Binding<'a>], SqlError> {
    let inputs = match dependencies.type_inputs() {
        Some(inputs) => {
            inputs.detached_bindings(crate::storage::StoredInputSection::Query, arena)?
        }
        None => &[],
    };
    if old == new {
        return Ok(inputs);
    }
    super::type_inputs::rebase(
        old,
        new,
        super::parser::StoredSqlKind::Statements,
        inputs,
        |name| {
            Ok(cte::captured_type_oid(name, dependencies)
                .or_else(|| super::type_inputs::target_oid(storage, txid, name)))
        },
        arena,
    )
}

pub(crate) fn parse_stored_expression<'a>(
    sql: &'a str,
    section: crate::storage::StoredInputSection,
    storage: &Storage,
    txid: u32,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    super::eval::note_stored_definition(sql)?;
    let inputs = match dependencies.type_inputs() {
        Some(inputs) => inputs.detached_bindings(section, arena)?,
        None => &[],
    };
    super::parser::parse_expression_with_type_inputs(sql, inputs, arena, |parser| {
        super::type_inputs::validate_restored_with(parser, |name| {
            if let Some(oid) = cte::captured_type_oid(name, dependencies) {
                return Ok(matches!(
                    crate::storage::NamedTypeKind::from_oid(oid),
                    Some((crate::storage::NamedTypeKind::Domain, _, true))
                )
                .then_some(oid));
            }
            Ok(super::type_inputs::target_oid(storage, txid, name))
        })
    })
}

pub(crate) fn validate_stored_type_inputs(
    parser: &super::parser::Parser<'_>,
    storage: &Storage,
    txid: u32,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
) -> Result<(), SqlError> {
    super::type_inputs::validate_restored_with(parser, |name| {
        if let Some(oid) = cte::captured_type_oid(name, dependencies) {
            return Ok(matches!(
                crate::storage::NamedTypeKind::from_oid(oid),
                Some((crate::storage::NamedTypeKind::Domain, _, true))
            )
            .then_some(oid));
        }
        Ok(super::type_inputs::target_oid(storage, txid, name))
    })
}

fn rule_type_inputs<'a>(
    definition: &crate::storage::RuleDefinition,
    fragment: &str,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    arena: &'a Arena,
) -> Result<&'a [super::type_inputs::Binding<'a>], SqlError> {
    let inputs = match dependencies.type_inputs() {
        Some(inputs) => {
            inputs.detached_bindings(crate::storage::StoredInputSection::RuleSource, arena)?
        }
        None => &[],
    };
    super::type_inputs::bindings_for_source(definition.source.as_str(), inputs, fragment, arena)
}

pub(crate) fn parse_stored_rule_expression<'a>(
    definition: &crate::storage::RuleDefinition,
    fragment: &str,
    storage: &Storage,
    txid: u32,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    let inputs = rule_type_inputs(definition, fragment, dependencies, arena)?;
    let source = arena.alloc_str(fragment).map_err(|_| arena_full())?;
    super::eval::note_stored_definition(source)?;
    super::parser::parse_expression_with_type_inputs(source, inputs, arena, |parser| {
        validate_stored_type_inputs(parser, storage, txid, dependencies)
    })
}

pub(crate) fn parse_stored_rule_statement<'a>(
    definition: &crate::storage::RuleDefinition,
    fragment: &str,
    storage: &Storage,
    txid: u32,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    arena: &'a Arena,
) -> Result<&'a Stmt<'a>, SqlError> {
    let inputs = rule_type_inputs(definition, fragment, dependencies, arena)?;
    let source = arena.alloc_str(fragment).map_err(|_| arena_full())?;
    super::eval::note_stored_definition(source)?;
    let mut parser = super::parser::Parser::new(source, arena)
        .map_err(|error| super::parse_error_to_sql(&error))?;
    parser.set_type_inputs(inputs);
    let statement = parser
        .next_stmt()
        .map_err(|error| super::parse_error_to_sql(&error))?
        .ok_or_else(|| sql_err!(sqlstate::DATA_EXCEPTION, "empty stored rule action"))?;
    if parser
        .next_stmt()
        .map_err(|error| super::parse_error_to_sql(&error))?
        .is_some()
    {
        return Err(sql_err!(
            sqlstate::DATA_EXCEPTION,
            "stored rule action has multiple statements"
        ));
    }
    validate_stored_type_inputs(&parser, storage, txid, dependencies)?;
    arena
        .alloc(statement)
        .map(|statement| &*statement)
        .map_err(|_| arena_full())
}

pub(crate) use dependencies::collect as collect_query_dependencies;
pub(crate) use dependencies::collect_routine_parameter_defaults;
pub(crate) use dependencies::collect_routine_signature_row_types;
pub(crate) use dependencies::collect_runtime_expression;
pub(crate) use dependencies::collect_runtime_statement;
pub(crate) use dependencies::visit_expression_routines;
pub(crate) use dependencies::{
    dml_join_scope, for_each_dml_assignment, require_dml_builtin_execute, undefined_set_target,
    validate_dml_assignment_casts, visit_dml_assignment_types, visit_projection_types,
};

pub(crate) fn stored_routine_dependencies(
    program: &RoutineFunctionProgram<'_>,
    storage: &Storage,
    txid: u32,
    path: crate::storage::PathContext,
    arena: &Arena,
) -> Result<crate::storage::StoredQueryDependencies, SqlError> {
    dependencies::collect_routine_program(program, storage, txid, path, arena)
}

pub(crate) fn stored_rule_dependencies(
    actions: &[crate::sql::ast::RuleAction<'_>],
    condition: Option<&Expr<'_>>,
    storage: &Storage,
    txid: u32,
    path: crate::storage::PathContext,
    arena: &Arena,
    transition: &dyn crate::sql::exec::ColTypeResolver,
) -> Result<crate::storage::StoredQueryDependencies, SqlError> {
    dependencies::collect_rule_actions(actions, condition, storage, txid, path, arena, transition)
}

pub(crate) fn dml_input_dependencies(
    statement: &crate::sql::ast::Stmt<'_>,
    storage: &Storage,
    txid: u32,
    path: crate::storage::PathContext,
    arena: &Arena,
) -> Result<
    (
        crate::storage::StoredQueryDependencies,
        crate::storage::StoredQueryDependencies,
    ),
    SqlError,
> {
    dependencies::collect_dml_input(statement, storage, txid, path, arena)
}

#[derive(Clone, Copy)]
pub(crate) enum StoredQueryRenameTarget<'a> {
    CompositeField {
        slot: crate::storage::TypeCreation,
        from: &'a str,
    },
    TableColumn {
        table: usize,
        column: usize,
        sources: &'a [super::parser::ColumnSource<'a>],
    },
    CatalogColumns {
        table: usize,
        sources: &'a [super::parser::ColumnSource<'a>],
        bindings: &'a [core::cell::Cell<Option<usize>>],
    },
}

pub(crate) struct StoredQueryRename<'a> {
    pub storage: &'a Storage,
    pub txid: u32,
    pub target: StoredQueryRenameTarget<'a>,
    pub arena: &'a Arena,
}

struct StoredQueryRenameScope<'scope, 'arena> {
    current: &'scope QueryScope<'arena>,
    from: &'scope FromClause<'arena>,
    outer: Option<&'scope StoredQueryRenameScope<'scope, 'arena>>,
}

impl StoredQueryRenameScope<'_, '_> {
    fn column_origin(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<Option<(usize, usize)>, SqlError> {
        match self.current.find_column(qualifier, name) {
            Ok(ResolvedColumn::Table(source, selected)) => {
                let reference = if source == 0 {
                    &self.from.base
                } else {
                    &self.from.joins[source - 1].table
                };
                Ok((self.current.derived[source].is_none()
                    && reference
                        .col_alias
                        .is_none_or(|aliases| selected >= aliases.len()))
                .then_some((self.current.slots[source], selected)))
            }
            Ok(ResolvedColumn::Merged(_) | ResolvedColumn::TableOid(_)) => Ok(None),
            Err(error)
                if matches!(
                    error.sqlstate.as_str(),
                    sqlstate::UNDEFINED_COLUMN | sqlstate::UNDEFINED_TABLE
                ) =>
            {
                self.outer
                    .map_or(Ok(None), |outer| outer.column_origin(qualifier, name))
            }
            Err(error) => Err(error),
        }
    }
}

impl<'a> StoredQueryRename<'a> {
    fn collect_expression(
        &self,
        expression: &'a Expr<'a>,
        columns: &dyn super::exec::ColTypeResolver,
        outer_scope: Option<&StoredQueryRenameScope<'_, 'a>>,
        sites: &mut [bool],
        count: &mut usize,
    ) -> Result<(), SqlError> {
        match expression {
            Expr::Subquery(select) | Expr::Exists(select) | Expr::ArraySubquery(select) => {
                return collect_stored_query_composite_field_rename_select(
                    select,
                    self,
                    outer_scope,
                    sites,
                    count,
                );
            }
            Expr::InSubquery {
                operand, select, ..
            }
            | Expr::QuantifiedSubquery {
                operand, select, ..
            } => {
                self.collect_expression(operand, columns, outer_scope, sites, count)?;
                return collect_stored_query_composite_field_rename_select(
                    select,
                    self,
                    outer_scope,
                    sites,
                    count,
                );
            }
            _ => {}
        }
        super::query::walk_children(expression, &mut |child| {
            self.collect_expression(child, columns, outer_scope, sites, count)
        })?;
        match self.target {
            StoredQueryRenameTarget::CompositeField { slot, from } => {
                super::exec::collect_composite_field_rename_site(
                    expression, columns, slot, from, sites, count,
                )
            }
            StoredQueryRenameTarget::TableColumn { table, sources, .. }
            | StoredQueryRenameTarget::CatalogColumns { table, sources, .. } => {
                let (qualifier, name) = match expression {
                    Expr::Column { qualifier, name } => (*qualifier, *name),
                    Expr::SchemaColumn {
                        schema,
                        table,
                        name,
                    } => {
                        let qualifier = crate::stack_format!(130, "{}.{}", schema, table);
                        (
                            Some(
                                self.arena
                                    .alloc_str(qualifier.as_str())
                                    .map_err(|_| arena_full())?,
                            ),
                            *name,
                        )
                    }
                    _ => return Ok(()),
                };
                if let Some((origin, column)) =
                    outer_scope.map_or(Ok(None), |scope| scope.column_origin(qualifier, name))?
                    && origin == table
                {
                    for (index, source) in sources.iter().enumerate() {
                        if core::ptr::eq(source.name.as_ptr(), name.as_ptr())
                            && source.name.len() == name.len()
                        {
                            match self.target {
                                StoredQueryRenameTarget::TableColumn { column: target, .. } => {
                                    sites[index] |= column == target;
                                }
                                StoredQueryRenameTarget::CatalogColumns { bindings, .. } => {
                                    bindings[index].set(Some(column));
                                }
                                StoredQueryRenameTarget::CompositeField { .. } => unreachable!(),
                            }
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

pub(crate) fn catalog_expression_bindings<'a>(
    select: &'a Select<'a>,
    sources: &'a [super::parser::ColumnSource<'a>],
    storage: &Storage,
    txid: u32,
    table: usize,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    arena: &'a Arena,
) -> Result<&'a [core::cell::Cell<Option<usize>>], SqlError> {
    let select =
        cte::expand_stored_query(select, storage, txid, storage.path(), dependencies, arena)?;
    let values = arena
        .alloc_slice_with(sources.len(), |_| None::<usize>)
        .map_err(|_| arena_full())?;
    let bindings = core::cell::Cell::from_mut(values).as_slice_of_cells();
    let selection = StoredQueryRename {
        storage,
        txid,
        arena,
        target: StoredQueryRenameTarget::CatalogColumns {
            table,
            sources,
            bindings,
        },
    };
    collect_stored_query_composite_field_rename_select(select, &selection, None, &mut [], &mut 0)?;
    Ok(bindings)
}

fn collect_stored_query_composite_field_rename_set_tree<'a>(
    tree: &'a crate::sql::ast::SetTree<'a>,
    rename: &StoredQueryRename<'a>,
    outer_scope: Option<&StoredQueryRenameScope<'_, 'a>>,
    sites: &mut [bool],
    count: &mut usize,
) -> Result<(), SqlError> {
    match tree {
        crate::sql::ast::SetTree::Select(select) => {
            collect_stored_query_composite_field_rename_select(
                select,
                rename,
                outer_scope,
                sites,
                count,
            )
        }
        crate::sql::ast::SetTree::Op { left, right, .. } => {
            collect_stored_query_composite_field_rename_set_tree(
                left,
                rename,
                outer_scope,
                sites,
                count,
            )?;
            collect_stored_query_composite_field_rename_set_tree(
                right,
                rename,
                outer_scope,
                sites,
                count,
            )
        }
    }
}

fn collect_stored_query_composite_field_rename_select<'a>(
    select: &'a Select<'a>,
    rename: &StoredQueryRename<'a>,
    outer_scope: Option<&StoredQueryRenameScope<'_, 'a>>,
    sites: &mut [bool],
    count: &mut usize,
) -> Result<(), SqlError> {
    if let Some(tree) = select.set_body {
        collect_stored_query_composite_field_rename_set_tree(
            tree,
            rename,
            outer_scope,
            sites,
            count,
        )?;
        let columns: &dyn super::exec::ColTypeResolver = match outer_scope {
            Some(scope) => &CatalogScopeCols {
                scope: scope.current,
                outer: None,
                storage: rename.storage,
                txid: rename.txid,
                arena: rename.arena,
            },
            None => &super::exec::NoCols,
        };
        for expression in select
            .order_by
            .iter()
            .map(|order| order.expression)
            .chain(select.limit)
            .chain(select.offset)
        {
            rename.collect_expression(expression, columns, outer_scope, sites, count)?;
        }
        return Ok(());
    }

    let scope = match &select.from {
        Some(from_clause) => Some(QueryScope::resolve_schema(
            rename.storage,
            from_clause,
            rename.txid,
            rename.arena,
            None,
        )?),
        None => None,
    };
    let outer_schema = outer_scope.map(|scope| ScopeSchema(scope.current));
    let catalog_columns = scope.as_ref().map(|scope| CatalogScopeCols {
        scope,
        outer: outer_schema
            .as_ref()
            .map(|schema| schema as &dyn ColumnLookup<'_>),
        storage: rename.storage,
        txid: rename.txid,
        arena: rename.arena,
    });
    let outer_columns = outer_scope.map(|scope| CatalogScopeCols {
        scope: scope.current,
        outer: None,
        storage: rename.storage,
        txid: rename.txid,
        arena: rename.arena,
    });
    let columns: &dyn super::exec::ColTypeResolver = match (&catalog_columns, &outer_columns) {
        (Some(columns), _) | (None, Some(columns)) => columns,
        (None, None) => &super::exec::NoCols,
    };
    let scope_chain = scope.as_ref().map(|current| StoredQueryRenameScope {
        current,
        from: select.from.as_ref().expect("a resolved scope has FROM"),
        outer: outer_scope,
    });
    let nested_outer = scope_chain.as_ref().or(outer_scope);

    // Follow source order: selector flags are paired with lexer positions in
    // the unchanged stored SQL, including nested queries and set-op leaves.
    for expression in select.distinct_on {
        rename.collect_expression(expression, columns, nested_outer, sites, count)?;
    }
    for item in select.items {
        match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                rename.collect_expression(expression, columns, nested_outer, sites, count)?;
            }
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => {}
        }
    }
    if let Some(from_clause) = &select.from {
        for table in core::iter::once(&from_clause.base)
            .chain(from_clause.joins.iter().map(|join| &join.table))
        {
            if let Some(sample) = table.sample {
                rename.collect_expression(
                    sample.percentage,
                    columns,
                    nested_outer,
                    sites,
                    count,
                )?;
                if let Some(repeatable) = sample.repeatable {
                    rename.collect_expression(repeatable, columns, nested_outer, sites, count)?;
                }
            }
            if let Some(arguments) = table.func_args {
                for argument in arguments {
                    rename.collect_expression(argument, columns, nested_outer, sites, count)?;
                }
            }
            if let Some(functions) = table.rows_from {
                for function in functions {
                    if let Some(arguments) = function.func_args {
                        for argument in arguments {
                            rename.collect_expression(
                                argument,
                                columns,
                                nested_outer,
                                sites,
                                count,
                            )?;
                        }
                    }
                }
            }
            if let Some(subquery) = table.subquery {
                collect_stored_query_composite_field_rename_select(
                    subquery,
                    rename,
                    nested_outer,
                    sites,
                    count,
                )?;
            }
        }
        for join in from_clause.joins {
            if let Some(on) = join.on {
                rename.collect_expression(on, columns, nested_outer, sites, count)?;
            }
        }
    }
    for expression in select
        .where_clause
        .into_iter()
        .chain(select.group_by.iter().copied())
        .chain(select.having)
        .chain(select.order_by.iter().map(|order| order.expression))
        .chain(select.limit)
        .chain(select.offset)
    {
        rename.collect_expression(expression, columns, nested_outer, sites, count)?;
    }
    Ok(())
}

pub(crate) fn stored_query_composite_field_rename_sites<'a>(
    sql: &'a str,
    path: crate::storage::PathContext,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    rename: &StoredQueryRename<'a>,
    sites: &mut [bool],
) -> Result<usize, SqlError> {
    let parsed = super::parser::parse_query(sql, rename.arena)?;
    let expanded = cte::expand_stored_query(
        parsed,
        rename.storage,
        rename.txid,
        path,
        dependencies,
        rename.arena,
    )?;
    let mut count = 0usize;
    collect_stored_query_composite_field_rename_select(expanded, rename, None, sites, &mut count)?;
    Ok(count)
}

#[expect(
    clippy::too_many_arguments,
    reason = "stored query and selected column identity are explicit"
)]
pub(crate) fn stored_query_table_column_rename<'a>(
    sql: &'a str,
    path: crate::storage::PathContext,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    storage: &Storage,
    txid: u32,
    table: usize,
    column: usize,
    to: &str,
    arena: &'a Arena,
) -> Result<crate::util::StackStr<{ crate::storage::VIEW_SQL_MAX }>, SqlError> {
    use core::fmt::Write as _;
    let (parsed, source_map) = super::parser::parse_query_with_column_sources(sql, arena)?;
    let sources = source_map.columns;
    let expanded = cte::expand_stored_query(parsed, storage, txid, path, dependencies, arena)?;
    let sites = arena
        .alloc_slice_with(sources.len(), |_| false)
        .map_err(|_| arena_full())?;
    let rename = StoredQueryRename {
        storage,
        txid,
        arena,
        target: StoredQueryRenameTarget::TableColumn {
            table,
            column,
            sources,
        },
    };
    collect_stored_query_composite_field_rename_select(expanded, &rename, None, sites, &mut 0)?;
    #[derive(Clone, Copy)]
    struct Edit {
        start: usize,
        end: usize,
        projection: Option<usize>,
    }
    let mut edits = ArenaList::new(arena);
    for (source, selected) in sources.iter().zip(sites.iter()) {
        if !selected {
            continue;
        }
        edits
            .push(Edit {
                start: source.start,
                end: source.end,
                projection: None,
            })
            .map_err(|_| arena_full())?;
    }
    // A subquery's implicit output name is a binding used by its parent.
    // Preserve it explicitly when changing the column that supplied its name.
    for (index, projection) in source_map.projections.iter().enumerate() {
        if sources.iter().zip(sites.iter()).any(|(source, selected)| {
            *selected
                && source.start >= projection.start
                && source.end <= projection.end
                && source.name == projection.name
        }) {
            edits
                .push(Edit {
                    start: projection.end,
                    end: projection.end,
                    projection: Some(index),
                })
                .map_err(|_| arena_full())?;
        }
    }
    let edits = edits.into_mut_slice().map_err(|_| arena_full())?;
    edits.sort_unstable_by_key(|edit| (edit.start, edit.end));
    let mut rewritten = crate::util::StackStr::new();
    let mut copied = 0;
    for edit in edits {
        if edit.start < copied || edit.end > sql.len() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "stored column source spans overlap"
            ));
        }
        let _ = rewritten.write_str(&sql[copied..edit.start]);
        let name = if let Some(index) = edit.projection {
            let _ = rewritten.write_str(" AS ");
            source_map.projections[index].name
        } else {
            to
        };
        super::exec::write_identifier(&mut rewritten, name);
        copied = edit.end;
    }
    let _ = rewritten.write_str(&sql[copied..]);
    if rewritten.is_truncated() {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "renamed view query exceeds its fixed SQL capacity"
        ));
    }
    Ok(rewritten)
}

mod aggregate;
use aggregate::{AggState, fold_aggregates};

mod srf;
pub(crate) use srf::{
    TableFunctionSite, builtin_set_routine_name, column_definition_list_present,
    describe_derived_definition, expression_has_project_set, is_srf_name as is_builtin_set_routine,
    table_func_rows_outer,
};
use srf::{find_srf, has_project_set, prepare_project_set, table_func_def, table_func_def_outer};

/// Whether a SELECT list calls a set-returning function, which PostgreSQL
/// evaluates in a `ProjectSet` node.
pub(crate) fn has_set_returning_items(
    items: &[SelectItem<'_>],
    storage: &Storage,
    txid: u32,
) -> bool {
    has_project_set(items, storage, txid)
}

/// Whether a key of a FROM-less query is a constant PostgreSQL's planner
/// drops from its sort and grouping keys: it reads no volatile function, set
/// or subquery.
pub(crate) fn fromless_key_is_constant(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<bool, SqlError> {
    if expression_has_project_set(expression, storage, txid) {
        return Ok(false);
    }
    if expression.contains_subquery() {
        return Ok(false);
    }
    let columns = super::exec::CatalogCols {
        remote_ctid: false,
        definition: None,
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    Ok(!predicate_safety::expression_properties(
        expression,
        &columns,
        storage,
        txid,
        predicate_safety::AnalysisStage::RuntimeProjection,
        arena,
    )?
    .volatile)
}

mod group;
use group::{grouped_rows, grouped_select};

mod plan;
pub(crate) use plan::join_order;
use plan::{reorder_qual, simplify_qual, where_passes};

mod quantified_store;
mod subquery;
#[cfg(test)]
pub(crate) use subquery::subquery_analyses;
pub(crate) use subquery::{
    CorrelatedSubqueries, DeferredRuns, DmlSubqueries, NestedBindings, PROCEDURAL_SECOND_ROW,
    ProceduralSubqueries, SubqueryBinding, check_sublink_columns, procedural_query_columns,
    subquery_expression_type,
};
use subquery::{
    correlated_in_expression, correlated_scan_conjuncts, correlated_where_passes,
    prepare_outer_subqueries,
};
pub(crate) use subquery::{
    data_change_subquery_hooks, expression_has_correlated_subquery, subquery_hooks_in_statement,
    subquery_hooks_outer, subquery_hooks_with_outer, uncorrelated_subquery_hooks,
};
pub(crate) use subquery::{
    enter_sublink_of, select_correlated, select_outer_columns, subquery_node_correlated,
    subquery_outer_references, type_witness, walk_children,
};
pub use subquery::{prepare_subqueries, subquery_hooks};

mod material_store;
mod window;
mod window_figures;
mod window_store;
use window::{
    cmp_key_rows, external_window_into, project_window_rows, rewrite_grouped_windows, window_select,
};
pub(crate) use window::{frame_independent, window_clauses, window_sort_keys};

/// Relation count handled by compact `u64` planner proofs. Wider joins execute
/// exactly with arena-sized state and skip these optional access-path proofs.
pub(crate) const MAX_OPTIMIZED_JOIN_TABLES: usize = u64::BITS as usize;
use core::cell::{Cell, RefCell};
std::thread_local! {
    /// Wall-clock deadline (micros since 2000-01-01) for the running statement;
    /// 0 means unarmed. The worker lends this timer to the active invocation.
    static DEADLINE: Cell<i64> = const { Cell::new(0) };
}

/// Arms `statement_timeout` for the current statement (`timeout_ms == 0` clears
/// it). Call [`disarm_timeout`] when the statement completes.
pub fn arm_timeout(timeout_ms: u64) {
    let dl = if timeout_ms == 0 {
        0
    } else {
        super::datetime::now_micros().saturating_add(timeout_ms as i64 * 1000)
    };
    DEADLINE.with(|d| d.set(dl));
}

/// The worker lends its timer to one connection or embedded invocation. Nested
/// execution restores the caller's timer, including on errors and unwinding.
#[must_use = "keep the timer scope alive until the invocation finishes"]
pub(crate) struct DeadlineScope(i64);

pub(crate) fn enter_deadline_scope() -> DeadlineScope {
    DeadlineScope(statement_deadline())
}

impl Drop for DeadlineScope {
    fn drop(&mut self) {
        restore_statement_deadline(self.0);
    }
}

pub(crate) fn statement_deadline() -> i64 {
    DEADLINE.with(Cell::get)
}

pub(crate) fn restore_statement_deadline(deadline: i64) {
    DEADLINE.with(|value| value.set(deadline));
}

/// Clears any armed statement deadline.
pub fn disarm_timeout() {
    DEADLINE.with(|d| d.set(0));
}

pub(crate) fn consume_expired_timeout(now: i64) -> bool {
    DEADLINE.with(|deadline| {
        let at = deadline.get();
        if at != 0 && now >= at {
            deadline.set(0);
            true
        } else {
            false
        }
    })
}

/// Errors 57014 if the armed statement deadline has passed. Every scan
/// boundary reads the deadline: amortization can turn an expired statement
/// into a successful partial result when a small outer scan owns a huge inner
/// nested loop.
pub fn check_timeout() -> Result<(), SqlError> {
    if CANCEL_FLAG.with(|flag| {
        // The flag is borrowed for the synchronous worker step.
        flag.get().is_some_and(|flag| {
            unsafe { flag.as_ref() }.swap(false, core::sync::atomic::Ordering::AcqRel)
        })
    }) {
        return Err(sql_err!(
            sqlstate::QUERY_CANCELED,
            "canceling statement due to user request"
        ));
    }
    if statement_deadline() == 0 {
        return Ok(());
    }
    check_timeout_at(super::datetime::now_micros())
}

type CancelFlag = core::sync::atomic::AtomicBool;

thread_local! {
    static CANCEL_FLAG: core::cell::Cell<Option<core::ptr::NonNull<CancelFlag>>> =
        const { core::cell::Cell::new(None) };
}

pub(crate) fn with_cancel_flag<T>(flag: &CancelFlag, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<core::ptr::NonNull<CancelFlag>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CANCEL_FLAG.with(|flag| flag.set(self.0));
        }
    }
    let _restore =
        Restore(CANCEL_FLAG.with(|active| active.replace(Some(core::ptr::NonNull::from(flag)))));
    run()
}

pub(super) fn check_timeout_at(now: i64) -> Result<(), SqlError> {
    let dl = DEADLINE.with(|d| d.get());
    if dl == 0 {
        return Ok(());
    }
    if now >= dl {
        return Err(sql_err!(
            sqlstate::QUERY_CANCELED,
            "canceling statement due to statement timeout"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvocationSite {
    Expression(usize),
    ArrayElement { position: usize, element: usize },
    Assignment(super::type_inputs::AssignmentSite),
}

#[derive(Clone, Copy)]
pub(crate) struct PendingRoutineInvocation {
    pub target: PendingRoutineTarget,
    /// Every argument the call site wrote folds to a constant.
    pub constant_arguments: bool,
    /// The planner tries to inline the call as the function of a FROM item.
    pub from_item_inlining: bool,
    arguments: crate::mem::arena::FrozenArenaSliceHandle<u8>,
    pub argument_count: usize,
    pub source_position: Option<InvocationSite>,
    pub input_collation: super::ast::Collation,
    pub access: super::eval::RoutineCallAccess,
    pub plan_owner: super::type_input_plans::Owner,
}

#[derive(Clone, Copy)]
pub(crate) enum PendingRoutineTarget {
    Stored(crate::mem::arena::ArenaHandle<OwnedRoutineCallContract>),
    Intrinsic(i32),
    WriteQuery(PendingWriteQuery),
    /// A row trigger whose body needs the engine; its arguments are the
    /// encoded `OLD` values, then the `NEW` values.
    Trigger(TriggerCall),
}

/// Where a trigger firing that moves to the engine started.
#[derive(Clone, Copy)]
pub(crate) struct DeferredFiring {
    pub start: InvocationPosition,
    pub replay: Option<super::sequence::StatementReplayStart>,
    pub effects: crate::sql::txn::TransactionEffectMark,
    pub call: TriggerCall,
}

/// One trigger firing run on the engine between write attempts; a
/// statement trigger has neither `old` nor `new`. `rows` fingerprints the
/// firing's `OLD` and `NEW` values, so a firing that ran without the engine
/// cannot take another firing's saved result.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TriggerCall {
    pub slot: u16,
    pub target: crate::storage::TriggerTarget,
    pub event: u8,
    pub old: bool,
    pub new: bool,
    pub rows: u64,
}

/// A data-modifying `WITH` query a read needs more rows of. It runs as
/// PostgreSQL's ModifyTable node does under a CTE scan: one step writes
/// source rows until it returns one row, so the reader and the query
/// interleave row by row. Calls the query makes take a log of their own.
#[derive(Clone, Copy)]
pub(crate) struct PendingWriteQuery {
    with: (usize, usize),
    pub index: usize,
    params: (usize, usize),
    pub block: instrument::BlockId,
    /// The row the read needs, or `None` for every row.
    pub row: Option<usize>,
}

impl PendingWriteQuery {
    /// Runs the remaining steps of a query to its end.
    pub(crate) fn drain(source: &super::ast::WriteQuerySource<'_>) -> Self {
        Self {
            with: (source.with.as_ptr() as usize, source.with.len()),
            index: source.index,
            params: source.params,
            block: source.block,
            row: None,
        }
    }

    pub(crate) fn key(&self) -> (usize, usize) {
        (self.with.0, self.index)
    }

    /// The statement's `WITH` list and parameters.
    ///
    /// # Safety
    /// The statement that raised this read is still executing: every loop that
    /// completes a pending call owns the statement for longer than the call.
    pub(crate) unsafe fn statement<'x>(&self) -> (&'x [super::ast::Cte<'x>], &'x [Datum<'x>]) {
        unsafe {
            (
                core::slice::from_raw_parts(self.with.0 as *const super::ast::Cte<'x>, self.with.1),
                core::slice::from_raw_parts(self.params.0 as *const Datum<'x>, self.params.1),
            )
        }
    }
}

/// The journal region (sequence values and statement effects) one step of
/// a data-modifying `WITH` query consumed.
#[derive(Clone, Copy)]
pub(crate) struct StepRegion {
    start: Option<super::sequence::StatementReplayStart>,
    end: super::sequence::StatementReplayCursor,
}

impl StepRegion {
    /// Ends the region a step that started at `start` consumed.
    pub(crate) fn finish(
        start: Option<super::sequence::StatementReplayStart>,
        scratch: &Arena,
    ) -> Result<Self, SqlError> {
        Ok(Self {
            start,
            end: super::sequence::finish_replay_cursor(start, scratch)?,
        })
    }

    /// The region of a row whose step has not ended yet.
    pub(crate) const fn unfinished() -> Self {
        Self {
            start: None,
            end: super::sequence::StatementReplayCursor::EMPTY,
        }
    }

    /// A reader reading the step's row again replays past the region.
    fn skip(self) -> Result<(), SqlError> {
        super::sequence::skip_replay_region(self.start, self.end)
    }
}

/// One row a data-modifying `WITH` query returned, kept in the statement
/// arena's retained tail with the region of the step that returned it.
#[derive(Clone, Copy)]
struct ProducedRow {
    image: crate::mem::arena::FrozenArenaSliceHandle<u8>,
    region: StepRegion,
}

/// A data-modifying `WITH` query the statement runs as its rows are read:
/// the rows it returned so far, and its write's row progress between steps.
pub(crate) struct WriteProducer {
    key: (usize, usize),
    /// Taken by the step that runs the query.
    progress: Option<super::exec::RowProgress>,
    /// The reader of an `INSERT ... SELECT` source the engine drives, kept
    /// between steps in a block of the statement arena's retained tail.
    driven: Option<super::KeptDriven>,
    /// The source rows the driven reader has read, so a reader opened again
    /// (after its statement memory moved) skips them.
    read: usize,
    rows: crate::mem::arena::RetainedList<ProducedRow>,
    /// The region of the step that found the query's end.
    end: Option<StepRegion>,
}

/// What a reader of a data-modifying `WITH` query finds at one position.
pub(crate) enum ProducedRead<'q> {
    Row(&'q [u8]),
    End,
}

/// What a scan needs to run a deferred ordinary `WITH` query.
#[derive(Clone, Copy)]
pub(crate) struct DeferredCteRead<'r, 'a> {
    pub storage: &'r Storage,
    pub txid: u32,
    pub params: &'r [Datum<'a>],
    pub sequences: Option<&'r dyn super::eval::SequenceAccess>,
    /// The row around the query that reads the `WITH` query. Only its
    /// routine variables are visible inside the `WITH` query.
    pub outer: Option<&'r dyn ColumnLookup<'a>>,
}

/// The tuplestore a deferred ordinary `WITH` query's readers share, as
/// PostgreSQL's `CTE Scan`s share their query's tuplestore: rows are run on
/// demand and appended once, and each reader keeps its own position. It
/// lives in the statement arena's persistent tail, which per-row rewinds
/// cannot reclaim; only an arena reset does, and that needs the arena's
/// unique borrow.
#[derive(Clone, Copy)]
struct DeferredCteStore<'a> {
    owner: usize,
    /// `rows[..count]` of a persistent array of `capacity` entries, grown
    /// geometrically; a replaced array stays valid for readers holding it.
    rows: *mut &'a [u8],
    capacity: usize,
    count: usize,
    /// A run reached the query's end, so `rows[..count]` is every row.
    done: bool,
    /// Runs of the query in progress: a reader inside one run's row can
    /// read further than that run has gone.
    producing: usize,
    /// For a correlated query, the scope build whose enclosing row the
    /// stored rows were run with.
    generation: u64,
    /// How rows past `rows[..count]` are run.
    run: DeferredRun<'a>,
    /// Analysis of this producer's stored rows, independent of how each
    /// consumer scans, rescans or stops.
    measured: Option<(instrument::BlockId, postgres_memory::Tuplestore)>,
}

impl<'a> DeferredCteStore<'a> {
    fn cleared(mut self, run: DeferredRun<'a>) -> Self {
        self.count = 0;
        self.done = false;
        self.run = run;
        if let Some((block, _)) = self.measured {
            let usage = postgres_memory::Tuplestore::new();
            let (disk, bytes) = usage.finish();
            instrument::cte_stored(block, instrument::StoredSpace { disk, bytes });
            self.measured = Some((block, usage));
        }
        self
    }
}

/// How a deferred query's store runs the rows its readers read past.
#[derive(Clone, Copy)]
enum DeferredRun<'a> {
    /// Decided when a reader first reads past the stored rows.
    Undecided,
    /// A run pushes rows to its reader ([`run_deferred_cte`]), from the
    /// query's first row each time.
    Pushed,
    /// The query's first read ran it whole: a set operation other than
    /// `UNION ALL`, whose PostgreSQL plan reads both inputs whole before its
    /// first row.
    Whole,
    /// A producer that pauses between rows runs the query once
    /// ([`DeferredProducer`]); it lives in the store's arena, which drops it.
    Pulled(*mut DeferredProducer<'a>),
    Values(crate::mem::arena::ArenaHandle<DeferredValues<'a>>),
}

impl<'a> DeferredRun<'a> {
    fn values(rows: setops::ValuesRows<'a>, owner: &'a Arena) -> Result<Self, SqlError> {
        owner
            .retain(DeferredValues::new(rows))
            .map(Self::Values)
            .map_err(|_| arena_full())
    }

    fn resumable(self) -> bool {
        matches!(self, Self::Pulled(_) | Self::Values(_))
    }

    fn close(self) {
        if let Self::Pulled(producer) = self {
            // SAFETY: the producer lives in the store's arena, and its
            // current row has returned before the store closes it.
            unsafe { &mut *producer }.close();
        }
    }

    fn restart(self, owner: &'a Arena) -> Result<Self, SqlError> {
        self.close();
        match self {
            Self::Values(handle) => {
                let values = owner.retained(handle).ok_or_else(inactive_pending_call)?;
                owner
                    .replace_retained(handle, DeferredValues::new(values.rows))
                    .then_some(self)
                    .ok_or_else(inactive_pending_call)
            }
            _ => Ok(Self::Undecided),
        }
    }
}

/// One run of a VALUES list. Its source position includes the rows an
/// OFFSET evaluates and skips before the store receives its first row.
#[derive(Clone, Copy)]
struct DeferredValues<'a> {
    rows: setops::ValuesRows<'a>,
    window: Option<(usize, usize)>,
    next: usize,
    /// Bounds or a row can hand off a routine call before advancing.
    resume: Option<PulledCheckpoint>,
}

impl<'a> DeferredValues<'a> {
    fn new(rows: setops::ValuesRows<'a>) -> Self {
        Self {
            rows,
            window: None,
            next: 0,
            resume: None,
        }
    }

    fn next_row(
        &mut self,
        arena: &'a Arena,
        owner: &'a Arena,
        read: DeferredCteRead<'_, 'a>,
    ) -> Result<Option<&'a [u8]>, SqlError> {
        let _branch = instrument::enter(instrument::Segment::Branch(0));
        let limit = instrument::node(instrument::Role::Limit);
        let values = instrument::node(instrument::Role::Values);
        let _limit = limit.step();
        loop {
            check_timeout()?;
            if self.window.is_some_and(|(_, end)| self.next == end) {
                return Ok(None);
            }
            let start = match self.resume.take() {
                Some(start) => {
                    start.restore()?;
                    start
                }
                None => PulledCheckpoint::capture()?,
            };
            let mark = arena.mark();
            let row = if let Some((first, _)) = self.window {
                let _scan = values.step();
                self.rows
                    .row(self.next, self.next >= first, arena, owner, read)
                    .inspect(|_| {
                        self.next += 1;
                        values.row();
                    })
            } else {
                self.rows.window(arena, read, read.outer).map(|window| {
                    self.window = Some(window);
                    None
                })
            };
            // SAFETY: only the persistently encoded row escapes.
            unsafe { arena.rewind_to(mark) };
            if let Some(row) = continue_pulled_step(row, start, &mut self.resume)? {
                limit.row();
                return Ok(Some(row));
            }
        }
    }
}

/// The one run of a deferred query, paused between the rows its readers
/// pulled, as PostgreSQL's executor keeps a `CTE Scan`'s query plan between
/// fetches: every reader past the stored rows continues it, so each row is
/// computed once, when a reader first needs it. Each query of a `UNION ALL`
/// is a retained reader in its own block of the arena's persistent tail,
/// read in turn as PostgreSQL's Append reads them.
struct DeferredProducer<'a> {
    /// The queries not yet finished, first the one being read; each with
    /// the block its reader lives in.
    readers: crate::mem::arena::OwnedArenaSlice<'a, Option<ProducerReader<'a>>>,
    next: usize,
    appended: bool,
    /// An unmaterialized sort rewinds its output for the next comparison.
    keep_sorted_input: bool,
    /// The query's column types, which each query's values are converted
    /// to; kept in the persistent tail, as everything the producer holds.
    target: &'a [ColType],
    /// The step that paused, and the invocation log position it started at.
    resume: Option<(PulledStep, PulledCheckpoint)>,
}

struct ProducerReader<'a> {
    select: RetainedSelect<'a>,
    block: &'a Arena,
}

/// Expression evaluation can pause after both a routine call and a journaled
/// effect such as nextval. Both inputs must resume at the same step boundary.
#[derive(Clone, Copy)]
struct PulledCheckpoint {
    invocation: Option<InvocationPosition>,
    replay: Option<super::sequence::StatementReplayStart>,
}

impl PulledCheckpoint {
    fn capture() -> Result<Self, SqlError> {
        Ok(Self {
            invocation: active_invocation_position(),
            replay: super::sequence::begin_replay_cursor()?,
        })
    }

    fn restore(self) -> Result<(), SqlError> {
        seek_active_invocations(self.invocation)?;
        super::sequence::rewind_replay_cursor(self.replay)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PulledStep {
    Bounds,
    Input,
    Output,
}

/// The fixed bytes a producer's query reader holds besides each scanned
/// table's read position: its plan, scope and current row.
const DEFERRED_PRODUCER_HEADROOM: usize = 64 << 10;
/// Scratch used to measure a chosen join plan before allocating its reader.
const DEFERRED_JOIN_PLANNING_BYTES: usize = 256 << 10;

impl<'a> DeferredProducer<'a> {
    /// Drops every reader, returning their leases and read positions.
    fn close(&mut self) {
        self.readers.fill_with(|| None);
        self.next = self.readers.len();
        self.resume = None;
    }

    /// Runs the next row and gives its encoded image to the store. Only the
    /// bytes the store copies survive the row's scratch rewind.
    fn next_row_with<T>(
        &mut self,
        arena: &'a Arena,
        read: DeferredCteRead<'_, 'a>,
        mut scratch: crate::storage::CursorScratch<'_>,
        mut keep: impl FnMut(&[u8]) -> Result<T, SqlError>,
    ) -> Result<Option<T>, SqlError> {
        let _counts = instrument::producer_counts(true);
        let append = if self.appended {
            instrument::node(instrument::Role::SetOperation(0))
        } else {
            instrument::Node::NONE
        };
        let _append = append.step();
        while self.next < self.readers.len() {
            let _branch = self
                .appended
                .then(|| instrument::enter(instrument::Segment::Branch(self.next as u16)));
            let ProducerReader { select, block } = self.readers[self.next]
                .as_mut()
                .expect("an unfinished query keeps its reader");
            let mark = arena.mark();
            let row = pulled_row(
                select,
                block,
                self.target,
                &mut self.resume,
                arena,
                read,
                scratch.reborrow(),
            )
            .and_then(|row| row.map(&mut keep).transpose());
            // SAFETY: the callback keeps its own copy of an emitted row.
            unsafe { arena.rewind_to(mark) };
            match row? {
                Some(row) => {
                    append.row();
                    return Ok(Some(row));
                }
                None => {
                    if !self.keep_sorted_input {
                        self.readers[self.next] = None;
                    }
                    self.next += 1;
                }
            }
        }
        Ok(None)
    }

    fn rewind_sorted(&mut self) -> Result<bool, SqlError> {
        let [Some(ProducerReader { select, block })] = &mut self.readers[..] else {
            return Ok(false);
        };
        if !select.rewind_sort_output(block)? {
            return Ok(false);
        }
        self.keep_sorted_input = true;
        self.next = 0;
        self.resume = None;
        Ok(true)
    }
}

/// One row of a pulled query's reader, filtered, projected, converted to the
/// query's column types and encoded in scratch. A row whose evaluation hands
/// a call off or waits for storage stays prepared in `resume`.
fn pulled_row<'a>(
    reader: &mut RetainedSelect<'a>,
    block: &'a Arena,
    target: &[ColType],
    resume: &mut Option<(PulledStep, PulledCheckpoint)>,
    arena: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
    mut scratch: crate::storage::CursorScratch<'_>,
) -> Result<Option<&'a [u8]>, SqlError> {
    let storage = read.storage;
    let limit = instrument::node(instrument::Role::Limit);
    let _limit = limit.step();
    loop {
        check_timeout()?;
        let (step, start) = match resume.take() {
            Some((step, start)) => {
                start.restore()?;
                (step, start)
            }
            None => (PulledStep::Bounds, PulledCheckpoint::capture()?),
        };
        let (step, start) = if step == PulledStep::Bounds {
            continue_pulled_step(
                reader.start_pulled_input(read, block, arena),
                (step, start),
                resume,
            )?;
            (PulledStep::Input, PulledCheckpoint::capture()?)
        } else {
            (step, start)
        };
        let start = if step == PulledStep::Input {
            let prepared = continue_pulled_step(
                reader.prepare_statement_row(
                    storage,
                    read.txid,
                    crate::sql::datetime::now_micros(),
                    block,
                    scratch.reborrow(),
                    arena,
                    read.params,
                    read.sequences,
                ),
                (step, start),
                resume,
            )?;
            if !prepared {
                return Ok(None);
            }
            PulledCheckpoint::capture()?
        } else {
            start
        };
        if let Some(row) = continue_pulled_step(
            pulled_row_values(reader, block, target, arena, read),
            (PulledStep::Output, start),
            resume,
        )? {
            limit.row();
            return Ok(Some(row));
        }
    }
}

fn continue_pulled_step<T, P>(
    result: Result<T, SqlError>,
    position: P,
    resume: &mut Option<P>,
) -> Result<T, SqlError> {
    result.inspect_err(|error| {
        if error.sqlstate == sqlstate::INTERNAL_ROUTINE_INVOCATION
            || error.sqlstate == sqlstate::INTERNAL_IO_WAIT
        {
            *resume = Some(position);
        }
    })
}

/// [`pulled_row`] for the reader's prepared row: `None` when its filter
/// rejects or its bounds skip it.
fn pulled_row_values<'a>(
    reader: &mut RetainedSelect<'a>,
    block: &'a Arena,
    target: &[ColType],
    arena: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
) -> Result<Option<&'a [u8]>, SqlError> {
    let (storage, txid, params) = (read.storage, read.txid, read.params);
    let mark = arena.mark();
    if !reader.evaluate_statement_predicate(
        storage,
        txid,
        arena,
        params,
        read.sequences,
        None,
        arena,
    )? {
        reader.finish_statement_row(block, false);
        // SAFETY: the rejected row's values were dropped.
        unsafe { arena.rewind_to(mark) };
        return Ok(None);
    }
    let projection = instrument::node(instrument::Role::SortedProjection);
    let _projection = projection.step();
    let mut values = [Datum::Null; MAX_PROJ];
    let mut width = 0usize;
    for index in 0..reader.statement_items_len() {
        for value in reader.evaluate_statement_item(
            index,
            storage,
            txid,
            arena,
            params,
            read.sequences,
            None,
            arena,
        )? {
            let Some(slot) = values.get_mut(width) else {
                return Err(sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "target lists can have at most {} entries",
                    MAX_PROJ
                ));
            };
            *slot = *value;
            width += 1;
        }
    }
    projection.row();
    // LIMIT discards an OFFSET row after its projection has run. Consume
    // the offset only after a projection that can hand off has completed.
    if reader.skip_statement_row() {
        reader.finish_statement_row(block, false);
        // SAFETY: the skipped row's values were dropped.
        unsafe { arena.rewind_to(mark) };
        return Ok(None);
    }
    if width != target.len() {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "each UNION query must have the same number of columns"
        ));
    }
    for (value, &column) in values[..width].iter_mut().zip(target) {
        *value = setops::coerce_set_value(*value, column, arena)?;
    }
    let row = super::exec::encode_projected_pub(&values[..width], arena)?;
    reader.finish_statement_row(block, true);
    Ok(Some(row))
}

/// The queries of a deferred query's `UNION ALL`, in the order PostgreSQL's
/// Append reads them. Stops if a visitor declines a leaf, or the tree has
/// another set operation or a wrapper that orders or bounds it.
fn pulled_queries<'a>(
    tree: &super::ast::SetTree<'a>,
    visit: &mut impl FnMut(&'a Select<'a>) -> bool,
) -> bool {
    match tree {
        super::ast::SetTree::Select(select) => match select.set_body {
            Some(body)
                if select.order_by.is_empty()
                    && select.limit.is_none()
                    && select.offset.is_none()
                    && select.with.is_empty()
                    && select.locking.is_empty() =>
            {
                pulled_queries(body, visit)
            }
            Some(_) => false,
            None => visit(select),
        },
        super::ast::SetTree::Op {
            syntax: crate::sql::ast::SetOperationSyntax::Explicit,
            operator: super::ast::SetOp::Union,
            all: true,
            left,
            right,
        } => pulled_queries(left, visit) && pulled_queries(right, visit),
        super::ast::SetTree::Op { .. } => false,
    }
}

/// Whether the top of a deferred query is a set operation other than
/// `UNION ALL`, which PostgreSQL runs whole before returning its first row.
fn runs_whole(tree: &super::ast::SetTree<'_>) -> bool {
    match tree {
        super::ast::SetTree::Select(select) => select.set_body.is_some_and(|body| {
            select.order_by.is_empty()
                && select.limit.is_none()
                && select.offset.is_none()
                && select.with.is_empty()
                && select.locking.is_empty()
                && runs_whole(body)
        }),
        super::ast::SetTree::Op {
            syntax: crate::sql::ast::SetOperationSyntax::Explicit,
            operator: super::ast::SetOp::Union,
            all: true,
            ..
        } => false,
        super::ast::SetTree::Op { .. } => true,
    }
}

/// Whether a deferred query that is one `SELECT` computes every call its
/// rows make at its first read in PostgreSQL, so running it whole then
/// matches a run paused between rows: a query without `FROM` or an
/// aggregate without `GROUP BY`, whose one row is all it returns, or a
/// sorted one, whose `Sort` reads its whole input first and whose output
/// nothing postpones past the sort (no volatile or set-returning output, no
/// `LIMIT`). A window function returns its rows as they are read, so a
/// query with one runs row by row.
fn reads_whole_at_first_row(tree: &super::ast::SetTree<'_>, storage: &Storage, txid: u32) -> bool {
    let super::ast::SetTree::Select(select) = tree else {
        return false;
    };
    if select.set_body.is_some()
        || !select.with.is_empty()
        || !select.locking.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
        || !select.windows.is_empty()
        || has_set_returning_items(select.items, storage, txid)
    {
        return false;
    }
    fn windowed(expression: &Expr<'_>) -> bool {
        if matches!(expression, Expr::Call { over: Some(_), .. }) {
            return true;
        }
        let mut found = false;
        // The walk itself cannot fail.
        let _ = subquery::walk_children(expression, &mut |child| {
            found = found || windowed(child);
            Ok(())
        });
        found
    }
    let expressions = || {
        select.items.iter().filter_map(|item| match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                Some(*expression)
            }
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => None,
        })
    };
    if expressions().any(|expression| windowed(expression)) {
        return false;
    }
    let one_row = select.from.is_none()
        || (select.group_by.is_empty()
            && select.grouping_sets.is_empty()
            && (select.having.is_some()
                || expressions().any(|expression| {
                    materialize::expression_has_aggregate_use(expression, storage, txid)
                })));
    one_row
        || (!select.order_by.is_empty()
            && !expressions()
                .any(|expression| expression_contains_volatile(expression, storage, txid, false)))
}

/// Whether a deferred query that groups one table, by `GROUP BY` or a plain
/// `DISTINCT`, makes every call at its first row: PostgreSQL's plan hashes
/// the grouping (`HashAggregate`), which reads its whole input, filter,
/// grouping keys and aggregate arguments included, before it returns a
/// group, and nothing it runs per group (`HAVING`, the output list outside
/// keys and aggregates) calls a volatile function or a user routine; or a
/// `DISTINCT` whose keys call a volatile function, which no index orders.
/// Such a query is computed whole at the first read, as that plan computes
/// it.
fn hashed_grouping_reads_whole<'a>(
    tree: &'a super::ast::SetTree<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<bool, SqlError> {
    let super::ast::SetTree::Select(select) = tree else {
        return Ok(false);
    };
    let distinct = select.distinct && select.distinct_on.is_empty();
    if select.set_body.is_some()
        || !select.with.is_empty()
        || !select.locking.is_empty()
        || select.limit.is_some()
        || select.offset.is_some()
        || !select.windows.is_empty()
        || !select.grouping_sets.is_empty()
        || !select.distinct_on.is_empty()
        || select.group_by.is_empty() == !distinct
        || select
            .from
            .as_ref()
            .is_none_or(|from| !from.joins.is_empty())
        || has_set_returning_items(select.items, storage, txid)
    {
        return Ok(false);
    }
    // A plain `DISTINCT` groups by its output list, every item a key. A key
    // that calls a volatile function has no index order to stream, so
    // PostgreSQL hashes or sorts it, either way computing every key before
    // its first row.
    if distinct
        && select.items.iter().any(|item| {
            matches!(item, SelectItem::Expr { expression, .. }
                if expression_contains_volatile(expression, storage, txid, false))
        })
    {
        return Ok(true);
    }
    if !distinct {
        let mut keys = [None; MAX_PROJ];
        if select.group_by.len() > keys.len() {
            return Ok(false);
        }
        for (key, group) in keys.iter_mut().zip(select.group_by) {
            *key = Some(match group {
                Expr::Int(position) => match usize::try_from(*position)
                    .ok()
                    .and_then(|position| position.checked_sub(1))
                    .and_then(|index| select.items.get(index))
                {
                    Some(SelectItem::Expr { expression, .. }) => *expression,
                    _ => return Ok(false),
                },
                key => *key,
            });
        }
        let keys = &keys[..select.group_by.len()];
        for item in select.items {
            let SelectItem::Expr { expression, .. } = item else {
                return Ok(false);
            };
            if calls_per_group(expression, keys, storage, txid) {
                return Ok(false);
            }
        }
        if select
            .having
            .is_some_and(|having| calls_per_group(having, keys, storage, txid))
        {
            return Ok(false);
        }
    }
    let mark = arena.mark();
    let hashed = group::plans_hashed_grouping(storage, txid, select, distinct, arena);
    // SAFETY: the planner's answer is a boolean; nothing keeps its scratch.
    unsafe { arena.rewind_to(mark) };
    hashed
}

/// Whether `expression`, run once per group, calls a volatile function or a
/// user routine outside the grouping `keys` and its aggregates' arguments,
/// which the grouping computed from its input.
fn calls_per_group(
    expression: &Expr<'_>,
    keys: &[Option<&Expr<'_>>],
    storage: &Storage,
    txid: u32,
) -> bool {
    if keys.iter().flatten().any(|key| **key == *expression) {
        return false;
    }
    if let Expr::Call {
        name,
        args,
        over: None,
        ..
    } = expression
        && (expression.is_aggregate()
            || storage.has_aggregate_routine_candidate(name, args.len(), txid))
    {
        return false;
    }
    match expression {
        Expr::Call { name, args, .. }
            if crate::sql::ast::is_volatile_function(name)
                || storage.has_volatile_function_routine_candidate(name, args.len(), txid)
                || storage.has_non_aggregate_routine_candidate(name, args.len(), txid) =>
        {
            return true;
        }
        // A subquery runs per group with calls of its own.
        Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_)
        | Expr::RowSubquery { .. }
        | Expr::InSubquery { .. }
        | Expr::QuantifiedSubquery { .. } => return true,
        _ => {}
    }
    let mut found = false;
    walk_children(expression, &mut |child| {
        found = found || calls_per_group(child, keys, storage, txid);
        Ok(())
    })
    .expect("expression visitor cannot fail");
    found
}

/// The bytes a pulled reader of `select` holds: each scanned table's read
/// position (one record per resident row and saved generation), a join
/// plan's records, its fixed headroom, and whether a single-table scan
/// needs a workspace for assembling saved rows.
fn pulled_query_space<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<(usize, bool)>, SqlError> {
    let positions = |table: usize| {
        crate::storage::RowCursor::position_bytes(
            storage.resident_row_entries(table),
            storage.spill_generation_capacity(table),
        )
    };
    let mark = arena.mark();
    let space = (|| {
        let source = if let Some(table) = subquery::table_list_scan(select, storage, txid) {
            Some(StreamSource::Table {
                table,
                scan_bytes: 0,
                opens_before_read: false,
            })
        } else {
            RetainedSelect::stream_source(
                storage,
                txid,
                select,
                DEFERRED_JOIN_PLANNING_BYTES,
                arena,
                true,
            )?
        };
        let cold_scan = matches!(source,
        Some(StreamSource::Table { table, .. })
        if storage.spill_generation_count(table) > 0);
        let bytes = match source {
            Some(StreamSource::Table {
                table, scan_bytes, ..
            }) => positions(table).and_then(|bytes| bytes.checked_add(scan_bytes)),
            Some(StreamSource::Generated) | None => Some(0),
            Some(StreamSource::Appended {
                tables, plan_bytes, ..
            }) => tables.iter().try_fold(plan_bytes, |total, &table| {
                positions(table).and_then(|bytes| total.checked_add(bytes))
            }),
            Some(StreamSource::Join {
                tables, plan_bytes, ..
            }) => {
                tables.iter().try_fold(plan_bytes, |total, &table| {
                    // Every joined input may hold a decoded row while its
                    // siblings advance. Cold scans can assemble an overflow chain.
                    let row = if storage.spill_generation_count(table) > 0 {
                        crate::store::MAX_ASSEMBLED
                    } else {
                        0
                    };
                    total.checked_add(positions(table)?)?.checked_add(row)
                })
            }
        };
        Ok(bytes
            .and_then(|bytes| Some((bytes.checked_add(DEFERRED_PRODUCER_HEADROOM)?, cold_scan))))
    })();
    // SAFETY: only the byte estimate and cold-read flag leave the probe.
    unsafe { arena.rewind_to(mark) };
    space
}

/// Opens the producer of a deferred query whose every `UNION ALL` query a
/// retained reader runs row by row, each in a block of `arena`'s persistent
/// tail. `None` when one does not: a correlated query, one analysed with
/// names around its statement, another shape the readers do not
/// run, or readers whose read positions the arena cannot hold.
/// The query then pushes its rows, and a read past
/// a stop that would repeat its calls fails. A sort reads its whole input at
/// the first pull, as PostgreSQL's does, and runs the output it postpones
/// as each row is pulled.
fn open_deferred_producer<'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    arena: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
    memory: ProducerMemory,
) -> Result<Option<*mut DeferredProducer<'a>>, SqlError> {
    if deferred.correlated || deferred.enclosed {
        return Ok(None);
    }
    let _cte = instrument::enter_block(deferred.block.child(instrument::Segment::Branch(0)));
    open_query_producer(deferred.tree, arena, arena, read, memory)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProducerMemory {
    Statement,
    PlanBuild,
    Retained,
}

impl ProducerMemory {
    fn lease(
        self,
        storage: &Storage,
        bytes: usize,
    ) -> Result<crate::mem::lease_pool::MutableSlice<u8>, SqlError> {
        storage
            .plan_build()
            .lease(bytes)
            .map_err(|error| match self {
                Self::Retained => sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "retained WITH input exceeds plan_build_bytes: {}",
                    error
                )
                .plan_build_exhausted(),
                _ => quantified_store::pool_full(error),
            })
    }
}

fn open_query_producer<'a>(
    tree: &'a super::ast::SetTree<'a>,
    arena: &'a Arena,
    owner: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
    memory: ProducerMemory,
) -> Result<Option<*mut DeferredProducer<'a>>, SqlError> {
    if !owner.keeps_finalized() {
        return Ok(None);
    }
    let _counts = instrument::producer_counts(true);
    let mark = arena.mark();
    let opened = (|| {
        let mut queries = crate::mem::arena::ArenaList::new(arena);
        if !pulled_queries(tree, &mut |query| queries.push(query).is_ok()) {
            return Ok(None);
        }
        open_pulled_queries(tree, queries.as_slice(), arena, owner, read, memory)
    })();
    // SAFETY: the source list and planned sizes are scratch. The reader
    // owns the metadata it keeps in the statement's persistent tail.
    unsafe { arena.rewind_to(mark) };
    opened
}

fn open_pulled_queries<'a>(
    tree: &'a super::ast::SetTree<'a>,
    queries: &[&'a Select<'a>],
    arena: &'a Arena,
    owner: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
    memory: ProducerMemory,
) -> Result<Option<*mut DeferredProducer<'a>>, SqlError> {
    if queries.len() > u16::MAX as usize + 1 {
        return Ok(None);
    }
    let appended =
        !matches!(tree, super::ast::SetTree::Select(select) if select.set_body.is_none());
    let (storage, txid) = (read.storage, read.txid);
    let sizes = arena
        .alloc_slice_with(queries.len(), |_| 0usize)
        .map_err(|_| arena_full())?;
    let mut cold_scan = false;
    for (size, &query) in sizes.iter_mut().zip(queries) {
        let space = {
            let _planning = instrument::suspend();
            pulled_query_space(query, storage, txid, arena)?
        };
        let Some((bytes, cold)) = space else {
            return Ok(None);
        };
        *size = bytes;
        cold_scan |= cold;
    }
    let input_bytes = crate::store::MAX_ASSEMBLED + DEFERRED_PRODUCER_HEADROOM;
    if matches!(memory, ProducerMemory::Statement)
        && sizes
            .iter()
            .try_fold(if cold_scan { input_bytes } else { 0 }, |total, &size| {
                total.checked_add(size)
            })
            .is_none_or(|total| total > owner.remaining())
    {
        return Ok(None);
    }
    // The producer outlives the reader that opens it, whose scratch the
    // rewinds between its rows reclaim: the types it converts every later
    // row to are kept in the persistent tail.
    let target = {
        let mark = arena.mark();
        let described =
            setops::set_body_columns(storage, txid, tree, arena, None).map(|(columns, _)| {
                let mut types = [ColType::Bool; MAX_PROJ];
                types[..columns.len()].copy_from_slice(columns);
                (types, columns.len())
            });
        // SAFETY: the description's scratch is copied out above.
        unsafe { arena.rewind_to(mark) };
        let (types, width) = described?;
        owner
            .alloc_persistent_slice_with(width, |index| types[index])
            .map_err(|_| arena_full())?
    };
    let mut readers = owner
        .alloc_owned_slice_with(queries.len(), |_| None)
        .map_err(|_| arena_full())?;
    for (index, &query) in queries.iter().enumerate() {
        let _branch =
            appended.then(|| instrument::enter(instrument::Segment::Branch(index as u16)));
        let block = match memory {
            ProducerMemory::Statement => {
                // These blocks stay in the tail until the arena resets.
                let Ok(block) = owner.alloc_persistent_block(sizes[index]) else {
                    return Ok(None);
                };
                block
            }
            ProducerMemory::PlanBuild | ProducerMemory::Retained => {
                let backing = memory.lease(storage, sizes[index])?;
                owner
                    .keep_leased_block("quantified input reader", backing)
                    .map_err(|_| arena_full())?
            }
        };
        let mark = arena.mark();
        let opened = RetainedSelect::open_pulled_query(
            storage,
            txid,
            query,
            read.params,
            block,
            arena,
            if memory == ProducerMemory::Retained {
                ProducerMemory::Retained
            } else {
                ProducerMemory::Statement
            },
        );
        // SAFETY: planning keeps nothing the reader holds in `arena`.
        unsafe { arena.rewind_to(mark) };
        match opened? {
            Some(select) => readers[index] = Some(ProducerReader { select, block }),
            _ => return Ok(None),
        }
    }
    // Only the current branch can have a pending row. Ordinary CTEs keep
    // that workspace with their statement so opening one from a sort does
    // not consume the leases the sort needs to finish.
    let input_rows = match memory {
        ProducerMemory::Statement if cold_scan => {
            let Ok(block) = owner.alloc_persistent_block(input_bytes) else {
                return Ok(None);
            };
            Some(block)
        }
        ProducerMemory::PlanBuild | ProducerMemory::Retained
            if cold_scan
                || matches!(memory, ProducerMemory::PlanBuild)
                    && queries.iter().any(|query| {
                        query
                            .from
                            .as_ref()
                            .is_some_and(|from| from.joins.is_empty())
                    }) =>
        {
            let backing = memory.lease(storage, input_bytes)?;
            Some(
                owner
                    .keep_leased_block("pulled input row", backing)
                    .map_err(|_| arena_full())?,
            )
        }
        _ => None,
    };
    if let Some(input_rows) = input_rows {
        for reader in readers.iter_mut().flatten() {
            reader.select.share_pulled_input_rows(input_rows);
        }
    }
    let producer = owner
        .alloc_finalized(DeferredProducer {
            readers,
            next: 0,
            appended,
            keep_sorted_input: false,
            target,
            resume: None,
        })
        .map_err(|_| arena_full())?;
    Ok(Some(core::ptr::from_mut(producer)))
}

/// Row `index` of a deferred query a producer runs, running the rows before
/// it that no reader read yet; `None` past its last row. A row that hands a
/// routine call off stays the next one to run; any other failure ends the
/// run: the next read runs the query again from its first row, as the
/// attempt that failed is abandoned.
fn pulled_deferred_row<'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    store: DeferredCteStoreRef<'a>,
    index: usize,
    arena: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
    scratch: crate::storage::CursorScratch<'_>,
) -> Result<Option<&'a [u8]>, SqlError> {
    let variables = read.outer.map(super::eval::RoutineVariables);
    let mut shadowed = None;
    let outer = deferred_cte_outer(deferred, read.outer, &variables, &mut shadowed);
    let block = if matches!(store.get().run, DeferredRun::Pulled(_)) {
        deferred.block.child(instrument::Segment::Branch(0))
    } else {
        deferred.block
    };
    let _cte = instrument::enter_block(block);
    let _counted = instrument::producer_counts(true);
    pulled_stored_row(
        store,
        index,
        arena,
        arena,
        DeferredCteRead { outer, ..read },
        deferred.name,
        scratch,
    )
}

/// Continues a shared producer until its store contains the requested row.
fn pulled_stored_row<'a>(
    store: DeferredCteStoreRef<'a>,
    index: usize,
    arena: &'a Arena,
    owner: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
    name: &str,
    mut scratch: crate::storage::CursorScratch<'_>,
) -> Result<Option<&'a [u8]>, SqlError> {
    loop {
        if let Some(row) = store.rows().get(index) {
            return Ok(Some(*row));
        }
        let current = store.get();
        if current.done {
            return Ok(None);
        }
        if current.producing != 0 {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "query \"{}\" was read while it ran a row",
                name
            ));
        }
        store.set(DeferredCteStore {
            producing: 1,
            ..current
        });
        let row = {
            let _run = DeferredCteRun { store: Some(store) };
            match current.run {
                DeferredRun::Pulled(producer) => {
                    // SAFETY: the producer lives in the store's arena, and the
                    // producing flag keeps a reader from borrowing it again.
                    unsafe { &mut *producer }.next_row_with(
                        arena,
                        read,
                        scratch.reborrow(),
                        |row| {
                            owner
                                .alloc_persistent_slice_with(row.len(), |index| row[index])
                                .map(|bytes| &*bytes)
                                .map_err(|_| arena_full())
                        },
                    )
                }
                DeferredRun::Values(handle) => {
                    let mut values = owner.retained(handle).ok_or_else(inactive_pending_call)?;
                    let row = values.next_row(arena, owner, read);
                    if !owner.replace_retained(handle, values) {
                        return Err(inactive_pending_call());
                    }
                    row
                }
                _ => unreachable!("a pulled row needs a resumable producer"),
            }
        };
        let row = row.and_then(|row| {
            if let Some(row) = row {
                store.push(row, owner)?;
            }
            Ok(row)
        });
        match row {
            Ok(Some(_)) => {}
            Ok(None) => {
                current.run.close();
                let mut current = store.get();
                current.done = true;
                store.set(current);
            }
            // A wait keeps the prepared row and the prefix already read.
            Err(error)
                if error.sqlstate == sqlstate::INTERNAL_ROUTINE_INVOCATION
                    || error.sqlstate == sqlstate::INTERNAL_IO_WAIT =>
            {
                return Err(error);
            }
            Err(error) => {
                let current = store.get();
                store.set(current.cleared(current.run.restart(owner)?));
                return Err(error);
            }
        }
    }
}

/// How the store's rows past those it holds are run, deciding it at the
/// first read past them.
fn deferred_run<'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    store: DeferredCteStoreRef<'a>,
    arena: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
    memory: ProducerMemory,
) -> Result<DeferredRun<'a>, SqlError> {
    let current = store.get();
    if !matches!(current.run, DeferredRun::Undecided) {
        return Ok(current.run);
    }
    let values = if let super::ast::SetTree::Select(select) = deferred.tree {
        let _cte = instrument::enter_block(deferred.block);
        let variables = read.outer.map(super::eval::RoutineVariables);
        let mut shadowed = None;
        let outer = deferred_cte_outer(deferred, read.outer, &variables, &mut shadowed);
        setops::ValuesRows::open(select, read.storage, read.txid, arena, arena, outer)?
    } else {
        None
    };
    // A query without calls to repeat runs again without notice, so it is
    // only read whole where PostgreSQL's plan reads it whole.
    let repeats_calls = deferred.volatile || deferred.calls_routines;
    let reads_whole =
        repeats_calls && reads_whole_at_first_row(deferred.tree, read.storage, read.txid);
    // Ordering by the group keys can be supplied by GroupAggregate itself.
    // Try that retained path before the whole-query path for a final sort.
    let may_pull_groups = matches!(deferred.tree, super::ast::SetTree::Select(select)
        if !select.group_by.is_empty());
    let run = if let Some(rows) = values {
        DeferredRun::values(rows, arena)?
    } else if runs_whole(deferred.tree)
        || (reads_whole && !may_pull_groups)
        || (repeats_calls
            && hashed_grouping_reads_whole(deferred.tree, read.storage, read.txid, arena)?)
    {
        DeferredRun::Whole
    } else {
        match open_deferred_producer(deferred, arena, read, memory)? {
            Some(producer) => DeferredRun::Pulled(producer),
            None if reads_whole => DeferredRun::Whole,
            None => DeferredRun::Pushed,
        }
    };
    store.set(DeferredCteStore { run, ..store.get() });
    Ok(run)
}

/// The single mutable store of a deferred query. Each access copies the
/// store in or out, so no reference into it outlives a call.
#[derive(Clone, Copy)]
struct DeferredCteStoreRef<'a>(*mut DeferredCteStore<'a>);

impl<'a> DeferredCteStoreRef<'a> {
    fn new(
        arena: &'a Arena,
        run: DeferredRun<'a>,
        block: Option<instrument::BlockId>,
    ) -> Result<Self, SqlError> {
        let measured = block
            .filter(|_| instrument::active())
            .map(|block| (block, postgres_memory::Tuplestore::new()));
        let store = arena
            .alloc_persistent_slice_with(1, |_| DeferredCteStore {
                owner: core::ptr::from_ref(arena) as usize,
                rows: core::ptr::null_mut(),
                capacity: 0,
                count: 0,
                done: false,
                producing: 0,
                generation: 0,
                run,
                measured,
            })
            .map_err(|_| arena_full())?;
        Ok(Self(core::ptr::from_mut(&mut store[0])))
    }

    fn get(self) -> DeferredCteStore<'a> {
        // SAFETY: the address names the persistent store `deferred_cte_store`
        // allocated, which lives until the arena resets.
        unsafe { *self.0 }
    }

    fn set(self, store: DeferredCteStore<'a>) {
        // SAFETY: as in `get`; no reference into the store is live.
        unsafe { self.0.write(store) }
    }

    fn rows(self) -> &'a [&'a [u8]] {
        let store = self.get();
        if store.count == 0 {
            return &[];
        }
        // SAFETY: entries below `count` were written before `count` grew and
        // are never rewritten; arrays live in the persistent tail.
        unsafe { core::slice::from_raw_parts(store.rows, store.count) }
    }

    fn push(self, row: &'a [u8], arena: &'a Arena) -> Result<(), SqlError> {
        let mut store = self.get();
        if store.count == store.capacity {
            let capacity = (store.capacity * 2).max(16);
            let previous = self.rows();
            let grown = arena
                .alloc_persistent_slice_with(capacity, |index| {
                    previous.get(index).copied().unwrap_or(&[])
                })
                .map_err(|_| arena_full())?;
            store.rows = grown.as_mut_ptr();
            store.capacity = capacity;
        }
        // SAFETY: `count < capacity`, and no reader counts this entry yet.
        unsafe { store.rows.add(store.count).write(row) };
        store.count += 1;
        if let Some((block, usage)) = &mut store.measured {
            usage.put(postgres_memory::projected_tuple_len(None, row, None));
            let (disk, bytes) = usage.finish();
            instrument::cte_stored(*block, instrument::StoredSpace { disk, bytes });
        }
        self.set(store);
        Ok(())
    }
}

/// Ends a run of a deferred query, also when it fails.
struct DeferredCteRun<'a> {
    store: Option<DeferredCteStoreRef<'a>>,
}

impl Drop for DeferredCteRun<'_> {
    fn drop(&mut self) {
        if let Some(store) = self.store {
            let mut current = store.get();
            current.producing -= 1;
            store.set(current);
        }
    }
}

/// A dry run (such as CREATE TABLE AS counting its rows first) previews
/// sequence values; the run that consumes them must evaluate again, so it
/// shares no rows.
fn deferred_cte_dry_run(read: DeferredCteRead<'_, '_>) -> bool {
    read.sequences
        .is_some_and(|sequences| !sequences.has_effects())
}

/// Whether a run of a deferred query reached its end, so its store holds
/// every row and reading it runs none of its calls.
pub(crate) fn deferred_cte_finished(deferred: super::ast::DeferredCteQuery<'_>) -> bool {
    let saved = deferred.rows.load(core::sync::atomic::Ordering::Relaxed);
    // SAFETY: a saved address names the persistent store `deferred_cte_store`
    // allocated, which lives until its arena resets.
    saved != 0
        && DeferredCteStoreRef(saved as *mut DeferredCteStore<'_>)
            .get()
            .done
}

/// Creates the store of a deferred query in `arena` before any reader
/// reads it, so a reader through another arena fails instead of keeping
/// its own store.
pub(crate) fn prepare_deferred_cte_store<'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    deferred_cte_store(deferred, arena).map(|_| ())
}

fn deferred_cte_store<'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    arena: &'a Arena,
) -> Result<DeferredCteStoreRef<'a>, SqlError> {
    let owner = core::ptr::from_ref(arena) as usize;
    let saved = deferred.rows.load(core::sync::atomic::Ordering::Relaxed);
    if saved != 0 {
        let store = DeferredCteStoreRef(saved as *mut DeferredCteStore<'a>);
        if store.get().owner != owner {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a WITH query was read outside the statement memory that ran it"
            ));
        }
        return Ok(store);
    }
    let store = DeferredCteStoreRef::new(arena, DeferredRun::Undecided, Some(deferred.block))?;
    deferred
        .rows
        .store(store.0 as usize, core::sync::atomic::Ordering::Relaxed);
    Ok(store)
}

/// Starts a correlated deferred query over for `run` (a run of the subquery
/// holding it, or a scope build of a reader that inlines it), as PostgreSQL
/// rescans a CTE whose parameters changed: rows stored for an earlier run
/// ran with another enclosing row. References in one run share its rows.
/// The store, and the arrays it grew, are reused.
pub(crate) fn restart_correlated_cte<'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    run: u64,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let store = deferred_cte_store(deferred, arena)?;
    let current = store.get();
    if current.generation == run {
        return Ok(());
    }
    if current.producing != 0 {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "WITH query \"{}\" was started again while it ran",
            deferred.name
        ));
    }
    let mut restarted = current.cleared(current.run.restart(arena)?);
    restarted.generation = run;
    store.set(restarted);
    Ok(())
}

/// The lookup a deferred query's names read beyond its own FROM items: the
/// reader's enclosing row for a correlated query, past the query levels
/// between the reader and the query's own level for the names they answer
/// too, otherwise only the routine variables around the statement.
fn deferred_cte_outer<'r, 'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    outer: Option<&'r dyn ColumnLookup<'a>>,
    variables: &'r Option<super::eval::RoutineVariables<'r, 'a>>,
    shadowed: &'r mut Option<super::eval::ShadowedEnclosing<'r, 'a>>,
) -> Option<&'r dyn ColumnLookup<'a>> {
    if deferred.correlated {
        super::eval::ShadowedEnclosing::wrap(outer, deferred.shadowed(), shadowed)
    } else {
        variables
            .as_ref()
            .map(|variables| variables as &dyn ColumnLookup<'a>)
    }
}

/// Runs a deferred query from its first row, passing `visit` each row at
/// or past `from` with its position, until `visit` returns false (then
/// `Ok(false)`) or the query ends. With a store, rows past the stored ones
/// are appended as they are run.
fn run_deferred_cte<'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    store: Option<DeferredCteStoreRef<'a>>,
    from: usize,
    arena: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
    visit: &mut dyn FnMut(usize, &'a [u8]) -> Result<bool, SqlError>,
) -> Result<bool, SqlError> {
    let mut rerun = false;
    if let Some(store) = store {
        let mut current = store.get();
        rerun = current.count > 0 || current.producing > 0;
        // Rows a run already returned are run again before new ones, which
        // a volatile query would evaluate differently, and whose routine
        // bodies would send their notices again.
        if rerun && (deferred.volatile || deferred.calls_routines) {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "WITH query \"{}\" calls a {} and is read past the rows an earlier read of it stopped at",
                deferred.name,
                if deferred.volatile {
                    "volatile function"
                } else {
                    "user-defined function"
                }
            ));
        }
        current.producing += 1;
        store.set(current);
    }
    let _run = DeferredCteRun { store };
    // The reader's own nodes count in its block, not the query's.
    let reader_block = instrument::current_block();
    let _cte = instrument::enter_block(deferred.block);
    let counted = instrument::producer_counts(false);
    let _rerun = rerun.then(instrument::rerun);
    let variables = read.outer.map(super::eval::RoutineVariables);
    let mut shadowed = None;
    let outer = deferred_cte_outer(deferred, read.outer, &variables, &mut shadowed);
    let mut position = 0usize;
    // `visit` stopped reading, or another run inside its row went further
    // than this one, whose reader then reads on from the store.
    let mut stopped = false;
    let mut overtaken = false;
    let result = setops::stream_set_body(
        read.storage,
        read.txid,
        deferred.tree,
        arena,
        read.params,
        read.sequences,
        outer,
        &mut |row| {
            check_timeout()?;
            let this = position;
            position += 1;
            let row = match store {
                Some(store) => {
                    let stored = store.rows();
                    if this < stored.len() {
                        // Another run stored it first; runs of a query
                        // without volatile calls return the same rows.
                        stored[this]
                    } else {
                        store.push(row, arena)?;
                        row
                    }
                }
                None => row,
            };
            if this < from {
                return Ok(());
            }
            let keep = {
                let _reader = instrument::enter_block(reader_block);
                let _counts = counted.consumer();
                let _counted = instrument::outside_rerun();
                visit(this, row)?
            };
            if !keep {
                stopped = true;
            } else if store.is_some_and(|store| store.rows().len() > position) {
                overtaken = true;
            } else {
                return Ok(());
            }
            Err(sql_err!(
                sqlstate::INTERNAL_QUERY_CONSUMER_COMPLETE,
                "WITH query reader completed"
            ))
        },
    );
    match result {
        Err(error)
            if (stopped || overtaken)
                && error.sqlstate == sqlstate::INTERNAL_QUERY_CONSUMER_COMPLETE =>
        {
            Ok(!stopped)
        }
        Err(error) => {
            // The attempt that failed is abandoned; a later one runs the
            // query again from its first row, as it ran nothing.
            if let Some(store) = store {
                let current = store.get();
                store.set(current.cleared(DeferredRun::Undecided));
            }
            Err(error)
        }
        Ok(()) => {
            if let Some(store) = store {
                let mut current = store.get();
                current.done = true;
                store.set(current);
            }
            Ok(true)
        }
    }
}

/// Reads a deferred ordinary `WITH` query as PostgreSQL's `CTE Scan` reads
/// its query's tuplestore: the stored rows first, then rows run on demand,
/// so a reader that stops (a `LIMIT`) leaves the query's later rows unrun.
/// Returns false once `visit` does.
pub(crate) fn scan_deferred_cte<'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    arena: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
    visit: &mut dyn FnMut(usize, &'a [u8]) -> Result<bool, SqlError>,
) -> Result<bool, SqlError> {
    if deferred_cte_dry_run(read) {
        return run_deferred_cte(deferred, None, 0, arena, read, visit);
    }
    let store = deferred_cte_store(deferred, arena)?;
    if !store.get().done {
        match deferred_run(deferred, store, arena, read, ProducerMemory::Statement)? {
            DeferredRun::Pulled(_) | DeferredRun::Values(_) => {
                let mut index = 0usize;
                let finished = loop {
                    let Some(row) = pulled_deferred_row(
                        deferred,
                        store,
                        index,
                        arena,
                        read,
                        crate::storage::CursorScratch::Statement,
                    )?
                    else {
                        break true;
                    };
                    check_timeout()?;
                    if !visit(index, row)? {
                        break false;
                    }
                    index += 1;
                };
                return Ok(finished);
            }
            DeferredRun::Whole if store.get().count == 0 => {
                // Every row is run, and kept, before the first is read.
                run_deferred_cte(
                    deferred,
                    Some(store),
                    usize::MAX,
                    arena,
                    read,
                    &mut |_, _| Ok(true),
                )?;
            }
            DeferredRun::Undecided | DeferredRun::Pushed | DeferredRun::Whole => {}
        }
    }
    let mut index = 0usize;
    let finished = loop {
        let rows = store.rows();
        while index < rows.len() {
            check_timeout()?;
            if !visit(index, rows[index])? {
                return Ok(false);
            }
            index += 1;
        }
        if store.get().done {
            break true;
        }
        if !run_deferred_cte(deferred, Some(store), index, arena, read, &mut |at, row| {
            index = at + 1;
            visit(at, row)
        })? {
            break false;
        }
    };
    Ok(finished)
}

/// Every row of a deferred ordinary `WITH` query, running the rows no
/// reader pulled yet.
pub(crate) fn read_deferred_cte<'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    arena: &'a Arena,
    query: Option<DeferredCteRead<'_, 'a>>,
) -> Result<&'a [&'a [u8]], SqlError> {
    let Some(query) = query else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a WITH query was read without its statement context"
        ));
    };
    if deferred_cte_dry_run(query) {
        let _cte = instrument::enter_block(deferred.block);
        let variables = query.outer.map(super::eval::RoutineVariables);
        let mut shadowed = None;
        let (rows, _, _) = setops::materialize_set_body_tied(
            query.storage,
            query.txid,
            deferred.tree,
            arena,
            query.params,
            query.sequences,
            deferred_cte_outer(deferred, query.outer, &variables, &mut shadowed),
        )?;
        return Ok(rows);
    }
    let store = deferred_cte_store(deferred, arena)?;
    if !store.get().done {
        scan_deferred_cte(deferred, arena, query, &mut |_, _| Ok(true))?;
    }
    Ok(store.rows())
}

/// Row `index` of a deferred ordinary `WITH` query, for a reader that keeps
/// its own position, as a `CTE Scan` reads its tuplestore: a paused run
/// continues to that row; `None` past the query's last row. A query no
/// producer can pause runs whole at the first read past its stored rows.
fn deferred_cte_row<'a>(
    deferred: super::ast::DeferredCteQuery<'a>,
    index: usize,
    arena: &'a Arena,
    read: DeferredCteRead<'_, 'a>,
    scratch: crate::storage::CursorScratch<'_>,
    memory: ProducerMemory,
) -> Result<Option<&'a [u8]>, SqlError> {
    let store = deferred_cte_store(deferred, arena)?;
    if let Some(row) = store.rows().get(index) {
        return Ok(Some(*row));
    }
    if store.get().done {
        return Ok(None);
    }
    if deferred_run(deferred, store, arena, read, memory)?.resumable() {
        return pulled_deferred_row(deferred, store, index, arena, read, scratch);
    }
    if store.get().count == 0 && store.get().producing == 0 {
        run_deferred_cte(
            deferred,
            Some(store),
            usize::MAX,
            arena,
            read,
            &mut |_, _| Ok(true),
        )?;
        return Ok(store.rows().get(index).copied());
    }
    Err(sql_err!(
        sqlstate::INTERNAL_ERROR,
        "WITH query \"{}\" was read past the rows an unfinished run stored",
        deferred.name
    ))
}

/// Under `EXPLAIN ANALYZE`, records the memory the tuplestore of the `WITH`
/// query run in `block` holds for `rows` (`nodeCtescan.c` stores every row
/// the query returned), which its `CTE Scan`s report.
pub(crate) fn record_cte_storage(block: instrument::BlockId, rows: &[&[u8]]) {
    if !instrument::active() {
        return;
    }
    let mut store = postgres_memory::Tuplestore::new();
    for row in rows {
        store.put(postgres_memory::projected_tuple_len(None, row, None));
    }
    let (disk, bytes) = store.finish();
    instrument::cte_stored(block, instrument::StoredSpace { disk, bytes });
}

/// Ends the attempt of a data-modifying `WITH` query's step at the start of
/// the row after the one it returned, as ModifyTable returns each row to its
/// reader before reading its next source row.
pub(crate) fn producer_yield() -> SqlError {
    with_active_routine_invocations(|context| {
        if let Some((invocations, _)) = context {
            invocations.produced.set(true);
        }
    });
    sql_err!(
        sqlstate::INTERNAL_ROUTINE_INVOCATION,
        "data-modifying WITH query returned its row"
    )
}

/// Reads row `index` of a data-modifying `WITH` query for the running
/// attempt, or makes the query's next step the attempt's pending call.
pub(crate) fn read_write_query_row<'a>(
    source: &super::ast::WriteQuerySource<'_>,
    index: usize,
) -> Result<ProducedRead<'a>, SqlError> {
    with_active_routine_invocations(|context| {
        let Some((invocations, statement_arena)) = context else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "data-modifying WITH query \"{}\" was read outside its statement",
                source.with[source.index].name
            ));
        };
        // The rows live in the statement arena's retained tail, which outlives
        // every reader of the statement.
        let writes_arena: &'a Arena =
            unsafe { &*core::ptr::from_ref(invocations.write_queries_arena(statement_arena)) };
        invocations.read_produced_row(source, index, statement_arena, writes_arena)
    })
}

/// Reads a data-modifying `WITH` query's rows for the running statement
/// attempt, or makes its run the attempt's pending call.
pub(crate) fn read_write_query<'a>(
    source: &super::ast::WriteQuerySource<'a>,
    arena: &'a Arena,
) -> Result<&'a [&'a [u8]], SqlError> {
    with_active_routine_invocations(|context| {
        let Some((invocations, statement_arena)) = context else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "data-modifying WITH query \"{}\" was read outside its statement",
                source.with[source.index].name
            ));
        };
        invocations.resolve_write_query(source, statement_arena, arena)
    })
}

impl PendingRoutineInvocation {
    /// Saves a call's arguments.
    fn capture_arguments(
        values: &[Datum<'_>],
        arena: &Arena,
    ) -> Result<crate::mem::arena::FrozenArenaSliceHandle<u8>, SqlError> {
        let length = super::exec::projected_row_len(values)?;
        let handle = arena.retain_slice_with(length, |_| 0u8).map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "pending routine arguments exceed statement memory"
            )
        })?;
        let mut bytes = arena
            .retained_slice_mut(handle)
            .map_err(|_| inactive_pending_call())?;
        super::exec::encode_projected_into(values, &mut bytes)?;
        drop(bytes);
        arena
            .freeze_retained_slice(handle)
            .map_err(|_| inactive_pending_call())
    }

    pub(crate) fn arguments<'out>(&self, source: &'out Arena) -> Result<&'out [u8], SqlError> {
        source
            .retained_slice(self.arguments)
            .map_err(|_| inactive_pending_call())
    }
}

pub(crate) fn inactive_pending_call() -> SqlError {
    sql_err!(
        sqlstate::INTERNAL_ERROR,
        "pending routine call storage is inactive"
    )
}

pub(super) fn require_routine_call_access(
    storage: &Storage,
    function_oid: i32,
    txid: u32,
    access: super::eval::RoutineCallAccess,
) -> Result<(), SqlError> {
    let role = match access {
        super::eval::RoutineCallAccess::Caller => {
            return storage
                .routine_slot_by_oid(function_oid, txid)
                .map_or(Ok(()), |slot| storage.require_routine_execute(slot, txid));
        }
        super::eval::RoutineCallAccess::Aggregate(aggregate_oid) => {
            let slot = storage
                .routine_slot_by_oid(aggregate_oid, txid)
                .ok_or_else(|| {
                    sql_err!(sqlstate::UNDEFINED_FUNCTION, "aggregate no longer exists")
                })?;
            let routine = storage.routine_for(slot, txid);
            let crate::storage::RoutineKind::Aggregate(aggregate) = routine.kind else {
                return Err(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "bound routine is not an aggregate"
                ));
            };
            if !aggregate.uses_function_oid(function_oid) {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "function is not a bound aggregate component"
                ));
            }
            usize::from(routine.ownership.owner_to(txid))
        }
    };
    let Some(slot) = storage.routine_slot_by_oid(function_oid, txid) else {
        return if super::catalog::builtin_callable_by_oid(function_oid).is_some() {
            Ok(())
        } else {
            Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "aggregate component function no longer exists"
            ))
        };
    };
    if storage.has_object_privilege(
        Storage::routine_access_object(slot),
        role,
        crate::storage::PrivilegeSet::EXECUTE,
        txid,
    ) {
        Ok(())
    } else {
        Err(sql_err!(
            sqlstate::INSUFFICIENT_PRIVILEGE,
            "permission denied for function {}",
            storage.routine_for(slot, txid).name.as_str()
        ))
    }
}

#[derive(Clone, Copy)]
enum RoutineCallResult {
    Scalar(crate::storage::RoutineResult),
    Set(crate::storage::RoutineResult),
    Record { set_returning: bool },
    Table,
}

/// Keep the selected SQL types after values have erased domains and
/// polymorphic bindings. The body is resolved when execution starts, matching
/// PostgreSQL when evaluating an input replaces that body's definition.
type RoutineCallContract<'a> = RoutineSignature<&'a [crate::storage::RoutineArgumentDef]>;
type OwnedRoutineCallContract =
    RoutineSignature<crate::mem::arena::ArenaSliceHandle<crate::storage::RoutineArgumentDef>>;

#[derive(Clone, Copy)]
pub(crate) struct RoutineSignature<Arguments> {
    pub oid: i32,
    arguments: Arguments,
    parameters: Arguments,
    result: RoutineCallResult,
    result_columns: Arguments,
}

impl OwnedRoutineCallContract {
    fn capture(routine: &crate::storage::RoutineDef, arena: &Arena) -> Result<Self, SqlError> {
        let full = || {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "pending routine type contract exceeds statement memory"
            )
        };
        let result = match routine.kind {
            crate::storage::RoutineKind::Function { result } => RoutineCallResult::Scalar(result),
            crate::storage::RoutineKind::SetFunction { result } => RoutineCallResult::Set(result),
            crate::storage::RoutineKind::RecordFunction { set_returning } => {
                RoutineCallResult::Record { set_returning }
            }
            crate::storage::RoutineKind::TableFunction => RoutineCallResult::Table,
            _ => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "pending invocation requires a function result contract"
                ));
            }
        };
        Self::copy_signature(
            routine,
            result,
            |values| {
                arena
                    .retain_slice_with(values.len(), |index| values[index])
                    .map_err(|_| full())
            },
            |parameters| {
                arena
                    .retain_slice_with(parameters.len(), |index| {
                        let parameter = &parameters[index];
                        crate::storage::RoutineArgumentDef {
                            name: parameter.name,
                            ctype: parameter.ctype,
                            user_type: parameter.user_type,
                        }
                    })
                    .map_err(|_| full())
            },
        )
    }

    pub(crate) fn bind(
        &self,
        routine: &mut crate::storage::RoutineDef,
        arena: &Arena,
    ) -> Result<(), SqlError> {
        let arguments = arena
            .retained_slice_mut(self.arguments)
            .map_err(|_| inactive_pending_call())?;
        let parameters = arena
            .retained_slice_mut(self.parameters)
            .map_err(|_| inactive_pending_call())?;
        let result_columns = arena
            .retained_slice_mut(self.result_columns)
            .map_err(|_| inactive_pending_call())?;
        RoutineCallContract {
            oid: self.oid,
            arguments: &arguments,
            parameters: &parameters,
            result: self.result,
            result_columns: &result_columns,
        }
        .bind(routine)
    }
}

impl<Arguments> RoutineSignature<Arguments> {
    fn copy_signature(
        routine: &crate::storage::RoutineDef,
        result: RoutineCallResult,
        mut copy: impl FnMut(&[crate::storage::RoutineArgumentDef]) -> Result<Arguments, SqlError>,
        copy_parameters: impl FnOnce(
            &[crate::storage::RoutineParameterDef],
        ) -> Result<Arguments, SqlError>,
    ) -> Result<Self, SqlError> {
        Ok(Self {
            oid: crate::storage::routine_oid(routine),
            arguments: copy(routine.arguments())?,
            parameters: copy_parameters(routine.parameters())?,
            result,
            result_columns: copy(&routine.result_columns[..routine.result_column_count])?,
        })
    }
}

impl RoutineCallContract<'_> {
    pub(crate) fn bind(&self, routine: &mut crate::storage::RoutineDef) -> Result<(), SqlError> {
        if crate::storage::routine_oid(routine) != self.oid
            || routine.argument_count != self.arguments.len()
            || routine.parameter_count != self.parameters.len()
            || (routine.result_column_count != self.result_columns.len()
                // A column definition list gives a `record` function its
                // result columns.
                && !(routine.result_column_count == 0
                    && matches!(self.result, RoutineCallResult::Record { .. })))
        {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "pending routine identity or result shape changed"
            ));
        }
        routine.arguments[..self.arguments.len()].copy_from_slice(self.arguments);
        for (parameter, captured) in routine.parameters.iter_mut().zip(self.parameters) {
            parameter.ctype = captured.ctype;
            parameter.user_type = captured.user_type;
        }
        routine.kind = match self.result {
            RoutineCallResult::Scalar(result) => crate::storage::RoutineKind::Function { result },
            RoutineCallResult::Set(result) => crate::storage::RoutineKind::SetFunction { result },
            RoutineCallResult::Record { set_returning } => {
                crate::storage::RoutineKind::RecordFunction { set_returning }
            }
            RoutineCallResult::Table => crate::storage::RoutineKind::TableFunction,
        };
        routine.result_columns[..self.result_columns.len()].copy_from_slice(self.result_columns);
        routine.result_column_count = self.result_columns.len();
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RoutineResultShape<'a> {
    Scalar,
    Record(&'a [super::types::RecordField<'a>]),
    Composite {
        creation: crate::storage::TypeCreation,
        width: usize,
    },
}

impl<'a> RoutineResultShape<'a> {
    pub(crate) fn bind(
        routine: &crate::storage::RoutineDef,
        storage: &Storage,
        txid: u32,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        Self::from_contract(
            routine.kind,
            &routine.result_columns[..routine.result_column_count],
            storage,
            txid,
            arena,
        )
    }

    pub(crate) fn from_contract(
        kind: crate::storage::RoutineKind,
        columns: &[crate::storage::RoutineArgumentDef],
        storage: &Storage,
        txid: u32,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        if let Some(ColType::Composite(Some(creation))) = kind.function_result() {
            let definition = storage
                .row_type_definition(creation, txid)?
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "composite result type does not exist"
                    )
                })?;
            return Ok(Self::Composite {
                creation,
                width: definition.active_field_count(),
            });
        }
        if !matches!(
            kind,
            crate::storage::RoutineKind::RecordFunction { .. }
                | crate::storage::RoutineKind::TableFunction
        ) {
            return Ok(Self::Scalar);
        }
        let fields = arena
            .alloc_slice_with(columns.len(), |_| super::types::RecordField {
                name: "",
                type_oid: super::types::oid::UNKNOWN,
                type_mod: -1,
                value: Datum::Null,
            })
            .map_err(|_| arena_full())?;
        for (field, column) in fields.iter_mut().zip(columns) {
            field.name = arena
                .alloc_str(column.name.as_str())
                .map_err(|_| arena_full())?;
            field.type_oid = storage
                .routine_type_oid(column.ctype, column.user_type, txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "routine result type identity is unavailable"
                    )
                })?;
        }
        Ok(Self::Record(fields))
    }

    /// Captures the final statement's row. `declared` names the result type
    /// only when the row has the wrong width.
    pub(crate) fn capture<'name>(
        &self,
        values: &[Datum<'_>],
        declared: impl FnOnce() -> Result<&'name str, SqlError>,
        arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        if let Self::Composite { creation, .. } = self
            && let [value] = values
            && match value {
                Datum::Null | Datum::Record(_) => true,
                Datum::Composite { slot, .. } | Datum::CompositeText { slot, .. } => {
                    slot == creation
                }
                _ => false,
            }
        {
            return super::exec::detach_routine_datum(*value, arena);
        }
        let width = match self {
            Self::Scalar => 1,
            Self::Record(fields) => fields.len(),
            Self::Composite { width, .. } => *width,
        };
        if values.len() != width {
            return Err(routine_result_width_mismatch(
                declared()?,
                matches!(self, Self::Scalar),
                values.len(),
                width,
            ));
        }
        let encoded = super::exec::encode_projected_pub(values, arena)?;
        match self {
            Self::Scalar => super::exec::decode_projected_col_record(encoded, 0, arena),
            Self::Record(shape) => {
                let fields = arena.alloc_slice_copy(shape).map_err(|_| arena_full())?;
                for (index, field) in fields.iter_mut().enumerate() {
                    field.value = super::exec::decode_projected_col_record(encoded, index, arena)?;
                }
                Ok(Datum::Record(fields))
            }
            Self::Composite { .. } => {
                let fields = arena
                    .alloc_slice_with(values.len(), |index| super::types::RecordField {
                        name: "",
                        type_oid: if values[index].is_null() {
                            super::types::oid::UNKNOWN
                        } else {
                            values[index].type_oid()
                        },
                        type_mod: -1,
                        value: Datum::Null,
                    })
                    .map_err(|_| arena_full())?;
                for (index, field) in fields.iter_mut().enumerate() {
                    field.value = super::exec::decode_projected_col_record(encoded, index, arena)?;
                }
                Ok(Datum::Record(fields))
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoutineExecution {
    /// The command's effect journal must approve restarting an unfinished body.
    StatementReplay,
    /// The caller retains this query and the unfinished function body together.
    Retained,
}

pub(crate) struct SuspendedRoutineCall {
    pub(super) body: super::exec::SuspendedFunction,
    pub(super) timing: super::statistics::PausedFunctionTiming,
    pub(super) plan_owner: super::type_input_plans::Owner,
    pub(super) snapshot: u32,
}

#[derive(Clone, Copy)]
struct WriteQueriesOwner {
    log: usize,
    arena: usize,
}

pub(crate) struct RoutineInvocationState {
    pub(super) suspended: RefCell<Option<SuspendedRoutineCall>>,
    pub(super) execution: RoutineExecution,
    /// The call position where this attempt computed its first volatile
    /// value nothing keeps: running the statement again recomputes it.
    unowned_values: Cell<Option<usize>>,
    next: Cell<usize>,
    /// Where each attempt starts replaying: past the calls and saved inputs
    /// of steps that finished before an attempt ran their `AFTER` work.
    first: Cell<InvocationPosition>,
    pending: Cell<Option<PendingRoutineInvocation>>,
    pending_replay: Cell<Option<super::sequence::StatementReplayStart>>,
    /// The transaction's effects when the pending trigger firing started.
    pending_firing: Cell<Option<crate::sql::txn::TransactionEffectMark>>,
    owner: ArenaIdentity,
    results: RefCell<RoutineResults>,
    /// Identifies this log across relocation.
    id: u64,
    /// The data-modifying `WITH` queries this statement runs as their rows
    /// are read: `write_step_levels` records, leased at the first.
    producers: RefCell<Option<crate::mem::lease_pool::MutableSlice<WriteProducer>>>,
    /// A step's write returned its row and ended the attempt there.
    produced: Cell<bool>,
    /// The statement holding `producers` when a child evaluates an
    /// expression or runs a write query. The child's own log keeps its
    /// call receipts in its own arena.
    writes_root: Cell<Option<WriteQueriesOwner>>,
    /// The statement reads data-modifying `WITH` queries, so any attempt may
    /// still restart after its main query has produced rows.
    reads_writes: Cell<bool>,
    /// The ordinary `WITH` queries the statement materialized once for its
    /// data-modifying queries and main statement to share, as a slice of
    /// [`SharedCte`] in the statement arena's persistent tail.
    shared_ctes: Cell<Option<(usize, usize)>>,
    inputs: input_progress::RoutineInputs,
    /// Where each uncorrelated subquery the statement keeps the value of
    /// (PostgreSQL's initPlan) first ran, keyed by its expression's identity
    /// across attempts and the count of earlier evaluations of that expression in the same
    /// attempt (a `BETWEEN` operand keeps one value per copy).
    initplans: RefCell<crate::mem::arena::RetainedList<InitPlanStart>>,
    /// Each kept subquery's evaluations so far in the current attempt.
    initplan_counts: RefCell<crate::mem::arena::RetainedList<InitPlanCount>>,
    /// Numbers attempts, so [`Self::initplan_counts`] restart with each.
    attempt: Cell<u64>,
    /// The foreign scans the statement ran and their rows, kept in the
    /// statement arena from the first foreign scan on.
    foreign: Cell<Option<crate::mem::arena::ArenaHandle<ForeignScanLog>>>,
    /// The pending call was made under a maintenance operation's restricted
    /// search path, which its body runs under too.
    pending_restricted: Cell<bool>,
    /// Only calls that need the engine (PL/pgSQL bodies) go through this
    /// log; a utility statement runs other routines where it evaluates.
    engine_calls_only: bool,
    /// Where the first trigger firing that ran without the engine and
    /// changed the transaction started, since the attempt or its current
    /// row began. A later call in the row must not run after a rollback that
    /// hides those changes.
    inline_firing: Cell<Option<usize>>,
    /// The firing that starts at this log position runs on the engine, so
    /// its effects are logged and stay visible to the calls after it.
    engine_firing: Cell<Option<usize>>,
    /// The event trigger firings a utility statement's attempts stop for.
    events: Cell<statement_events::EventFirings>,
    /// Volatile built-in values a utility statement's rewrite computed.
    volatile: RefCell<statement_events::KeptVolatileValues>,
    /// The attempts keep each volatile built-in value, since one ran again
    /// after computing values it did not keep.
    keeps_volatile: Cell<bool>,
    /// The session's generator was restored to run the statement again, and
    /// no routine has run since: replayed inputs restore the generator past
    /// the draws they stand for.
    restored_random: Cell<bool>,
    /// The session's random generator before the first volatile value the
    /// statement computed without keeping it.
    statement_random: Cell<Option<crate::sql::guc::PrngState>>,
}

/// What a statement keeps of its foreign scans across attempts.
#[derive(Clone, Copy)]
pub(super) struct ForeignScanLog {
    /// The scans, by their place among an attempt's foreign scans, with the
    /// remote cursor each left open.
    scans: crate::mem::arena::RetainedList<crate::sql::foreign::KeptForeignScan>,
    /// Every row those scans fetched, tagged with its scan, in fetch order.
    rows: crate::mem::arena::RetainedList<KeptForeignRow>,
    /// The attempt and count of foreign scans it started so far.
    attempt: u64,
    count: u32,
}

impl RoutineInvocationState {
    fn foreign_log(&self, arena: &Arena) -> Result<ForeignScanLog, SqlError> {
        match self.foreign.get() {
            Some(handle) => arena.retained(handle).ok_or_else(inactive_pending_call),
            None => Ok(ForeignScanLog {
                scans: crate::mem::arena::RetainedList::new(),
                rows: crate::mem::arena::RetainedList::new(),
                attempt: 0,
                count: 0,
            }),
        }
    }

    fn set_foreign_log(&self, arena: &Arena, log: ForeignScanLog) -> Result<(), SqlError> {
        match self.foreign.get() {
            Some(handle) if arena.replace_retained(handle, log) => Ok(()),
            Some(_) => Err(inactive_pending_call()),
            None => {
                let handle = arena.retain(log).map_err(|_| foreign_log_error())?;
                self.foreign.set(Some(handle));
                Ok(())
            }
        }
    }
}

/// A fetched foreign row a statement keeps for its later attempts.
#[derive(Clone, Copy)]
pub(super) struct KeptForeignRow {
    scan: u32,
    bytes: crate::mem::arena::FrozenArenaSliceHandle<u8>,
}

/// Where a foreign scan starts in the active statement.
#[derive(Clone, Copy)]
pub(crate) enum ForeignScanStart {
    /// No statement log keeps foreign rows (the statement cannot restart).
    Untracked,
    /// The first time this attempt reaches the scan with this number.
    New(u32),
    /// An earlier attempt ran this scan: its kept rows come first.
    Kept(crate::sql::foreign::KeptForeignScan),
}

fn foreign_log_error() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "kept foreign scan rows exceed statement memory"
    )
}

/// Numbers the next foreign scan of the active statement's attempt and
/// returns what an earlier attempt left of it.
pub(crate) fn begin_foreign_scan() -> Result<ForeignScanStart, SqlError> {
    with_active_routine_invocations(|context| {
        let Some((calls, arena)) = context else {
            return Ok(ForeignScanStart::Untracked);
        };
        let attempt = calls.attempt.get();
        let mut log = calls.foreign_log(arena)?;
        let ordinal = if log.attempt == attempt { log.count } else { 0 };
        log.attempt = attempt;
        log.count = ordinal + 1;
        calls.set_foreign_log(arena, log)?;
        let kept = log
            .scans
            .with_slice(arena, |scans| {
                scans.iter().find(|scan| scan.ordinal == ordinal).copied()
            })
            .map_err(|_| inactive_pending_call())?;
        Ok(match kept {
            Some(scan) => ForeignScanStart::Kept(scan),
            None => ForeignScanStart::New(ordinal),
        })
    })
}

/// Records scan `ordinal`'s open cursor, or that it has none left.
pub(crate) fn set_foreign_scan_cursor(
    ordinal: u32,
    cursor: Option<(crate::storage::ForeignSessionLease, u32)>,
) -> Result<(), SqlError> {
    with_active_routine_invocations(|context| {
        let Some((calls, arena)) = context else {
            return Ok(());
        };
        let mut log = calls.foreign_log(arena)?;
        let updated = log
            .scans
            .with_mut_slice(arena, |scans| {
                scans
                    .iter_mut()
                    .find(|scan| scan.ordinal == ordinal)
                    .map(|scan| scan.cursor = cursor)
                    .is_some()
            })
            .map_err(|_| inactive_pending_call())?;
        if !updated {
            log.scans
                .push(
                    arena,
                    crate::sql::foreign::KeptForeignScan { ordinal, cursor },
                )
                .map_err(|_| foreign_log_error())?;
        }
        calls.set_foreign_log(arena, log)
    })
}

/// Keeps one fetched row of scan `ordinal` for later attempts.
pub(crate) fn keep_foreign_row(ordinal: u32, bytes: &[u8]) -> Result<(), SqlError> {
    with_active_routine_invocations(|context| {
        let Some((calls, arena)) = context else {
            return Ok(());
        };
        let handle = arena
            .retain_slice_with(bytes.len(), |at| bytes[at])
            .map_err(|_| foreign_log_error())?;
        let bytes = arena
            .freeze_retained_slice(handle)
            .map_err(|_| inactive_pending_call())?;
        let mut log = calls.foreign_log(arena)?;
        log.rows
            .push(
                arena,
                KeptForeignRow {
                    scan: ordinal,
                    bytes,
                },
            )
            .map_err(|_| foreign_log_error())?;
        calls.set_foreign_log(arena, log)
    })
}

/// Row `index` of the rows scan `ordinal` kept, copied into `output`.
pub(crate) fn kept_foreign_row(
    ordinal: u32,
    index: usize,
    output: &Arena,
) -> Result<Option<&[u8]>, SqlError> {
    with_active_routine_invocations(|context| {
        let Some((calls, arena)) = context else {
            return Ok(None);
        };
        let handle = calls
            .foreign_log(arena)?
            .rows
            .with_slice(arena, |rows| {
                rows.iter()
                    .filter(|row| row.scan == ordinal)
                    .nth(index)
                    .map(|row| row.bytes)
            })
            .map_err(|_| inactive_pending_call())?;
        let Some(handle) = handle else {
            return Ok(None);
        };
        let bytes = arena
            .retained_slice(handle)
            .map_err(|_| inactive_pending_call())?;
        output
            .alloc_slice_copy(bytes)
            .map(|bytes| Some(&*bytes))
            .map_err(|_| arena_full())
    })
}

/// The log positions at which an uncorrelated subquery's one evaluation
/// started.
#[derive(Clone, Copy)]
pub(super) struct InitPlanStart {
    node: crate::sql::NodeIdentity,
    occurrence: u32,
    position: InvocationPosition,
    replay: Option<super::sequence::StatementReplayStart>,
}

#[derive(Clone, Copy)]
pub(super) struct InitPlanCount {
    node: crate::sql::NodeIdentity,
    attempt: u64,
    count: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct RoutineInvocationContext<'scope, 'arena> {
    invocations: &'scope RoutineInvocationState,
    statement_arena: &'arena Arena,
}

impl<'scope, 'arena> RoutineInvocationContext<'scope, 'arena> {
    pub(crate) const fn new(
        invocations: &'scope RoutineInvocationState,
        statement_arena: &'arena Arena,
    ) -> Self {
        Self {
            invocations,
            statement_arena,
        }
    }
}

/// Numbers routine invocation logs, unique across every SQL thread.
static INVOCATION_LOG_IDS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// Effect epoch values. Each connection's epochs move with its steps, and a
/// bump takes a value no other epoch had, so marks from different
/// statements never compare equal by accident.
static EFFECT_EPOCHS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

fn next_effect_epoch() -> u64 {
    EFFECT_EPOCHS.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

thread_local! {
    static CALL_ARGUMENTS_CONSTANT: Cell<bool> = const { Cell::new(false) };
    static ACTIVE_ROUTINE_INVOCATIONS: Cell<Option<(*const (), *const ())>> = const { Cell::new(None) };
}

/// Installs the statement-owned routine invocation log while its query work
/// arena is scanned. Scan callbacks do not own an engine reference, so this
/// scoped bridge carries the already-borrowed context without duplicating it.
struct RoutineInvocationScope(Option<(*const (), *const ())>);

impl Drop for RoutineInvocationScope {
    fn drop(&mut self) {
        ACTIVE_ROUTINE_INVOCATIONS.with(|active| active.set(self.0));
    }
}

/// Runs a routine call whose written arguments PostgreSQL's planner folds
/// to constants or not. An IMMUTABLE function called with constants runs at
/// plan time, and a constant inlined body is folded while it is inlined, so
/// the function's error context depends on it. Calls made while evaluating
/// the arguments restore this call's value when they return.
pub(crate) fn with_call_arguments<R>(constant: bool, run: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CALL_ARGUMENTS_CONSTANT.with(|current| current.set(self.0));
        }
    }
    let _restore = Restore(CALL_ARGUMENTS_CONSTANT.with(|current| current.replace(constant)));
    run()
}

pub(crate) fn call_arguments_constant() -> bool {
    CALL_ARGUMENTS_CONSTANT.with(Cell::get)
}

pub(crate) fn with_routine_invocation_scope<R>(
    context: Option<RoutineInvocationContext<'_, '_>>,
    execute: impl FnOnce() -> R,
) -> R {
    let current = match context {
        Some(context) => Some((
            context.invocations as *const RoutineInvocationState as *const (),
            context.statement_arena as *const Arena as *const (),
        )),
        None => ACTIVE_ROUTINE_INVOCATIONS.with(Cell::get),
    };
    let prior = ACTIVE_ROUTINE_INVOCATIONS.with(|active| active.replace(current));
    // Keep the guard private: a caller cannot forget it and leave dangling TLS.
    let _scope = RoutineInvocationScope(prior);
    execute()
}

/// Runs `execute` with no active invocation log. A streamed write source
/// calls no routine, so it keeps no receipts: reading its rows again in a
/// later attempt cannot shift the write's own log.
pub(crate) fn without_routine_invocations<R>(execute: impl FnOnce() -> R) -> R {
    let prior = ACTIVE_ROUTINE_INVOCATIONS.with(|active| active.replace(None));
    let _scope = RoutineInvocationScope(prior);
    execute()
}

/// A position in a statement attempt's invocation log.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct InvocationPosition {
    calls: usize,
    inputs: usize,
    /// The kept volatile values the steps before used.
    volatile: usize,
}

/// Runs the evaluation of the uncorrelated subquery `node` whose value the
/// statement keeps for its later rows (PostgreSQL's initPlan). A write that
/// stopped for a routine call continues at its unfinished row with the
/// subquery's value not yet kept; when the subquery first ran at an earlier
/// position of the log, its evaluation replays there, so it neither calls
/// its routines again nor shifts the log positions of the calls after it.
pub(crate) fn evaluate_initplan<T>(
    node: *const (),
    evaluate: impl FnOnce() -> Result<T, SqlError>,
) -> Result<T, SqlError> {
    with_active_routine_invocations(|context| {
        let Some((invocations, arena)) = context else {
            return evaluate();
        };
        invocations.require_arena(arena)?;
        let key = crate::sql::NodeIdentity::of(node);
        let here = invocations.position();
        let attempt = invocations.attempt.get();
        let occurrence = {
            let mut counts = invocations.initplan_counts.borrow_mut();
            let found = counts
                .with_mut_slice(arena, |counts| {
                    counts
                        .iter_mut()
                        .find(|count| count.node == key)
                        .map(|count| {
                            if count.attempt != attempt {
                                *count = InitPlanCount {
                                    node: key,
                                    attempt,
                                    count: 0,
                                };
                            }
                            let occurrence = count.count;
                            count.count += 1;
                            occurrence
                        })
                })
                .map_err(|_| inactive_pending_call())?;
            match found {
                Some(occurrence) => occurrence,
                None => {
                    counts
                        .push(
                            arena,
                            InitPlanCount {
                                node: key,
                                attempt,
                                count: 1,
                            },
                        )
                        .map_err(invocation_results::directory_error)?;
                    0
                }
            }
        };
        let recorded = invocations
            .initplans
            .borrow()
            .with_slice(arena, |starts| {
                starts
                    .iter()
                    .find(|start| start.node == key && start.occurrence == occurrence)
                    .copied()
            })
            .map_err(|_| inactive_pending_call())?;
        match recorded {
            Some(start) if start.position != here => {
                let resume = super::sequence::begin_replay_cursor()?;
                invocations.seek(start.position)?;
                super::sequence::rewind_replay_cursor(start.replay)?;
                let result = evaluate();
                invocations.seek(here)?;
                super::sequence::rewind_replay_cursor(resume)?;
                result
            }
            Some(_) => evaluate(),
            None => {
                let replay = super::sequence::begin_replay_cursor()?;
                invocations
                    .initplans
                    .borrow_mut()
                    .push(
                        arena,
                        InitPlanStart {
                            node: key,
                            occurrence,
                            position: here,
                            replay,
                        },
                    )
                    .map_err(invocation_results::directory_error)?;
                evaluate()
            }
        }
    })
}

/// Forgets where the active log's kept subqueries first ran, when a write
/// step that evaluated them finished and the next step's expressions may
/// reuse their identities.
pub(crate) fn forget_initplans() {
    with_active_routine_invocations(|context| {
        if let Some((invocations, _)) = context {
            invocations.initplans.borrow_mut().truncate(0);
            invocations.initplan_counts.borrow_mut().truncate(0);
        }
    });
}

/// The active invocation log's position; `None` without a log.
pub(crate) fn active_invocation_position() -> Option<InvocationPosition> {
    with_active_routine_invocations(|context| {
        context.map(|(invocations, _)| invocations.position())
    })
}

/// Moves the active invocation log to `position`, recorded by
/// [`active_invocation_position`] in an earlier attempt of the same statement.
pub(crate) fn seek_active_invocations(
    position: Option<InvocationPosition>,
) -> Result<(), SqlError> {
    with_active_routine_invocations(|context| match (context, position) {
        (Some((invocations, _)), Some(position)) => invocations.seek(position),
        (None, None) => Ok(()),
        _ => Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "routine invocation log changed between write attempts"
        )),
    })
}

pub(crate) fn with_active_routine_invocations<R>(
    read: impl for<'scope> FnOnce(Option<(&'scope RoutineInvocationState, &'scope Arena)>) -> R,
) -> R {
    ACTIVE_ROUTINE_INVOCATIONS.with(|active| {
        let Some((invocations, arena)) = active.get() else {
            return read(None);
        };
        // The installing guard pins both owners. The higher-ranked callback
        // prevents either reference escaping after that scope ends.
        read(Some(unsafe {
            (
                &*(invocations as *const RoutineInvocationState),
                &*(arena as *const Arena),
            )
        }))
    })
}

/// Whether the running statement replays its routine calls by their order
/// (a data-changing statement), not only the engine calls of a utility
/// statement.
pub(crate) fn routine_calls_replay_by_order() -> bool {
    with_active_routine_invocations(|active| {
        active.is_some_and(|(invocations, _)| !invocations.engine_calls_only)
    })
}

thread_local! {
    static ACTIVE_READ_EFFECTS: Cell<Option<core::ptr::NonNull<crate::checkpoint::AtomicBlockReadScope>>> = const { Cell::new(None) };
    /// Counts effects in both storage modes, so a caller can tell whether a
    /// statement attempt may still be discarded and run again.
    static STATEMENT_EFFECT_EPOCH: Cell<u64> = const { Cell::new(0) };
    static UNREPLAYABLE_EFFECT_EPOCH: Cell<u64> = const { Cell::new(0) };
    /// A resumable write row is running: a wait inside it rolls back the
    /// row and replays its sequence values and routine results.
    static RESUMABLE_ROW: Cell<bool> = const { Cell::new(false) };
}

/// This thread's statement deadline, effect epochs and resumable-row flag,
/// which move with the engine between SQL threads (see
/// `crate::sql::thread_carry`).
#[derive(Clone, Copy)]
pub(crate) struct ThreadCarry {
    deadline: i64,
    statement_effects: u64,
    unreplayable_effects: u64,
    resumable_row: bool,
}

/// The values a thread that never ran SQL holds: a new connection's.
pub(crate) fn fresh_thread_carry() -> ThreadCarry {
    ThreadCarry {
        deadline: 0,
        statement_effects: 0,
        unreplayable_effects: 0,
        resumable_row: false,
    }
}

pub(crate) fn take_thread_carry() -> ThreadCarry {
    ThreadCarry {
        deadline: DEADLINE.with(Cell::get),
        statement_effects: STATEMENT_EFFECT_EPOCH.with(Cell::get),
        unreplayable_effects: UNREPLAYABLE_EFFECT_EPOCH.with(Cell::get),
        resumable_row: RESUMABLE_ROW.with(Cell::get),
    }
}

pub(crate) fn put_thread_carry(carry: ThreadCarry) {
    DEADLINE.with(|cell| cell.set(carry.deadline));
    STATEMENT_EFFECT_EPOCH.with(|cell| cell.set(carry.statement_effects));
    UNREPLAYABLE_EFFECT_EPOCH.with(|cell| cell.set(carry.unreplayable_effects));
    RESUMABLE_ROW.with(|cell| cell.set(carry.resumable_row));
}

/// Changes whenever a statement starts an effect that a later attempt
/// cannot replay, such as a volatile built-in function's result.
pub(crate) fn unreplayable_effect_epoch() -> u64 {
    UNREPLAYABLE_EFFECT_EPOCH.with(Cell::get)
}

/// [`protect_statement_effects`] for an effect a later attempt would
/// compute again differently.
pub(crate) fn protect_unreplayable_effect() {
    UNREPLAYABLE_EFFECT_EPOCH.with(|epoch| epoch.set(next_effect_epoch()));
    protect_statement_effects();
}

/// [`protect_statement_effects`] for an effect that a resumable write row
/// rolls back or replays when a wait rolls the row back: a sequence call, a
/// trigger body, a nested write. Inside such a row it leaves reads yielding.
pub(crate) fn protect_replayable_effect() {
    if RESUMABLE_ROW.with(Cell::get) {
        mark_statement_effect();
    } else {
        protect_statement_effects();
    }
}

/// Marks whether a resumable write row is running. The row's owner clears
/// it when the row phase or its attempt ends.
pub(crate) fn set_resumable_row(running: bool) {
    RESUMABLE_ROW.with(|row| row.set(running));
}

/// A resumable write row starts: a wait inside it rolls back to here, and
/// the effects before it are kept or replayed, so its reads yield again
/// until its own first effect that a rollback cannot undo.
pub(crate) fn reopen_statement_reads() {
    set_resumable_row(true);
    reopen_reads_after_kept_work();
}

/// A write's post-row work starts a unit that a wait reruns or resumes on
/// its own (an AFTER event, the immediate constraint checks): the work
/// before it finished and is kept, so reads yield until that unit's own
/// first effect.
pub(crate) fn reopen_reads_after_kept_work() {
    ACTIVE_READ_EFFECTS.with(|active| {
        if let Some(reads) = active.get() {
            // As in `protect_statement_effects`, the scope's borrow pins it.
            unsafe { reads.as_ref() }.deactivate();
        }
    });
}

/// Changes whenever any statement starts an effect.
pub(crate) fn statement_effect_epoch() -> u64 {
    STATEMENT_EFFECT_EPOCH.with(Cell::get)
}

/// Whether the running statement attempt has invoked a routine whose result
/// a later attempt would replay. Such an attempt may still restart, so its
/// output must not leave for the client yet.
pub(crate) fn statement_attempt_may_restart() -> bool {
    with_active_routine_invocations(|context| {
        context.is_some_and(|(invocations, _)| {
            invocations.next.get() != 0
                || invocations.pending.get().is_some()
                || invocations.reads_writes.get()
        })
    })
}

pub(crate) struct StatementReadEffectScope<'a> {
    previous: Option<core::ptr::NonNull<crate::checkpoint::AtomicBlockReadScope>>,
    _reads: Option<&'a crate::checkpoint::AtomicBlockReadScope>,
}

impl Drop for StatementReadEffectScope<'_> {
    fn drop(&mut self) {
        ACTIVE_READ_EFFECTS.with(|active| active.set(self.previous));
    }
}

pub(crate) fn enter_statement_read_effect_scope(
    reads: Option<&crate::checkpoint::AtomicBlockReadScope>,
) -> StatementReadEffectScope<'_> {
    let previous = ACTIVE_READ_EFFECTS.with(|active| {
        let previous = active.get();
        if let Some(reads) = reads {
            active.set(Some(core::ptr::NonNull::from(reads)));
        }
        previous
    });
    StatementReadEffectScope {
        previous,
        _reads: reads,
    }
}

/// Whether the current statement's effect scope is already protecting
/// its reads. Enclosing atomic scopes keep their own protection.
pub(crate) fn statement_reads_protected() -> bool {
    ACTIVE_READ_EFFECTS.with(|active| {
        active.get().is_some_and(|reads| {
            // SAFETY: the active scope owns the borrow.
            unsafe { reads.as_ref() }.is_active()
        })
    })
}

pub(crate) fn mark_statement_effect() {
    super::step_gate::assert_effect_owner("a statement effect");
    STATEMENT_EFFECT_EPOCH.with(|epoch| epoch.set(next_effect_epoch()));
}

/// A statement can yield before its first effect. After an effect starts,
/// remaining reads use the atomic client until that whole statement ends.
pub(crate) fn protect_statement_effects() {
    mark_statement_effect();

    ACTIVE_READ_EFFECTS.with(|active| {
        if let Some(reads) = active.get() {
            // The scope's borrow pins this stack value through every nested
            // executor call; dropping the scope restores the enclosing pointer.
            unsafe { reads.as_ref() }.activate();
        }
    });
}

/// How a statement whose attempt stopped runs again.
#[derive(Clone, Copy)]
pub(crate) enum Replay {
    /// The pending routine runs, then the statement.
    Run,
    /// The statement runs again keeping its volatile values, from the
    /// session's random generator state `random`; the routine runs later.
    KeepingVolatileValues { random: crate::sql::guc::PrngState },
}

/// Records the session's random generator in the active log before its
/// statement computes the first volatile value nothing keeps.
fn record_statement_random() -> Result<(), SqlError> {
    if input_progress::owns_value() {
        return Ok(());
    }
    let missing = with_active_routine_invocations(|context| {
        context.is_some_and(|(calls, _)| calls.statement_random.get().is_none())
    });
    if missing {
        let random = crate::sql::guc::with_active_state(|guc| Ok(guc.random_state()))?;
        with_active_routine_invocations(|context| {
            if let Some((calls, _)) = context {
                calls.statement_random.set(Some(random));
            }
        });
    }
    Ok(())
}

fn record_unowned_value() {
    if !input_progress::owns_value() {
        with_active_routine_invocations(|context| {
            if let Some((calls, _)) = context
                && calls.unowned_values.get().is_none()
            {
                calls.unowned_values.set(Some(calls.next.get()));
            }
        });
    }
}

impl RoutineInvocationState {
    pub(crate) fn new(arena: &Arena, execution: RoutineExecution) -> Self {
        Self {
            suspended: RefCell::new(None),
            execution,
            unowned_values: Cell::new(None),
            next: Cell::new(0),
            first: Cell::new(InvocationPosition {
                calls: 0,
                inputs: 0,
                volatile: 0,
            }),
            pending: Cell::new(None),
            pending_replay: Cell::new(None),
            pending_firing: Cell::new(None),
            owner: arena.identity(),
            results: RefCell::new(RoutineResults::new()),
            id: INVOCATION_LOG_IDS.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            producers: RefCell::new(None),
            produced: Cell::new(false),
            writes_root: Cell::new(None),
            reads_writes: Cell::new(false),
            shared_ctes: Cell::new(None),
            inputs: input_progress::RoutineInputs::new(),
            initplans: RefCell::new(crate::mem::arena::RetainedList::new()),
            initplan_counts: RefCell::new(crate::mem::arena::RetainedList::new()),
            attempt: Cell::new(0),
            foreign: Cell::new(None),
            pending_restricted: Cell::new(false),
            engine_calls_only: false,
            inline_firing: Cell::new(None),
            engine_firing: Cell::new(None),
            events: Cell::new(statement_events::EventFirings::UNARMED),
            volatile: RefCell::new(statement_events::KeptVolatileValues::new()),
            keeps_volatile: Cell::new(false),
            restored_random: Cell::new(false),
            statement_random: Cell::new(None),
        }
    }

    /// A log for a utility statement or key preparation, which runs only the
    /// calls that need the engine through it and replays them by position.
    pub(crate) fn for_engine_calls(arena: &Arena) -> Self {
        Self {
            engine_calls_only: true,
            ..Self::new(arena, RoutineExecution::StatementReplay)
        }
    }

    /// Whether a call of `routine` goes through this state. An index key
    /// evaluates its SQL functions directly, as it does outside statements,
    /// so a key is the same wherever it is computed.
    fn resolves(&self, routine: &crate::storage::RoutineDef) -> bool {
        (!self.engine_calls_only && !index_key_calls::evaluating_key_now())
            || routine.language == crate::storage::RoutineLanguage::PlPgSql
    }

    /// Holds the statement's output until it completes: a data-modifying
    /// `WITH` query nothing read yet runs after the main query.
    pub(crate) fn hold_output_for_write_queries(&self) {
        self.reads_writes.set(true);
    }

    /// The state holding the statement's completed write queries.
    fn write_table(&self) -> &Self {
        self.writes_root.get().map_or(self, |root| {
            // SAFETY: the parent lives throughout the child's linked scope.
            unsafe { &*(root.log as *const Self) }
        })
    }

    pub(crate) fn write_queries_arena<'a>(&'a self, local: &'a Arena) -> &'a Arena {
        self.writes_root.get().map_or(local, |root| {
            // SAFETY: the statement's arena lives throughout that scope too.
            unsafe { &*(root.arena as *const Arena) }
        })
    }

    fn write_queries_owner(&self, arena: &Arena) -> WriteQueriesOwner {
        self.writes_root.get().unwrap_or(WriteQueriesOwner {
            log: core::ptr::from_ref(self) as usize,
            arena: core::ptr::from_ref(arena) as usize,
        })
    }

    /// Lets a driven row's expression see its statement's writing CTEs.
    /// A suspended row keeps only its own receipts and attaches again when
    /// the statement resumes, whose log may have moved in the meantime.
    pub(crate) fn with_write_queries<R>(
        &self,
        statement: &Self,
        arena: &Arena,
        run: impl FnOnce() -> R,
    ) -> R {
        struct Restore<'a>(
            &'a Cell<Option<WriteQueriesOwner>>,
            Option<WriteQueriesOwner>,
        );
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        let owner = statement.write_queries_owner(arena);
        let _restore = Restore(&self.writes_root, self.writes_root.replace(Some(owner)));
        run()
    }

    /// The ordinary `WITH` queries the statement shares between its
    /// data-modifying queries and its main statement, once materialized:
    /// none when its main statement is not driven.
    pub(crate) fn shared_ctes<'a>(&self) -> Option<&'a [SharedCte<'a>]> {
        let (address, length) = self.write_table().shared_ctes.get()?;
        // SAFETY: `keep_shared_ctes` took a slice of the statement arena's
        // persistent tail, which outlives the statement's invocation log.
        Some(unsafe { core::slice::from_raw_parts(address as *const SharedCte<'a>, length) })
    }

    /// Keeps the statement's shared `WITH` queries for its later attempts and
    /// its data-modifying queries' steps. `shared` must live in the statement
    /// arena's persistent tail.
    pub(crate) fn keep_shared_ctes(&self, shared: &[SharedCte<'_>]) {
        self.write_table()
            .shared_ctes
            .set(Some((shared.as_ptr() as usize, shared.len())));
    }

    /// The invocation log of one run of a pending write query. Its calls
    /// replay inside that run only; completed write queries stay shared.
    pub(crate) fn write_query_child(&self, arena: &Arena) -> Self {
        let child = Self::new(arena, self.execution);
        child.writes_root.set(Some(self.write_queries_owner(arena)));
        child
    }

    /// Reads row `index` of a data-modifying `WITH` query, or its end. A row
    /// the query has not returned yet makes its next step the attempt's
    /// pending call.
    fn read_produced_row<'query>(
        &self,
        source: &super::ast::WriteQuerySource<'_>,
        index: usize,
        statement_arena: &Arena,
        writes_arena: &'query Arena,
    ) -> Result<ProducedRead<'query>, SqlError> {
        self.require_arena(statement_arena)?;
        let key = (source.with.as_ptr() as usize, source.index);
        let found = self.write_table().produced(writes_arena, key, index)?;
        match found {
            Some(Some(row)) => {
                row.region.skip()?;
                let bytes = writes_arena
                    .retained_slice(row.image)
                    .map_err(|_| inactive_pending_call())?;
                Ok(ProducedRead::Row(bytes))
            }
            Some(None) => Ok(ProducedRead::End),
            None => Err(self.pend_write_query(source, Some(index), statement_arena)),
        }
    }

    /// Every row of a data-modifying `WITH` query, once it has run to its
    /// end; until then, its remaining steps are the attempt's pending call.
    fn resolve_write_query<'query>(
        &self,
        source: &super::ast::WriteQuerySource<'_>,
        statement_arena: &Arena,
        query_arena: &'query Arena,
    ) -> Result<&'query [&'query [u8]], SqlError> {
        self.require_arena(statement_arena)?;
        let key = (source.with.as_ptr() as usize, source.index);
        let table = self.write_table();
        let writes_arena = self.write_queries_arena(statement_arena);
        if !table.producer_finished(writes_arena, key)? {
            return Err(self.pend_write_query(source, None, statement_arena));
        }
        let mut rows = ArenaList::new(query_arena);
        let mut index = 0;
        while let Some(Some(row)) = table.produced(writes_arena, key, index)? {
            row.region.skip()?;
            // The rows stay in the statement arena's retained tail until the
            // statement ends, after every query that reads them.
            let bytes: &'query [u8] = unsafe {
                &*core::ptr::from_ref(
                    writes_arena
                        .retained_slice(row.image)
                        .map_err(|_| inactive_pending_call())?,
                )
            };
            rows.push(bytes).map_err(|_| arena_full())?;
            index += 1;
        }
        if let Some(Some(end)) = table.producer_end(writes_arena, key)? {
            end.skip()?;
        }
        record_cte_storage(source.block, rows.as_slice());
        Ok(rows.as_slice())
    }

    fn pend_write_query(
        &self,
        source: &super::ast::WriteQuerySource<'_>,
        row: Option<usize>,
        statement_arena: &Arena,
    ) -> SqlError {
        let pending = (|| {
            self.pending_replay
                .set(super::sequence::begin_replay_cursor()?);
            self.pending.set(Some(PendingRoutineInvocation {
                constant_arguments: false,
                from_item_inlining: false,
                plan_owner: super::type_input_plans::owner()?,
                source_position: None,
                input_collation: super::ast::Collation::None,
                access: super::eval::RoutineCallAccess::Caller,
                target: PendingRoutineTarget::WriteQuery(PendingWriteQuery {
                    with: (source.with.as_ptr() as usize, source.with.len()),
                    index: source.index,
                    params: source.params,
                    block: source.block,
                    row,
                }),
                arguments: PendingRoutineInvocation::capture_arguments(&[], statement_arena)?,
                argument_count: 0,
            }));
            Ok::<_, SqlError>(())
        })();
        match pending {
            Ok(()) => sql_err!(
                sqlstate::INTERNAL_ROUTINE_INVOCATION,
                "data-modifying WITH query is pending"
            ),
            Err(error) => error,
        }
    }

    /// Whether the step's write ended its attempt after the row it returned.
    pub(crate) fn take_produced(&self) -> bool {
        self.produced.replace(false)
    }

    /// The sequence position where the pending call was first reached.
    pub(crate) fn take_pending_replay(&self) -> Option<super::sequence::StatementReplayStart> {
        self.pending_replay.take()
    }

    /// `Some(Some(row))` for a returned row, `Some(None)` past the last row of
    /// a query that ended, and `None` for a row not returned yet.
    fn produced(
        &self,
        arena: &Arena,
        key: (usize, usize),
        index: usize,
    ) -> Result<Option<Option<ProducedRow>>, SqlError> {
        let producers = self.producers.borrow();
        let Some(producer) = producers
            .as_ref()
            .and_then(|producers| producers.iter().find(|producer| producer.key == key))
        else {
            return Ok(None);
        };
        if let Some(row) = producer
            .rows
            .get(arena, index)
            .map_err(|_| inactive_pending_call())?
        {
            return Ok(Some(Some(row)));
        }
        Ok(producer.end.map(|_| None))
    }

    fn producer_finished(&self, arena: &Arena, key: (usize, usize)) -> Result<bool, SqlError> {
        Ok(self.producer_end(arena, key)?.is_some())
    }

    fn producer_end(
        &self,
        _arena: &Arena,
        key: (usize, usize),
    ) -> Result<Option<Option<StepRegion>>, SqlError> {
        Ok(self.producers.borrow().as_ref().and_then(|producers| {
            producers
                .iter()
                .find(|producer| producer.key == key)
                .and_then(|producer| producer.end.map(Some))
        }))
    }

    /// The number of rows the query returned, and whether it ended.
    pub(crate) fn producer_state(&self, key: (usize, usize)) -> (usize, bool) {
        let producers = self.write_table().producers.borrow();
        producers
            .as_ref()
            .and_then(|producers| producers.iter().find(|producer| producer.key == key))
            .map_or((0, false), |producer| {
                (producer.rows.len(), producer.end.is_some())
            })
    }

    /// Takes the write progress of a query's next step, starting the query
    /// with `start` at its first step. The records of the statement's
    /// `queries` data-modifying `WITH` queries are leased at the first.
    pub(crate) fn take_producer_progress(
        &self,
        key: (usize, usize),
        pool: &std::sync::Arc<crate::mem::lease_pool::LeasePool>,
        queries: usize,
        start: impl FnOnce() -> Result<super::exec::RowProgress, SqlError>,
    ) -> Result<super::exec::RowProgress, SqlError> {
        let table = self.write_table();
        let mut producers = table.producers.borrow_mut();
        if producers.is_none() {
            *producers = Some(pool.lease::<WriteProducer>(queries).map_err(|error| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "data-modifying WITH query progress: {}",
                    error
                )
            })?);
        }
        let producers = producers.as_mut().expect("producer records leased");
        if let Some(producer) = producers.iter_mut().find(|producer| producer.key == key) {
            return producer.progress.take().ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "a data-modifying WITH query read itself while it ran"
                )
            });
        }
        if producers.len() == queries {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a statement ran more data-modifying WITH queries than it has"
            ));
        }
        producers
            .push(WriteProducer {
                key,
                progress: None,
                driven: None,
                read: 0,
                rows: crate::mem::arena::RetainedList::new(),
                end: None,
            })
            .map_err(|error| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "data-modifying WITH query progress: {}",
                    error
                )
            })?;
        start()
    }

    fn producer_mut<R>(
        &self,
        key: (usize, usize),
        change: impl FnOnce(&mut WriteProducer) -> Result<R, SqlError>,
    ) -> Result<R, SqlError> {
        let mut producers = self.write_table().producers.borrow_mut();
        let producer = producers
            .as_mut()
            .and_then(|producers| producers.iter_mut().find(|producer| producer.key == key))
            .ok_or_else(inactive_pending_call)?;
        change(producer)
    }

    /// Records a row a step returned, with the journal region it consumed.
    pub(crate) fn add_produced_row(
        &self,
        key: (usize, usize),
        row: &[u8],
        region: StepRegion,
        arena: &Arena,
    ) -> Result<(), SqlError> {
        self.producer_mut(key, |producer| {
            let image = arena
                .retain_slice_with(row.len(), |index| row[index])
                .map_err(|_| arena_full())?;
            let image = arena
                .freeze_retained_slice(image)
                .map_err(|_| inactive_pending_call())?;
            producer
                .rows
                .push(arena, ProducedRow { image, region })
                .map_err(invocation_results::directory_error)
        })
    }

    /// Gives the rows from index `first` on the region of the step that
    /// returned them.
    pub(crate) fn finish_produced_rows(
        &self,
        key: (usize, usize),
        first: usize,
        region: StepRegion,
        arena: &Arena,
    ) -> Result<(), SqlError> {
        self.producer_mut(key, |producer| {
            producer
                .rows
                .with_mut_slice(arena, |rows| {
                    for row in rows.iter_mut().skip(first) {
                        row.region = region;
                    }
                })
                .map_err(|_| inactive_pending_call())
        })
    }

    /// Records that the query ended in a step that consumed `region`.
    pub(crate) fn finish_producer(
        &self,
        key: (usize, usize),
        region: StepRegion,
    ) -> Result<(), SqlError> {
        self.producer_mut(key, |producer| {
            producer.end = Some(region);
            Ok(())
        })
    }

    /// Gives back the write progress a step took; a query that ended keeps
    /// only its rows.
    pub(crate) fn return_producer_progress(
        &self,
        key: (usize, usize),
        progress: super::exec::RowProgress,
    ) -> Result<(), SqlError> {
        self.producer_mut(key, |producer| {
            producer.progress = producer.end.is_none().then_some(progress);
            Ok(())
        })
    }

    /// Takes the driven reader of a query's step, with the source rows read.
    pub(crate) fn take_producer_driven(
        &self,
        key: (usize, usize),
    ) -> Result<(Option<super::KeptDriven>, usize), SqlError> {
        self.producer_mut(key, |producer| Ok((producer.driven.take(), producer.read)))
    }

    /// Gives back the driven reader a step took.
    pub(crate) fn return_producer_driven(
        &self,
        key: (usize, usize),
        driven: Option<super::KeptDriven>,
        read: usize,
    ) -> Result<(), SqlError> {
        self.producer_mut(key, |producer| {
            producer.driven = driven.filter(|_| producer.end.is_none());
            producer.read = read;
            Ok(())
        })
    }

    /// Later attempts start replay where this one stands: the steps before
    /// were finished and their calls are not evaluated again. Both logs move
    /// together: a saved input carries the call position after it, so an
    /// input log restarting at its beginning would rewind the calls too.
    pub(crate) fn begin_attempts_here(&self) {
        self.first.set(self.position());
        self.begin_volatile_values();
    }

    /// An attempt's values: what an earlier attempt or a finished step
    /// computed is not computed again, so neither its unkept values nor the
    /// generator state before them bear on running again.
    fn begin_volatile_values(&self) {
        self.unowned_values.set(None);
        self.statement_random.set(None);
    }

    pub(crate) fn require_arena(&self, arena: &Arena) -> Result<(), SqlError> {
        if self.owner != arena.identity() {
            return Err(inactive_pending_call());
        }
        Ok(())
    }

    /// Whether running the expression again from its start would repeat a
    /// routine call this log keeps, completed or suspended. Arguments saved
    /// for a call still pending are only a continuation: evaluating them
    /// again repeats no call.
    pub(crate) fn holds_completed_calls(&self) -> bool {
        self.results.borrow().len() != 0 || self.suspended.borrow().is_some()
    }

    /// Whether the statement may run again: the pending routine runs now,
    /// or, when the attempt computed volatile values it did not keep after
    /// every routine that ran, the statement runs again from the session's
    /// generator state before the first of them, keeping every such value,
    /// and the routine runs when an attempt reaches it again. A routine that
    /// may have read a value no log keeps refuses.
    pub(crate) fn require_replay(&self) -> Result<Replay, SqlError> {
        let Some(unowned_at) = self.unowned_values.get() else {
            self.restored_random.set(false);
            return Ok(Replay::Run);
        };
        // Every routine that ran was reached before the first such value, so
        // none of them read it.
        if let Some(random) = self.statement_random.get()
            && !self.keeps_volatile.get()
            && self.results.borrow().len() <= unowned_at
        {
            self.keeps_volatile.set(true);
            self.restored_random.set(true);
            self.unowned_values.set(None);
            return Ok(Replay::KeepingVolatileValues { random });
        }
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "expression restart requires owned volatile values"
        ))
    }

    pub(crate) fn begin_attempt(&self) {
        self.begin_statement_events_attempt();
        let first = self.first.get();
        self.begin_volatile_values();
        self.volatile.borrow_mut().seek(first.volatile);
        self.next.set(first.calls);
        self.attempt.set(self.attempt.get().wrapping_add(1));
        self.pending.set(None);
        self.pending_firing.set(None);
        self.inline_firing.set(None);
        self.inputs.seek(first.inputs);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "deferred calls retain their arguments, arenas, source, collation and privilege authority"
    )]
    pub(crate) fn resolve<'query>(
        &self,
        routine: &crate::storage::RoutineDef,
        arguments: &[Datum],
        statement_arena: &Arena,
        query_arena: &'query Arena,
        source_position: Option<InvocationSite>,
        input_collation: super::ast::Collation,
        access: super::eval::RoutineCallAccess,
    ) -> Result<Option<Datum<'query>>, SqlError> {
        self.require_arena(statement_arena)?;
        let pending = || -> Result<PendingRoutineInvocation, SqlError> {
            Ok(PendingRoutineInvocation {
                constant_arguments: call_arguments_constant(),
                from_item_inlining: false,
                plan_owner: super::type_input_plans::owner()?,
                source_position,
                input_collation,
                access,
                target: PendingRoutineTarget::Stored(
                    statement_arena
                        .retain(OwnedRoutineCallContract::capture(routine, statement_arena)?)
                        .map_err(|_| {
                            sql_err!(
                                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                                "pending routine type contract exceeds statement memory"
                            )
                        })?,
                ),
                arguments: PendingRoutineInvocation::capture_arguments(arguments, statement_arena)?,
                argument_count: arguments.len(),
            })
        };
        index_key_calls::refuse_key_call(routine)?;
        let ordinal = self.next.get();
        self.next.set(ordinal + 1);
        if ordinal < self.results.borrow().len() {
            let saved =
                invocation_results::result_at(&self.results.borrow(), statement_arena, ordinal)?;
            let OwnedRoutineResult::Scalar(value) = saved.value else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "SQL routine invocation changed from a table source to a scalar expression"
                ));
            };
            super::sequence::restore_replay_cursor(
                saved.replay,
                super::sequence::ReplayInputPosition::KeepConsumed,
            )?;
            return value.scalar(statement_arena, query_arena).map(Some);
        }
        self.pending_replay
            .set(super::sequence::begin_replay_cursor()?);
        self.pending.set(Some(pending()?));
        Err(sql_err!(
            sqlstate::INTERNAL_ROUTINE_INVOCATION,
            "mutable SQL routine invocation is pending"
        ))
    }

    pub(crate) fn resolve_intrinsic<'query>(
        &self,
        oid: i32,
        arguments: &[Datum],
        statement_arena: &Arena,
        query_arena: &'query Arena,
    ) -> Result<Datum<'query>, SqlError> {
        self.require_arena(statement_arena)?;
        let ordinal = self.next.get();
        self.next.set(ordinal + 1);
        if ordinal < self.results.borrow().len() {
            let saved =
                invocation_results::result_at(&self.results.borrow(), statement_arena, ordinal)?;
            let OwnedRoutineResult::Scalar(value) = saved.value else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "intrinsic invocation changed result shape"
                ));
            };
            super::sequence::restore_replay_cursor(
                saved.replay,
                super::sequence::ReplayInputPosition::KeepConsumed,
            )?;
            return value.scalar(statement_arena, query_arena);
        }
        self.pending_replay
            .set(super::sequence::begin_replay_cursor()?);
        self.pending.set(Some(PendingRoutineInvocation {
            constant_arguments: call_arguments_constant(),
            from_item_inlining: false,
            plan_owner: super::type_input_plans::owner()?,
            source_position: input_progress::invocation_site(),
            input_collation: super::ast::Collation::None,
            access: super::eval::RoutineCallAccess::Caller,
            target: PendingRoutineTarget::Intrinsic(oid),
            arguments: PendingRoutineInvocation::capture_arguments(arguments, statement_arena)?,
            argument_count: arguments.len(),
        }));
        Err(sql_err!(
            sqlstate::INTERNAL_ROUTINE_INVOCATION,
            "mutable intrinsic invocation is pending"
        ))
    }

    /// The saved result of `call` when it is the next entry of the log;
    /// `None` leaves the log where it is, for a firing that runs without
    /// the engine.
    pub(crate) fn replay_trigger<'out>(
        &self,
        call: TriggerCall,
        statement_arena: &Arena,
        output: &'out Arena,
    ) -> Result<Option<&'out [u8]>, SqlError> {
        self.require_arena(statement_arena)?;
        let ordinal = self.next.get();
        if ordinal >= self.results.borrow().len() {
            return Ok(None);
        }
        let saved =
            invocation_results::result_at(&self.results.borrow(), statement_arena, ordinal)?;
        let OwnedRoutineResult::Trigger(saved_call, row) = saved.value else {
            return Ok(None);
        };
        if saved_call != call {
            return Ok(None);
        }
        self.next.set(ordinal + 1);
        super::sequence::restore_replay_cursor(
            saved.replay,
            super::sequence::ReplayInputPosition::KeepConsumed,
        )?;
        row.copy(statement_arena, output).map(Some)
    }

    /// Replaces whatever the trigger firing left pending with the firing
    /// itself, so the engine runs the whole trigger body once and the next
    /// attempt replays its result at the position where the firing started.
    pub(crate) fn defer_trigger(
        &self,
        firing: DeferredFiring,
        arguments: &[Datum],
        statement_arena: &Arena,
    ) -> SqlError {
        let deferred = (|| {
            self.require_arena(statement_arena)?;
            if self.results.borrow().len() != firing.start.calls {
                // The firing would not be the next entry of the log.
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "a trigger moved to the engine after later routine results"
                ));
            }
            self.pending.set(None);
            self.seek(firing.start)?;
            self.inputs
                .forget_from(firing.start.inputs, statement_arena)?;
            super::sequence::rewind_replay_cursor(firing.replay)?;
            self.pending_replay.set(firing.replay);
            self.pending_firing.set(Some(firing.effects));
            self.pending.set(Some(PendingRoutineInvocation {
                plan_owner: super::type_input_plans::owner()?,
                source_position: None,
                input_collation: super::ast::Collation::None,
                access: super::eval::RoutineCallAccess::Caller,
                target: PendingRoutineTarget::Trigger(firing.call),
                constant_arguments: false,
                from_item_inlining: false,
                arguments: PendingRoutineInvocation::capture_arguments(arguments, statement_arena)?,
                argument_count: arguments.len(),
            }));
            Ok(())
        })();
        match deferred {
            Ok(()) => sql_err!(
                sqlstate::INTERNAL_ROUTINE_INVOCATION,
                "trigger invocation is pending"
            ),
            Err(error) => error,
        }
    }

    /// Whether every change the attempt made since `effects` belongs to the
    /// pending trigger firing, which the engine runs again from its start:
    /// rolling the attempt back then hides nothing from it.
    pub(crate) fn pending_firing_started_at(
        &self,
        effects: crate::sql::txn::TransactionEffectMark,
    ) -> bool {
        self.pending_firing.get() == Some(effects)
    }

    /// A firing that started at `start` ran without the engine and changed
    /// the transaction.
    pub(crate) fn note_inline_firing_effects(&self, start: InvocationPosition) {
        if self.inline_firing.get().is_none() {
            self.inline_firing.set(Some(start.calls));
        }
    }

    /// A row of the attempt starts: earlier rows' firings stay changed.
    pub(crate) fn forget_inline_firing(&self) {
        self.inline_firing.set(None);
    }

    /// Whether the firing starting at `start` runs on the engine.
    pub(crate) fn firing_runs_on_engine(&self, start: InvocationPosition) -> bool {
        self.engine_firing.get() == Some(start.calls)
    }

    /// When a call stops an attempt after a firing in its row changed the
    /// transaction without the engine, rolling the row back would hide those
    /// changes from the call. Instead the pending call is dropped and that
    /// firing runs on the engine in the next attempt, so its result is logged
    /// and its changes stay when a later call stops the row. `false` when no
    /// such firing exists or it already ran on the engine.
    pub(crate) fn move_inline_firing_to_engine(&self) -> bool {
        let Some(position) = self.inline_firing.take() else {
            return false;
        };
        if self.engine_firing.get() == Some(position) {
            return false;
        }
        self.engine_firing.set(Some(position));
        self.pending.set(None);
        self.pending_replay.set(None);
        self.pending_firing.set(None);
        self.pending_restricted.set(false);
        true
    }

    pub(crate) fn position(&self) -> InvocationPosition {
        InvocationPosition {
            calls: self.next.get(),
            inputs: self.inputs.position(),
            volatile: self.volatile.borrow().position(),
        }
    }

    /// Continues this attempt's replay at a position an earlier attempt
    /// recorded, skipping the calls of work it does not repeat.
    pub(crate) fn seek(&self, position: InvocationPosition) -> Result<(), SqlError> {
        if position.calls > self.results.borrow().len() || self.pending.get().is_some() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "routine invocation replay position is outside its log"
            ));
        }
        self.next.set(position.calls);
        self.inputs.seek(position.inputs);
        self.volatile.borrow_mut().seek(position.volatile);
        Ok(())
    }

    pub(crate) fn take_pending(&self) -> Option<PendingRoutineInvocation> {
        self.pending.replace(None)
    }

    /// Records that the call now pending was made under a maintenance
    /// operation's restricted search path.
    pub(crate) fn mark_pending_restricted(&self) {
        let pending = self.pending.take();
        if pending.is_some() {
            self.pending_restricted.set(true);
        }
        self.pending.set(pending);
    }

    /// Whether the pending call runs under the restricted search path; the
    /// mark is consumed.
    pub(crate) fn take_pending_restricted(&self) -> bool {
        self.pending_restricted.replace(false)
    }

    pub(crate) fn complete(
        &self,
        value: OwnedRoutineResult,
        arena: &Arena,
        scratch: &Arena,
    ) -> Result<(), SqlError> {
        self.require_arena(arena)?;
        value.validate(arena)?;
        let replay = super::sequence::finish_replay_cursor(self.pending_replay.take(), scratch)?;
        self.results
            .borrow_mut()
            .push(arena, RoutineInvocationResult { value, replay })
            .map_err(invocation_results::directory_error)
    }

    pub(crate) fn resolve_rows(
        &self,
        routine: &crate::storage::RoutineDef,
        arguments: &[Datum],
        statement_arena: &Arena,
        source_position: Option<usize>,
        input_collation: super::ast::Collation,
        from_item_inlining: bool,
    ) -> Result<Option<invocation_results::ResultBytes>, SqlError> {
        self.require_arena(statement_arena)?;
        let ordinal = self.next.get();
        self.next.set(ordinal + 1);
        if ordinal < self.results.borrow().len() {
            let saved =
                invocation_results::result_at(&self.results.borrow(), statement_arena, ordinal)?;
            let OwnedRoutineResult::Rows(rows) = saved.value else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "SQL routine invocation changed from a scalar expression to a table source"
                ));
            };
            super::sequence::restore_replay_cursor(
                saved.replay,
                super::sequence::ReplayInputPosition::KeepConsumed,
            )?;
            return Ok(Some(rows));
        }
        self.pending_replay
            .set(super::sequence::begin_replay_cursor()?);
        self.pending.set(Some(PendingRoutineInvocation {
            constant_arguments: call_arguments_constant(),
            from_item_inlining,
            plan_owner: super::type_input_plans::owner()?,
            source_position: source_position.map(InvocationSite::Expression),
            input_collation,
            access: super::eval::RoutineCallAccess::Caller,
            target: PendingRoutineTarget::Stored(
                statement_arena
                    .retain(OwnedRoutineCallContract::capture(routine, statement_arena)?)
                    .map_err(|_| {
                        sql_err!(
                            sqlstate::PROGRAM_LIMIT_EXCEEDED,
                            "pending routine type contract exceeds statement memory"
                        )
                    })?,
            ),
            arguments: PendingRoutineInvocation::capture_arguments(arguments, statement_arena)?,
            argument_count: arguments.len(),
        }));
        Err(sql_err!(
            sqlstate::INTERNAL_ROUTINE_INVOCATION,
            "mutable SQL routine invocation is pending"
        ))
    }
}
const SUBQUERY_DEPTH: u32 = 4;

type Outcome = Result<Result<(), SqlError>, WireFull>;

/// A SQL-language function body can contain either ordinary or set-operation
/// queries; no DML statement can cross this boundary.
#[derive(Clone, Copy)]
pub(crate) enum RoutineQuery<'a> {
    Select(&'a Select<'a>),
    Set(&'a SetQuery<'a>),
}

/// A non-final SQL-function statement. It cannot be used as the result, so a
/// command tag or discarded `RETURNING` stream cannot escape the function.
#[derive(Clone, Copy)]
pub(crate) enum RoutinePrelude<'a> {
    Statement(&'a Stmt<'a>),
    Forbidden(&'static str),
}

#[derive(Clone, Copy)]
pub(crate) enum RoutineFunctionResult<'a> {
    Query(&'a RoutineQuery<'a>),
    DataModification(&'a Stmt<'a>),
    Void(&'a Stmt<'a>),
    Forbidden(&'static str),
    /// A body with no statements whose result is not checked.
    Empty,
}

/// A SQL-language function program with one typed final result statement.
/// PostgreSQL runs every preceding statement and takes values only from the final result.
pub(crate) struct RoutineFunctionProgram<'a> {
    /// The text the statements were parsed from: a `RETURN` body's is the
    /// `SELECT` query written around it.
    pub source: &'a str,
    pub preceding: &'a [RoutinePrelude<'a>],
    pub result: RoutineFunctionResult<'a>,
    /// Where the parser's copied tokens were written in `source`.
    pub copies: &'a [super::error_position::SourceCopy],
}

/// What a SQL-language body's final statement must produce.
#[derive(Clone, Copy)]
pub(crate) enum RoutineResultContract<'a> {
    /// A `void` function or a procedure without output parameters.
    Void,
    /// The declared result type, named as PostgreSQL's `format_type_be` does.
    Returns(&'a str),
    /// CREATE with `check_function_bodies` off or polymorphic arguments:
    /// PostgreSQL checks the result at the first call, so the program is
    /// parsed only for its dependencies.
    Deferred,
}

impl<'a> RoutineResultContract<'a> {
    /// The checked contract for a routine's declared result.
    pub(crate) fn declared(
        storage: &Storage,
        txid: u32,
        kind: crate::storage::RoutineKind,
        result_columns: &[crate::storage::RoutineArgumentDef],
        output_parameters: bool,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        Ok(
            match kind.checked_body_result(result_columns, output_parameters) {
                Some(result) => Self::Returns(super::catalog::routine_type_display(
                    storage, txid, result, arena,
                )?),
                None => Self::Void,
            },
        )
    }

    /// The contract of a stored routine at execution time.
    pub(crate) fn stored(
        storage: &Storage,
        txid: u32,
        routine: &crate::storage::RoutineDef,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        Self::declared(
            storage,
            txid,
            routine.kind,
            routine.table_columns().unwrap_or(&[]),
            routine
                .parameters()
                .iter()
                .any(|parameter| parameter.mode.is_output()),
            arena,
        )
    }
}

impl<'a> RoutineResultContract<'a> {
    /// The type named in a result mismatch; `void` when nothing is checked.
    pub(crate) fn name(self) -> &'a str {
        match self {
            Self::Returns(declared) => declared,
            Self::Void | Self::Deferred => "void",
        }
    }
}

/// PostgreSQL's `check_sql_fn_retval` at `CREATE FUNCTION` for a scalar
/// result: the final query returns exactly one column, of a type with an
/// assignment cast to the declared one (an untyped literal resolves to text).
pub(crate) fn check_routine_scalar_result<'a>(
    program: &RoutineFunctionProgram<'a>,
    declared_oid: i32,
    declared: &str,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let mut types = [0; crate::sql::exec::MAX_PROJ];
    let count = match program.result {
        RoutineFunctionResult::Query(RoutineQuery::Select(select)) => {
            let mut count = 0;
            visit_projection_types(select, storage, txid, arena, None, &mut |source, _| {
                if let Some(slot) = types.get_mut(count) {
                    *slot = source;
                }
                count += 1;
                Ok(())
            })?;
            count
        }
        RoutineFunctionResult::Query(RoutineQuery::Set(query)) => {
            let mut columns =
                [crate::sql::types::ColDesc::new("", 0, 0); crate::sql::exec::MAX_PROJ];
            setops::describe_set_body(
                storage,
                query.body,
                txid,
                &mut columns,
                arena,
                Some(&mut types),
                crate::sql::exec::DescriptionTarget::Sql,
                None,
            )?
        }
        _ => return Ok(()),
    };
    if count != 1 {
        return Err(routine_result_width_mismatch(declared, true, count, 1));
    }
    let source = if types[0] == super::types::oid::UNKNOWN {
        ColType::Text.oid()
    } else {
        types[0]
    };
    if super::catalog::can_coerce_assignment(storage, txid, source, declared_oid) {
        return Ok(());
    }
    let actual = super::catalog::format_type_name(storage, txid, source)?;
    let detail = crate::stack_format!(300, "Actual return type is {}.", actual.as_str());
    Err(routine_result_mismatch(declared, detail.as_str()))
}

/// PostgreSQL's `check_sql_stmt_retval` failure for a declared result.
pub(crate) fn routine_result_mismatch(declared: &str, detail: &str) -> SqlError {
    crate::sql::eval::stash_diagnostic(Some(crate::sql::eval::DiagnosticText::copy(detail)), None);
    sql_err!(
        sqlstate::INVALID_FUNCTION_DEFINITION,
        "return type mismatch in function declared to return {}",
        declared
    )
}

/// PostgreSQL's width failure: a scalar result takes exactly one column, and
/// a row result takes one column per field.
pub(crate) fn routine_result_width_mismatch(
    declared: &str,
    scalar: bool,
    returned: usize,
    expected: usize,
) -> SqlError {
    routine_result_mismatch(
        declared,
        if scalar {
            "Final statement must return exactly one column."
        } else if returned > expected {
            "Final statement returns too many columns."
        } else {
            "Final statement returns too few columns."
        },
    )
}

pub(crate) const ROUTINE_RESULT_STATEMENT_DETAIL: &str =
    "Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.";

/// Parses a SQL-language function body. PostgreSQL permits supported SQL
/// statements before the final result; transaction control is rejected only
/// when execution reaches it. `analyse` runs on each statement as parsed, as
/// PostgreSQL's parse analysis does (expanding nested `name.*`).
#[expect(
    clippy::too_many_arguments,
    reason = "routine parsing keeps its result contract, body form and input sources explicit"
)]
pub(crate) fn parse_routine_function_program<'a>(
    body: &'a str,
    arena: &'a Arena,
    result: RoutineResultContract<'_>,
    unquoted: bool,
    analysed: bool,
    routine_name: &'a str,
    parameters: &[crate::storage::RoutineArgumentDef],
    inputs: &'a [super::type_inputs::Binding<'a>],
    validate: impl FnOnce(&super::parser::Parser<'a>) -> Result<(), SqlError>,
    mut analyse: impl FnMut(&'a Stmt<'a>) -> Result<&'a Stmt<'a>, SqlError>,
) -> Result<RoutineFunctionProgram<'a>, SqlError> {
    let mut parser = super::parser::Parser::new(body, arena)
        .and_then(|parser| parser.with_routine_parameters(routine_name, parameters))
        .and_then(|mut parser| parser.record_source_copies().map(|()| parser))
        .map_err(|error| super::error_position::body_parse_error(&error, body))?;
    parser.set_type_inputs(inputs);
    if analysed {
        parser.limit_parameters(u32::try_from(parameters.len()).unwrap_or(u32::MAX));
    }
    let parsed = arena
        .alloc_slice_with(super::parser::statement_capacity(body), |_| None)
        .map_err(|_| arena_full())?;
    let mut count = 0usize;
    loop {
        let statement = parser
            .next_stmt()
            .map_err(|error| super::error_position::body_parse_error(&error, body))?;
        // A call positions the body's analysis errors in the body, whose
        // folded and quoted names the parser copied.
        super::error_position::set_internal_copies(body, parser.source_copies());
        let Some(statement) = statement else { break };
        if let Some((index, at)) = parser.take_undefined_parameter() {
            // PostgreSQL analyses each statement in turn; at a call the
            // cursor points into the body, the function's internal query.
            crate::sql::error_context::blame_statement(count + 1);
            let error = sql_err!(
                sqlstate::UNDEFINED_PARAMETER,
                "there is no parameter ${}",
                index
            );
            let subject = &body[at..at + 1];
            return Err(
                if crate::sql::error_position::client_position(subject).is_some() {
                    crate::sql::error_position::at_subject(error, subject)
                } else {
                    crate::sql::error_position::with_internal_source(body, || {
                        crate::sql::error_position::at_subject(error, subject)
                    })
                },
            );
        }
        let step = if let Some(name) = routine_statement_forbidden(&statement) {
            RoutinePrelude::Forbidden(name)
        } else {
            RoutinePrelude::Statement(analyse(arena.alloc(statement).map_err(|_| arena_full())?)?)
        };
        debug_assert!(count < parsed.len());
        parsed[count] = Some(step);
        count += 1;
    }
    validate(&parser)?;
    // PostgreSQL's parse analysis rejects utilities in a `BEGIN ATOMIC` body
    // before it checks the result.
    if unquoted
        && let Some(tag) = parsed[..count]
            .iter()
            .flatten()
            .find_map(|step| match step {
                RoutinePrelude::Statement(statement) => {
                    super::unquoted_body_unsupported_tag(statement)
                }
                RoutinePrelude::Forbidden(name) => Some(*name),
            })
    {
        return Err(crate::sql::error_context::raised_before_validation(
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "{} is not yet supported in unquoted SQL function body",
                tag
            ),
        ));
    }
    let declared = match result {
        RoutineResultContract::Returns(declared) => Some(declared),
        RoutineResultContract::Void | RoutineResultContract::Deferred => None,
    };
    let Some(last) = count.checked_sub(1).and_then(|index| parsed[index]) else {
        if let Some(declared) = declared {
            return Err(routine_result_mismatch(
                declared,
                ROUTINE_RESULT_STATEMENT_DETAIL,
            ));
        }
        return Ok(RoutineFunctionProgram {
            source: body,
            preceding: &[],
            result: RoutineFunctionResult::Empty,
            copies: parser.source_copies(),
        });
    };
    let result = if let Some(declared) = declared {
        match last {
            RoutinePrelude::Statement(Stmt::Select(query)) => RoutineFunctionResult::Query(
                arena
                    .alloc(RoutineQuery::Select(query))
                    .map_err(|_| arena_full())?,
            ),
            RoutinePrelude::Statement(Stmt::SetQuery(query)) => RoutineFunctionResult::Query(
                arena
                    .alloc(RoutineQuery::Set(query))
                    .map_err(|_| arena_full())?,
            ),
            RoutinePrelude::Statement(statement) if statement_returns_rows(statement) => {
                RoutineFunctionResult::DataModification(statement)
            }
            RoutinePrelude::Statement(_) | RoutinePrelude::Forbidden(_) => {
                // PostgreSQL finds this preparing the final statement.
                crate::sql::error_context::blame_statement(count);
                return Err(routine_result_mismatch(
                    declared,
                    ROUTINE_RESULT_STATEMENT_DETAIL,
                ));
            }
        }
    } else {
        match last {
            RoutinePrelude::Statement(statement) => RoutineFunctionResult::Void(statement),
            RoutinePrelude::Forbidden(statement) => RoutineFunctionResult::Forbidden(statement),
        }
    };
    let preceding = arena
        .alloc_slice_with(count - 1, |index| {
            parsed[index].expect("counted routine step")
        })
        .map_err(|_| arena_full())?;
    Ok(RoutineFunctionProgram {
        source: body,
        preceding,
        result,
        copies: parser.source_copies(),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "routine parsing preserves explicit source maps and their captured nominal authority"
)]
pub(crate) fn parse_stored_routine_function_program<'a>(
    body_kind: crate::storage::RoutineBodyKind,
    body: &'a str,
    arena: &'a Arena,
    result: RoutineResultContract<'_>,
    routine_name: &'a str,
    parameters: &[crate::storage::RoutineArgumentDef],
    inputs: &'a [super::type_inputs::Binding<'a>],
    validate: impl FnOnce(&super::parser::Parser<'a>) -> Result<(), SqlError>,
    analyse: impl FnMut(&'a Stmt<'a>) -> Result<&'a Stmt<'a>, SqlError>,
) -> Result<RoutineFunctionProgram<'a>, SqlError> {
    let (executable, inputs) = if body_kind == crate::storage::RoutineBodyKind::Return {
        use core::fmt::Write;
        let mut query = crate::util::StackStr::<{ crate::storage::ROUTINE_SQL_MAX + 8 }>::new();
        write!(query, "SELECT {body}").map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "routine definition exceeds {} bytes",
                crate::storage::ROUTINE_SQL_MAX
            )
        })?;
        let executable = arena.alloc_str(query.as_str()).map_err(|_| arena_full())?;
        let shifted = arena.alloc_slice_copy(inputs).map_err(|_| arena_full())?;
        for input in shifted.iter_mut() {
            input.start = input.start.checked_add(7).ok_or_else(arena_full)?;
            input.end = input.end.checked_add(7).ok_or_else(arena_full)?;
        }
        (executable, &*shifted)
    } else {
        (body, inputs)
    };
    // A quoted body is analysed only once its argument types are known; a
    // SQL-standard body is analysed at CREATE.
    let analysed = body_kind != crate::storage::RoutineBodyKind::String
        || !matches!(result, RoutineResultContract::Deferred);
    parse_routine_function_program(
        executable,
        arena,
        result,
        body_kind == crate::storage::RoutineBodyKind::Atomic,
        analysed,
        routine_name,
        parameters,
        inputs,
        validate,
        analyse,
    )
}

/// Names a statement an SQL function cannot run, as PostgreSQL's
/// `CreateCommandName` names it in the execution-time error.
pub(crate) fn routine_statement_forbidden(statement: &Stmt<'_>) -> Option<&'static str> {
    Some(match statement {
        Stmt::Begin(_, start) => start.command_name(),
        Stmt::Commit => "COMMIT",
        Stmt::Rollback | Stmt::RollbackToSavepoint(_) => "ROLLBACK",
        Stmt::Savepoint(_) => "SAVEPOINT",
        Stmt::ReleaseSavepoint(_) => "RELEASE",
        Stmt::PrepareTransaction(_) => "PREPARE TRANSACTION",
        Stmt::CommitPrepared(_) => "COMMIT PREPARED",
        Stmt::RollbackPrepared(_) => "ROLLBACK PREPARED",
        Stmt::Vacuum { .. } => "VACUUM",
        _ => return None,
    })
}

/// SQL queries may need the current session's sequence state without needing
/// mutable catalog/DML execution. Keep those capabilities distinct.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RoutineProgramAccess {
    ReadOnly,
    Sequences,
    Engine,
}

/// Whether an SQL function's statement runs only on the routine engine: one
/// that is not a query, or a query with a data-modifying `WITH`.
pub(crate) fn statement_needs_engine(statement: &Stmt<'_>) -> bool {
    match statement {
        Stmt::Select(select) => select.with.iter().any(|cte| cte.dml.is_some()),
        Stmt::SetQuery(query) => query.with.iter().any(|cte| cte.dml.is_some()),
        _ => true,
    }
}

/// Whether `query` calls a function `matches` names, anywhere in it.
pub(crate) fn query_calls_function(
    query: &RoutineQuery<'_>,
    matches: &impl Fn(&str, usize) -> bool,
) -> bool {
    match query {
        RoutineQuery::Select(select) => cte::select_contains_function(select, matches),
        RoutineQuery::Set(query) => {
            query
                .with
                .iter()
                .any(|cte| cte::select_contains_function(cte.query, matches))
                || cte::set_tree_contains_function(query.body, matches)
                || query
                    .order_by
                    .iter()
                    .any(|order| cte::expression_contains_function(order.expression, matches))
                || query
                    .limit
                    .is_some_and(|expr| cte::expression_contains_function(expr, matches))
                || query
                    .offset
                    .is_some_and(|expr| cte::expression_contains_function(expr, matches))
        }
    }
}

pub(crate) fn routine_program_access(program: &RoutineFunctionProgram<'_>) -> RoutineProgramAccess {
    let needs_sequences = |name: &str, _arguments: usize| {
        matches!(
            name,
            "nextval"
                | "currval"
                | "lastval"
                | "setval"
                | "pg_catalog.nextval"
                | "pg_catalog.currval"
                | "pg_catalog.lastval"
                | "pg_catalog.setval"
        )
    };
    let query_access = |query: &RoutineQuery<'_>| {
        let with = match query {
            RoutineQuery::Select(select) => select.with,
            RoutineQuery::Set(query) => query.with,
        };
        if with.iter().any(|cte| cte.dml.is_some()) {
            return RoutineProgramAccess::Engine;
        }
        if query_calls_function(query, &needs_sequences) {
            RoutineProgramAccess::Sequences
        } else {
            RoutineProgramAccess::ReadOnly
        }
    };
    let statement_access = |statement: &Stmt<'_>| match statement {
        Stmt::Select(select) => query_access(&RoutineQuery::Select(select)),
        Stmt::SetQuery(query) => query_access(&RoutineQuery::Set(query)),
        _ => RoutineProgramAccess::Engine,
    };
    let mut access = match program.result {
        RoutineFunctionResult::Query(query) => query_access(query),
        RoutineFunctionResult::Void(statement) => statement_access(statement),
        RoutineFunctionResult::DataModification(_) | RoutineFunctionResult::Forbidden(_) => {
            RoutineProgramAccess::Engine
        }
        RoutineFunctionResult::Empty => RoutineProgramAccess::ReadOnly,
    };
    for step in program.preceding {
        access = access.max(match step {
            RoutinePrelude::Statement(statement) => statement_access(statement),
            RoutinePrelude::Forbidden(_) => RoutineProgramAccess::Engine,
        });
    }
    access
}

/// PostgreSQL rejects transaction control when an SQL function reaches it and
/// VACUUM through its transaction-block check.
pub(crate) fn routine_forbidden_statement_error(statement: &str) -> SqlError {
    if statement == "VACUUM" {
        return sql_err!(
            sqlstate::ACTIVE_SQL_TRANSACTION,
            "VACUUM cannot be executed from a function"
        );
    }
    sql_err!(
        sqlstate::FEATURE_NOT_SUPPORTED,
        "{} is not allowed in an SQL function",
        statement
    )
}

pub(crate) fn statement_returns_rows(statement: &Stmt<'_>) -> bool {
    match statement {
        Stmt::Insert(insert) => !insert.returning.is_empty(),
        Stmt::Update(update) => !update.returning.is_empty(),
        Stmt::Delete(delete) => !delete.returning.is_empty(),
        Stmt::Merge(merge) => !merge.returning.is_empty(),
        Stmt::With { statement, .. } => statement_returns_rows(statement),
        _ => false,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "routine-query execution plumbing"
)]
pub(crate) fn execute_routine_query<'a>(
    query: &RoutineQuery<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    recycling: bool,
    emit: &mut crate::sql::query::RowSink<'_>,
) -> Result<(), SqlError> {
    execute_routine_query_under(
        query, storage, txid, arena, params, recycling, None, None, emit,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "stored routine execution carries its durable identity and result sink"
)]
pub(crate) fn execute_bound_routine_query<'a>(
    query: &RoutineQuery<'a>,
    storage: &Storage,
    routine_slot: usize,
    routine: &crate::storage::RoutineDef,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    recycling: bool,
    sequences: Option<&dyn SequenceAccess>,
    emit: &mut crate::sql::query::RowSink<'_>,
) -> Result<(), SqlError> {
    if routine.body_kind == crate::storage::RoutineBodyKind::String {
        return execute_routine_query_under(
            query, storage, txid, arena, params, recycling, sequences, None, emit,
        );
    }
    let user = super::eval::funcs::system::session_user_owned();
    let path = storage.compute_path(routine.creation_path.as_str(), user.as_str(), txid);
    let dependencies = storage.snapshot_routine_dependencies_for(routine_slot, txid, arena)?;
    execute_routine_query_under(
        query,
        storage,
        txid,
        arena,
        params,
        recycling,
        sequences,
        Some((path, dependencies.view())),
        emit,
    )
}

/// The creator's search path that binds a SQL-standard body; string bodies
/// resolve names when they run.
pub(crate) fn stored_routine_path(
    storage: &Storage,
    routine: &crate::storage::RoutineDef,
    txid: u32,
) -> Option<crate::storage::PathContext> {
    (routine.body_kind != crate::storage::RoutineBodyKind::String).then(|| {
        let user = super::eval::funcs::system::session_user_owned();
        storage.compute_path(routine.creation_path.as_str(), user.as_str(), txid)
    })
}

/// Binds a stored expression's routine and type names to the identities they
/// captured at CREATE, spelled under their current names.
pub(crate) fn bind_stored_expression<'a>(
    expression: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    cte::expand_stored_expression(expression, storage, txid, dependencies, arena)
}

pub(crate) fn bind_routine_parameter_default<'a>(
    source: &str,
    parameter: usize,
    storage: &Storage,
    txid: u32,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    let source = arena.alloc_str(source).map_err(|_| arena_full())?;
    let expression = parse_stored_expression(
        source,
        crate::storage::StoredInputSection::ParameterDefault(parameter as u16),
        storage,
        txid,
        dependencies,
        arena,
    )?;
    cte::expand_stored_expression(expression, storage, txid, dependencies, arena)
}

pub(crate) fn bind_stored_routine_statement<'a>(
    statement: &'a Stmt<'a>,
    storage: &Storage,
    routine_slot: usize,
    routine: &crate::storage::RoutineDef,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
) -> Result<&'a Stmt<'a>, SqlError> {
    if routine.body_kind == crate::storage::RoutineBodyKind::String {
        return Ok(statement);
    }
    let user = super::eval::funcs::system::session_user_owned();
    let path = storage.compute_path(routine.creation_path.as_str(), user.as_str(), txid);
    let dependencies = storage.snapshot_routine_dependencies_for(routine_slot, txid, arena)?;
    bind_routine_statement_source(
        statement,
        storage,
        txid,
        path,
        dependencies.view(),
        arena,
        params,
    )
}

pub(crate) fn bind_routine_statement_source<'a>(
    statement: &'a Stmt<'a>,
    storage: &Storage,
    txid: u32,
    path: crate::storage::PathContext,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    arena: &'a Arena,
    params: &[Datum<'a>],
) -> Result<&'a Stmt<'a>, SqlError> {
    let rebound = match statement {
        Stmt::Select(select) => Stmt::Select(*expand_stored_query_exec(
            select,
            storage,
            txid,
            path,
            dependencies,
            arena,
            params,
        )?),
        Stmt::SetQuery(query) => {
            let body = cte::expand_stored_set_tree_exec(
                query.with,
                query.body,
                storage,
                txid,
                cte::StoredExecutionContext::new(path, dependencies, params),
                arena,
            )?;
            Stmt::SetQuery(SetQuery {
                with: &[],
                body,
                ..*query
            })
        }
        Stmt::Insert(_)
        | Stmt::Update(_)
        | Stmt::Delete(_)
        | Stmt::Merge(_)
        | Stmt::With { .. } => {
            return expand_stored_statement_exec(
                statement,
                storage,
                txid,
                path,
                dependencies,
                arena,
                params,
            );
        }
        _ => return Ok(statement),
    };
    arena
        .alloc(rebound)
        .map(|statement| &*statement)
        .map_err(|_| arena_full())
}

#[expect(
    clippy::too_many_arguments,
    reason = "routine query execution carries its optional creation-time binding"
)]
pub(crate) fn execute_routine_query_under<'a>(
    query: &RoutineQuery<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    recycling: bool,
    sequences: Option<&dyn SequenceAccess>,
    stored: Option<(
        crate::storage::PathContext,
        crate::storage::StoredQueryDependencyView<'a>,
    )>,
    emit: &mut crate::sql::query::RowSink<'_>,
) -> Result<(), SqlError> {
    // Nested SQL owns its input frames; row recycling must not reclaim a
    // caller's frames while that caller is still preparing its arguments.
    let _input_body = input_progress::enter_body();
    match query {
        RoutineQuery::Select(select) => {
            let select = match stored {
                Some((path, dependencies)) => expand_stored_query_exec(
                    select,
                    storage,
                    txid,
                    path,
                    dependencies,
                    arena,
                    params,
                )?,
                None => expand_ctes_exec(select, storage, txid, arena, params, &[])?,
            };
            validate_locking(select, storage, txid, arena)?;
            if recycling {
                select_into_rows_recycling(
                    storage, txid, select, arena, params, None, sequences, emit,
                )
            } else {
                select_into_rows(storage, txid, select, arena, params, None, sequences, emit)
            }
        }
        RoutineQuery::Set(query) => {
            let Some((path, dependencies)) = stored else {
                return setops::set_query_into_rows(
                    storage, txid, query, arena, params, sequences, emit,
                );
            };
            let body = cte::expand_stored_set_tree_exec(
                query.with,
                query.body,
                storage,
                txid,
                cte::StoredExecutionContext::new(path, dependencies, params),
                arena,
            )?;
            let rebound = SetQuery {
                with: &[],
                body,
                ..**query
            };
            let rebound = arena.alloc(rebound).map_err(|_| arena_full())?;
            setops::set_query_into_rows(storage, txid, rebound, arena, params, sequences, emit)
        }
    }
}

enum CastSelectionPhase {
    Analysis,
    Execution,
}

fn selected_cast(
    storage: &Storage,
    txid: u32,
    source_oid: i32,
    target_oid: i32,
    context: super::eval::DefinedCastContext,
    phase: CastSelectionPhase,
) -> Result<Option<super::eval::BoundCast>, SqlError> {
    let select = || {
        let Some((_, definition)) =
            super::catalog::defined_cast_path(storage, txid, source_oid, target_oid)
        else {
            return Ok(None);
        };
        super::catalog::require_cast_context(
            storage,
            txid,
            source_oid,
            target_oid,
            definition.context,
            context,
        )?;
        let identity = |result: crate::storage::RoutineResult| {
            storage
                .routine_type_oid(result.ctype, result.user_type, txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "selected cast type identity is unavailable"
                    )
                })
        };
        let leaf_source_oid = identity(definition.source)?;
        let leaf_target_oid = identity(definition.target)?;
        let (strict, volatility, leakproof) = match definition.method {
            crate::storage::CastMethod::Binary => {
                (true, crate::storage::RoutineVolatility::Immutable, true)
            }
            crate::storage::CastMethod::InOut => {
                let properties =
                    super::catalog::builtin_inout_cast_properties(leaf_source_oid, leaf_target_oid);
                (
                    true,
                    if properties.is_some_and(|(volatile, _)| !volatile) {
                        crate::storage::RoutineVolatility::Stable
                    } else {
                        crate::storage::RoutineVolatility::Volatile
                    },
                    properties.is_some_and(|(_, leakproof)| leakproof),
                )
            }
            crate::storage::CastMethod::Function(oid) => {
                let slot = storage.routine_slot_by_oid(oid, txid).ok_or_else(|| {
                    sql_err!(sqlstate::UNDEFINED_FUNCTION, "cast function does not exist")
                })?;
                let attributes = storage.routine_for(slot, txid).attributes;
                (
                    attributes.strict,
                    attributes.volatility,
                    attributes.leakproof,
                )
            }
        };
        Ok(Some(super::eval::BoundCast {
            source_oid,
            target_oid,
            leaf_source_oid,
            leaf_target_oid,
            definition,
            context,
            strict,
            volatility,
            leakproof,
        }))
    };
    match phase {
        CastSelectionPhase::Analysis => {
            input_progress::cast_selection(source_oid, target_oid, context, select)
        }
        CastSelectionPhase::Execution => {
            input_progress::cast_definition(source_oid, target_oid, context, select)
        }
    }
}

/// Bridges expression evaluation to the catalog without retaining its locks.
pub(super) struct StorageCatalog<'storage, 'workspace, 'invocation, 'statement> {
    storage: &'storage Storage,
    routine_workspace: &'workspace Arena,
    txid: u32,
    invocations: Option<&'invocation RoutineInvocationState>,
    statement_arena: Option<&'statement Arena>,
}

pub(super) fn storage_catalog<'storage, 'workspace>(
    storage: &'storage Storage,
    routine_workspace: &'workspace Arena,
    txid: u32,
) -> StorageCatalog<'storage, 'workspace, 'static, 'static> {
    StorageCatalog {
        storage,
        routine_workspace,
        txid,
        invocations: None,
        statement_arena: None,
    }
}

/// Runs `function_oid`, a user-defined operator's function, on two values
/// under `collation`.
pub(crate) fn execute_operator_function<'a>(
    storage: &Storage,
    txid: u32,
    function_oid: i32,
    left: Datum<'a>,
    right: Datum<'a>,
    collation: super::ast::Collation,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let slot = storage
        .routine_slot_by_oid(function_oid, txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "operator function does not exist"
            )
        })?;
    storage_catalog(storage, arena, txid)
        .execute_routine(
            slot,
            &storage.routine_for(slot, txid),
            &[left, right],
            collation,
            super::eval::RoutineCallAccess::Caller,
            input_progress::invocation_site(),
            arena,
        )?
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INVALID_FUNCTION_DEFINITION,
                "operator function produced no scalar result"
            )
        })
}

pub(crate) fn execute_index_comparison<'a>(
    storage: &Storage,
    txid: u32,
    function_oid: i32,
    left: Datum<'a>,
    right: Datum<'a>,
    arena: &'a Arena,
) -> Result<core::cmp::Ordering, SqlError> {
    let slot = storage
        .routine_slot_by_oid(function_oid, txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "index support function does not exist"
            )
        })?;
    let catalog = storage_catalog(storage, arena, txid);
    let result = catalog
        .execute_routine(
            slot,
            &storage.routine_for(slot, txid),
            &[left, right],
            super::ast::Collation::None,
            super::eval::RoutineCallAccess::Caller,
            input_progress::invocation_site(),
            arena,
        )?
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INVALID_FUNCTION_DEFINITION,
                "index comparison function produced no scalar result"
            )
        })?;
    let comparison = match result {
        Datum::Int4(value) => value,
        Datum::Null => {
            return Err(sql_err!(
                sqlstate::NULL_VALUE_NOT_ALLOWED,
                "index comparison function returned null"
            ));
        }
        _ => {
            return Err(sql_err!(
                sqlstate::INVALID_FUNCTION_DEFINITION,
                "index comparison function must return integer"
            ));
        }
    };
    Ok(comparison.cmp(&0))
}

/// The result of operator call `schema.name` over `arguments` a built-in
/// operator gives: one of `pg_catalog`'s geometric or prefix operators by
/// any search path, or another `pg_catalog` operator named so.
pub(crate) fn builtin_operator_call_result(
    schema: Option<&str>,
    name: &str,
    arguments: &[i32],
) -> Option<ColType> {
    let catalog = schema.is_none_or(|schema| schema.eq_ignore_ascii_case("pg_catalog"));
    if catalog && let Some(ctype) = super::eval::funcs::geometry::operator_result(name, arguments) {
        return Some(ctype);
    }
    if (arguments.len() == 1 && catalog)
        || schema.is_some_and(|schema| schema.eq_ignore_ascii_case("pg_catalog"))
    {
        return builtin_operator_result(name, arguments);
    }
    None
}

pub(crate) fn builtin_operator_result(name: &str, arguments: &[i32]) -> Option<ColType> {
    if let Some(result) = super::eval::funcs::geometry::operator_result(name, arguments) {
        return Some(result);
    }
    if arguments
        .iter()
        .any(|oid| matches!(ColType::from_oid(*oid), Some(ColType::Geometry(_))))
    {
        return None;
    }
    if let [operand] = *arguments {
        // `!!` is the one built-in prefix operator the parser leaves as an
        // operator call: `tsquery_not`.
        return (name == "!!"
            && matches!(
                operand,
                crate::sql::types::oid::TSQUERY | crate::sql::types::oid::UNKNOWN
            ))
        .then_some(ColType::TsQuery);
    }
    if arguments.len() != 2 {
        return None;
    }
    let operator = super::ast::BinaryOp::from_operator_name(name)?;
    super::exec::builtin_binary_type(&operator, arguments[0], arguments[1])
        .ok()
        .and_then(|(oid, _)| ColType::from_oid(oid))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RoutineInputContext {
    Scalar,
    Table,
    Procedure,
}

pub(super) struct RoutineCallInputs<'call, 'expression> {
    pub arguments: &'call [&'expression Expr<'expression>],
    pub argument_type_oids: &'call [i32],
    pub argument_collation:
        &'call dyn Fn(
            &'expression Expr<'expression>,
        ) -> Result<Option<super::eval::DerivedCollation>, SqlError>,
    pub mapping: &'call [u8; crate::storage::MAX_ROUTINE_ARGUMENTS],
    pub variadic: bool,
    pub context: RoutineInputContext,
}

pub(super) struct CompletedRoutineInputs<'a> {
    pub values: &'a [Datum<'a>],
    pub input_collation: super::ast::Collation,
}

impl StorageCatalog<'_, '_, '_, '_> {
    /// Bind inputs before effects and evaluate them once under their SQL context.
    /// None means a strict call was suppressed by a null input. Only scalar
    /// calls suppress runtime effects for constant nulls; table calls first
    /// evaluate every reached input.
    pub(super) fn prepare_routine_inputs<'a>(
        &self,
        slot: usize,
        declared: &mut crate::storage::RoutineDef,
        inputs: RoutineCallInputs<'_, 'a>,
        evaluate: &mut dyn FnMut(&'a Expr<'a>) -> Result<Datum<'a>, SqlError>,
        arena: &'a Arena,
    ) -> Result<Option<CompletedRoutineInputs<'a>>, SqlError> {
        use super::eval::CatalogAccess as _;
        let _input_scope = input_progress::enter();
        let RoutineCallInputs {
            arguments,
            argument_type_oids,
            argument_collation,
            mapping,
            variadic,
            context,
        } = inputs;
        if arguments.len() != argument_type_oids.len() || arguments.len() > mapping.len() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "routine input metadata has inconsistent lengths"
            ));
        }
        self.storage.require_routine_execute(slot, self.txid)?;
        let captured = input_progress::definition(declared, slot, self.storage, self.txid, arena)?;
        let mut input_type_oids =
            [super::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut default_expressions = [None; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut argument_collations = [None; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut conversion_collations = [None; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut default_collations = [None; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut call_collation = None;
        let default_dependencies = if captured.is_none()
            && (0..declared.argument_count)
                .any(|index| !mapping[..arguments.len()].contains(&(index as u8)))
        {
            Some(
                self.storage
                    .snapshot_routine_dependencies_for(slot, self.txid, arena)?,
            )
        } else {
            None
        };
        for input_index in 0..declared.argument_count {
            for (call_index, expression) in arguments.iter().enumerate() {
                if usize::from(mapping[call_index]) == input_index {
                    let derived = argument_collation(expression)?;
                    argument_collations[call_index] = derived;
                    conversion_collations[call_index] =
                        argument_collation(super::eval::coercion_source(expression))?;
                }
            }
            let parameter = declared
                .parameter_for_input(input_index)
                .expect("input signature has a declared parameter");
            let expanded_variadic = !variadic
                && matches!(
                    parameter.mode,
                    crate::storage::RoutineParameterMode::Variadic { .. }
                );
            let supplied = mapping[..arguments.len()]
                .iter()
                .position(|mapped| usize::from(*mapped) == input_index);
            // `coerce_record_to_complex`: only a row constructor or a whole
            // row converts from `record` to a composite parameter.
            if let Some(call_index) = supplied
                && argument_type_oids[call_index] == super::types::oid::RECORD
                && let Expr::Cast { operand, .. } = arguments[call_index]
                && !operand.is_row_constructor()
                && let Some(target) = self
                    .storage
                    .routine_type_oid(parameter.ctype, parameter.user_type, self.txid)
                    .filter(|&target| target != super::types::oid::RECORD)
            {
                return Err(crate::sql::error_position::at_expression(
                    sql_err!(
                        sqlstate::CANNOT_COERCE,
                        "cannot cast type record to {}",
                        crate::sql::catalog::format_type_name(self.storage, self.txid, target)?
                            .as_str()
                    ),
                    arguments[call_index],
                ));
            }
            // An unknown literal converts to its parameter's type while the
            // call is analysed, before any argument is evaluated.
            if let Some(call_index) = supplied
                && !expanded_variadic
                && let Expr::Str(text) = arguments[call_index]
                && argument_type_oids[call_index] == super::types::oid::UNKNOWN
                && let Some(target) =
                    self.storage
                        .routine_type_oid(parameter.ctype, parameter.user_type, self.txid)
            {
                crate::sql::catalog::validate_literal_input(
                    self.storage,
                    self.txid,
                    text,
                    target,
                    arena,
                )
                .map_err(|error| crate::sql::error_position::at_subject(error, text))?;
            }
            if let Some(call_index) = supplied
                && let ColType::Composite(Some(composite)) = parameter.ctype
            {
                check_row_constructor_fields(
                    arguments[call_index],
                    composite,
                    self.storage,
                    self.txid,
                    arena,
                )?;
            }
            input_type_oids[input_index] = match supplied {
                Some(call_index) if !expanded_variadic => argument_type_oids[call_index],
                _ => self
                    .storage
                    .routine_type_oid(parameter.ctype, parameter.user_type, self.txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "routine parameter type identity is unavailable"
                        )
                    })?,
            };
            if supplied.is_none() {
                let default = parameter.mode.default().ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "resolved routine is missing a required argument"
                    )
                })?;
                default_expressions[input_index] = Some(bind_routine_parameter_default(
                    default.as_str(),
                    declared
                        .parameters()
                        .iter()
                        .enumerate()
                        .filter(|(_, parameter)| parameter.mode.is_input())
                        .nth(input_index)
                        .expect("input signature has a declared parameter")
                        .0,
                    self.storage,
                    self.txid,
                    captured
                        .map(|definition| definition.dependencies())
                        .unwrap_or_else(|| {
                            default_dependencies
                                .as_ref()
                                .expect("omitted inputs capture default dependencies")
                                .view()
                        }),
                    arena,
                )?);
                let expression = default_expressions[input_index].expect("default was bound");
                let derived = argument_collation(expression)?;
                default_collations[input_index] = derived;
            }
        }
        let input_count = declared.argument_count;
        self.storage
            .bind_routine_call(declared, &input_type_oids[..input_count], self.txid)
            .ok_or_else(|| {
                // The call no longer resolves, as when the stored expression
                // is parsed again after a column's type changed.
                crate::sql::error_position::missing_function(
                    crate::sql::error_position::full_message_error(
                        sqlstate::UNDEFINED_FUNCTION,
                        |text| {
                            let _ = write!(text, "function {}(", declared.name.as_str());
                            for (index, oid) in input_type_oids[..input_count].iter().enumerate() {
                                if index != 0 {
                                    let _ = text.write_str(", ");
                                }
                                let _ = text.write_str(
                                    crate::sql::catalog::format_type_oid(
                                        self.storage,
                                        self.txid,
                                        *oid,
                                        -1,
                                    )
                                    .as_str(),
                                );
                            }
                            let _ = text.write_str(") does not exist");
                            Ok(())
                        },
                    ),
                )
            })?;
        self.storage
            .bind_record_arguments(declared, &input_type_oids[..input_count], self.txid);
        let routine = &*declared;
        for (input_index, argument) in routine.arguments().iter().enumerate() {
            for (call_index, expression) in arguments.iter().enumerate() {
                if usize::from(mapping[call_index]) == input_index
                    && !matches!(expression, Expr::BoundDefault { .. })
                {
                    let derived = super::eval::DerivedCollation::for_input_type(
                        argument_collations[call_index],
                        argument.ctype,
                    );
                    call_collation =
                        super::eval::merge_derived_collations(call_collation, derived)?;
                }
            }
        }
        let input_contract = |input_index: usize, expanded: bool| {
            let mut argument = routine.arguments()[input_index];
            if expanded {
                let ColType::Array(element) = argument.ctype else {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "variadic parameter is not an array"
                    ));
                };
                argument.ctype = element.to_coltype();
            }
            let expected = self
                .storage
                .routine_type_oid(argument.ctype, argument.user_type, self.txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "routine argument type identity is unavailable"
                    )
                })?;
            Ok((argument, expected))
        };
        let coerce_input = |value: Datum<'a>,
                            source,
                            argument: crate::storage::RoutineArgumentDef,
                            expected,
                            input_collation| {
            if source != expected
                && let Some(cast) = self.execute_defined_cast(
                    source,
                    expected,
                    -1,
                    value,
                    super::eval::DefinedCastContext::Implicit,
                    input_collation,
                    arena,
                    None,
                )?
            {
                return Ok(cast);
            }
            super::exec::coerce_routine_argument(
                value,
                argument,
                self.storage,
                self.txid,
                arena,
                None,
            )
        };
        let classify_input = |expression: &Expr<'_>, source, expected| -> Result<bool, SqlError> {
            // CALL evaluates ordinary expressions at execution time. Unknown
            // literals are converted during PostgreSQL parse analysis, including
            // a direct explicit cast from an unknown literal.
            if context == RoutineInputContext::Procedure
                && !matches!(
                    expression,
                    Expr::Str(_)
                        | Expr::Null
                        | Expr::Cast {
                            operand: Expr::Str(_),
                            ..
                        }
                )
            {
                return Ok(false);
            }
            if super::eval::constant_evaluation(expression, Some(self))?
                == Some(super::eval::ExpressionEvaluation::Runtime)
                || matches!(
                    crate::storage::NamedTypeKind::from_oid(expected),
                    Some((crate::storage::NamedTypeKind::Domain, _, _))
                )
                || (source != expected
                    && self.cast_evaluation(source, expected)?
                        == Some(super::eval::ExpressionEvaluation::Runtime))
            {
                return Ok(false);
            }
            Ok(true)
        };
        let constant_input = |expression: &Expr<'_>, source, expected, parameter, written| {
            let value = input_progress::value(
                input_progress::InputSite::Classification {
                    routine: crate::storage::routine_oid(routine),
                    parameter,
                    written,
                },
                arena,
                || classify_input(expression, source, expected).map(Datum::Bool),
            )?;
            match value {
                Datum::Bool(constant) => Ok(constant),
                _ => Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "retained input classification changed type"
                )),
            }
        };
        let mut constant_values = [None; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut constant_defaults = [None; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut constant_null = false;
        for input_index in 0..declared.argument_count {
            let parameter = declared
                .parameter_for_input(input_index)
                .expect("input signature has a declared parameter");
            let expanded_variadic = !variadic
                && matches!(
                    parameter.mode,
                    crate::storage::RoutineParameterMode::Variadic { .. }
                );
            let (argument, expected) = input_contract(input_index, expanded_variadic)?;
            for (call_index, expression) in arguments.iter().enumerate() {
                if usize::from(mapping[call_index]) != input_index {
                    continue;
                }
                let source = argument_type_oids[call_index];
                if constant_input(expression, source, expected, input_index, Some(call_index))? {
                    let value = input_progress::value(
                        input_progress::InputSite::Argument {
                            routine: crate::storage::routine_oid(routine),
                            parameter: input_index,
                            written: Some(call_index),
                            source,
                            target: expected,
                        },
                        arena,
                        || {
                            coerce_input(
                                evaluate(expression)?,
                                source,
                                argument,
                                expected,
                                conversion_collations[call_index].map_or(
                                    super::ast::Collation::None,
                                    super::eval::DerivedCollation::input_collation,
                                ),
                            )
                        },
                    )?;
                    constant_values[call_index] = Some(value);
                    // A null array member does not make the array null.
                    constant_null |= !expanded_variadic && value.is_null();
                }
            }
            if let Some(expression) = default_expressions[input_index] {
                let (argument, expected) = input_contract(input_index, false)?;
                let source = input_type_oids[input_index];
                if constant_input(expression, source, expected, input_index, None)? {
                    let value = input_progress::value(
                        input_progress::InputSite::Argument {
                            routine: crate::storage::routine_oid(routine),
                            parameter: input_index,
                            written: None,
                            source,
                            target: expected,
                        },
                        arena,
                        || {
                            coerce_input(
                                evaluate(expression)?,
                                source,
                                argument,
                                expected,
                                default_collations[input_index].map_or(
                                    super::ast::Collation::None,
                                    super::eval::DerivedCollation::input_collation,
                                ),
                            )
                        },
                    )?;
                    constant_defaults[input_index] = Some(value);
                    constant_null |= value.is_null();
                }
            }
        }
        // Check every constant input for errors before suppressing runtime
        // effects, including defaults inserted into the declared signature.
        if context == RoutineInputContext::Scalar && declared.attributes.strict && constant_null {
            return Ok(None);
        }
        let completed = arena
            .alloc_slice_with(declared.argument_count, |_| Datum::Null)
            .map_err(|_| arena_full())?;
        let mut variadic_values = [Datum::Null; crate::storage::MAX_ROUTINE_ARGUMENTS];
        // PostgreSQL orders named inputs and inserted defaults by the declared
        // signature before execution; spelling order cannot reorder effects.
        for input_index in 0..declared.argument_count {
            let parameter = declared
                .parameter_for_input(input_index)
                .expect("input signature has a declared parameter");
            let mut supplied = false;
            let mut variadic_count = 0usize;
            let expanded_variadic = !variadic
                && default_expressions[input_index].is_none()
                && matches!(
                    parameter.mode,
                    crate::storage::RoutineParameterMode::Variadic { .. }
                );
            let (argument, expected) = input_contract(input_index, expanded_variadic)?;
            for (call_index, expression) in arguments.iter().enumerate() {
                if usize::from(mapping[call_index]) != input_index {
                    continue;
                }
                let value = match constant_values[call_index] {
                    Some(value) => value,
                    None => input_progress::value(
                        input_progress::InputSite::Argument {
                            routine: crate::storage::routine_oid(routine),
                            parameter: input_index,
                            written: Some(call_index),
                            source: argument_type_oids[call_index],
                            target: expected,
                        },
                        arena,
                        || {
                            coerce_input(
                                evaluate(expression)?,
                                argument_type_oids[call_index],
                                argument,
                                expected,
                                conversion_collations[call_index].map_or(
                                    super::ast::Collation::None,
                                    super::eval::DerivedCollation::input_collation,
                                ),
                            )
                        },
                    )?,
                };
                supplied = true;
                if expanded_variadic {
                    variadic_values[variadic_count] = value;
                    variadic_count += 1;
                } else {
                    completed[input_index] = value;
                }
            }
            if expanded_variadic && supplied {
                let ColType::Array(element) = routine.arguments()[input_index].ctype else {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "variadic parameter is not an array"
                    ));
                };
                // The call forms the variadic array.
                completed[input_index] = Datum::Array {
                    element,
                    raw: super::array::build(&variadic_values[..variadic_count], arena)?,
                };
            } else if supplied {
                continue;
            } else if let Some(expression) = default_expressions[input_index] {
                completed[input_index] = match constant_defaults[input_index] {
                    Some(value) => value,
                    None => input_progress::value(
                        input_progress::InputSite::Argument {
                            routine: crate::storage::routine_oid(routine),
                            parameter: input_index,
                            written: None,
                            source: input_type_oids[input_index],
                            target: expected,
                        },
                        arena,
                        || {
                            coerce_input(
                                evaluate(expression)?,
                                input_type_oids[input_index],
                                argument,
                                expected,
                                default_collations[input_index].map_or(
                                    super::ast::Collation::None,
                                    super::eval::DerivedCollation::input_collation,
                                ),
                            )
                        },
                    )?,
                };
            } else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "resolved routine is missing a required argument"
                ));
            }
        }
        if declared.attributes.strict && completed.iter().any(Datum::is_null) {
            return Ok(None);
        }
        Ok(Some(CompletedRoutineInputs {
            values: completed,
            input_collation: call_collation.map_or(
                super::ast::Collation::None,
                super::eval::DerivedCollation::input_collation,
            ),
        }))
    }

    /// The composite rowtype fields of a table or view: column name, resolved
    /// type OID, and a NULL value per column — the shape `json_populate_record`
    /// and rowtype casts populate from.
    fn rowtype_fields<'a>(
        &self,
        type_oid: i32,
        arena: &'a Arena,
    ) -> Result<&'a [super::types::RecordField<'a>], SqlError> {
        let field_type_oid = |ctype: ColType,
                              user_type: Option<crate::storage::UserTypeName>|
         -> Result<i32, SqlError> {
            match user_type {
                Some(identity) => self
                    .storage
                    .user_type_identity_oid(identity, matches!(ctype, ColType::Array(_)), self.txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "composite field type identity is unavailable"
                        )
                    }),
                None => Ok(ctype.oid()),
            }
        };
        let mut columns = ArenaList::new(arena);
        if let Some(slot) =
            super::catalog::table_slot_by_row_type_oid(self.storage, self.txid, type_oid, false)
        {
            for column in self.storage.table_def(slot, self.txid).columns() {
                let name = arena
                    .alloc_str(column.name.as_str())
                    .map_err(|_| arena_full())?;
                let field_oid = field_type_oid(column.ctype, column.user_type)?;
                columns
                    .push(super::types::RecordField {
                        name,
                        type_oid: field_oid,
                        type_mod: -1,
                        value: Datum::Null,
                    })
                    .map_err(|_| arena_full())?;
            }
            return Ok(columns.as_slice());
        }
        let slot =
            super::catalog::view_slot_by_row_type_oid(self.storage, self.txid, type_oid, false)
                .ok_or_else(|| {
                    sql_err!(sqlstate::INTERNAL_ERROR, "view rowtype OID is not a view")
                })?;
        let view = self.storage.view(slot);
        let count = view.columns_for(self.txid).names().len();
        let described = arena
            .alloc_slice_with(count, |_| super::types::ColDesc::new("", 0, 0))
            .map_err(|_| arena_full())?;
        let count = super::catalog::describe_view(&view, self.txid, arena, described)?;
        for column in &described[..count] {
            let name = arena.alloc_str(column.name).map_err(|_| arena_full())?;
            columns
                .push(super::types::RecordField {
                    name,
                    type_oid: column.type_oid,
                    type_mod: column.type_mod,
                    value: Datum::Null,
                })
                .map_err(|_| arena_full())?;
        }
        Ok(columns.as_slice())
    }

    fn coerce_result<'a>(
        &self,
        value: Datum<'a>,
        target: crate::storage::RoutineResult,
        arena: &'a Arena,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<Datum<'a>, SqlError> {
        super::exec::coerce_routine_argument(
            value,
            crate::storage::RoutineArgumentDef {
                name: crate::storage::SqlName::EMPTY,
                ctype: target.ctype,
                user_type: target.user_type,
            },
            self.storage,
            self.txid,
            arena,
            sequences,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "cast execution preserves target type modifier and input collation"
    )]
    /// Runs the user-defined cast from `source_oid` to `target_oid` on
    /// `value`.
    fn execute_defined_cast<'a>(
        &self,
        source_oid: i32,
        target_oid: i32,
        target_type_mod: i32,
        value: Datum<'a>,
        context: super::eval::DefinedCastContext,
        input_collation: super::ast::Collation,
        arena: &'a Arena,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        let Some(cast) = self.bind_defined_cast(source_oid, target_oid, context)? else {
            return Ok(None);
        };
        self.execute_cast_path(
            &cast,
            cast.source_oid,
            cast.target_oid,
            target_type_mod,
            value,
            input_collation,
            arena,
            sequences,
        )
        .map(Some)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "selected cast execution preserves target type modifier and input collation"
    )]
    fn execute_cast_path<'a>(
        &self,
        selected: &super::eval::BoundCast,
        source_oid: i32,
        target_oid: i32,
        target_type_mod: i32,
        value: Datum<'a>,
        input_collation: super::ast::Collation,
        arena: &'a Arena,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<Datum<'a>, SqlError> {
        let source_base = self
            .storage
            .domain_base_type_for_oid(source_oid, self.txid)
            .map(ColType::oid);
        let target_base = match crate::storage::NamedTypeKind::from_oid(target_oid) {
            Some((crate::storage::NamedTypeKind::Domain, creation, false)) => {
                let target = crate::storage::TypeDefinitionTarget::by_creation(
                    self.storage,
                    crate::storage::NamedTypeKind::Domain,
                    creation,
                )?;
                let domain = self
                    .storage
                    .read_domain_definition(target, self.txid)?
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_OBJECT,
                            "cast target domain is unavailable"
                        )
                    })?;
                Some((domain.base.oid(), domain.base_type_mod))
            }
            _ => None,
        };
        if source_base.is_some() || target_base.is_some() {
            let value = self.execute_cast_path(
                selected,
                source_base.unwrap_or(source_oid),
                target_base.map_or(target_oid, |(oid, _)| oid),
                target_base.map_or(target_type_mod, |(_, type_mod)| type_mod),
                value,
                input_collation,
                arena,
                sequences,
            )?;
            return if target_base.is_some() {
                let target = self
                    .storage
                    .routine_result_for_oid(target_oid, self.txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_OBJECT,
                            "cast target type is unavailable"
                        )
                    })?;
                self.coerce_result(value, target, arena, sequences)
            } else {
                Ok(value)
            };
        }
        if source_oid != selected.leaf_source_oid || target_oid != selected.leaf_target_oid {
            let source = self.storage.routine_result_for_oid(source_oid, self.txid);
            let target = self.storage.routine_result_for_oid(target_oid, self.txid);
            if let (
                Some(crate::storage::RoutineResult {
                    ctype: ColType::Array(source),
                    ..
                }),
                Some(crate::storage::RoutineResult {
                    ctype: ColType::Array(target),
                    ..
                }),
            ) = (source, target)
            {
                let (raw, stored_element) = match value {
                    Datum::Null => return Ok(Datum::Null),
                    Datum::Array { element, raw } => (raw, element),
                    _ => {
                        return Err(sql_err!(
                            sqlstate::DATATYPE_MISMATCH,
                            "selected array cast source is not an array"
                        ));
                    }
                };
                let shape = crate::sql::array::shape(raw).expect("array datum invariant");
                let items = crate::sql::array::alloc_items(arena, shape.element_count())?;
                for (out, input) in items
                    .iter_mut()
                    .zip(crate::sql::array::elements(raw, stored_element))
                {
                    *out = self.execute_cast_path(
                        selected,
                        source.element_oid(),
                        target.element_oid(),
                        target_type_mod,
                        input,
                        input_collation,
                        arena,
                        sequences,
                    )?;
                }
                return Ok(Datum::Array {
                    element: target,
                    raw: crate::sql::array::build_shaped(items, shape, arena)?,
                });
            }
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "selected cast path no longer matches its declared types"
            ));
        }
        let cast = selected.definition;
        let context = selected.context;
        let result = match cast.method {
            crate::storage::CastMethod::Binary => value,
            crate::storage::CastMethod::InOut if value.is_null() => Datum::Null,
            crate::storage::CastMethod::InOut => {
                let text = super::eval::datum_to_text(value, arena)?;
                self.coerce_result(Datum::Text(text), cast.target, arena, sequences)?
            }
            crate::storage::CastMethod::Function(slot) => {
                let slot = self
                    .storage
                    .routine_slot_by_oid(slot, self.txid)
                    .ok_or_else(|| {
                        sql_err!(sqlstate::UNDEFINED_FUNCTION, "cast function does not exist")
                    })?;
                self.storage.require_routine_execute(slot, self.txid)?;
                let mut routine = self.storage.routine_for(slot, self.txid);
                routine.attributes.strict = selected.strict;
                let mut arguments = [Datum::Null; crate::storage::MAX_ROUTINE_ARGUMENTS];
                arguments[0] = value;
                if routine.argument_count >= 2 {
                    arguments[1] = Datum::Int4(target_type_mod);
                }
                if routine.argument_count == 3 {
                    arguments[2] =
                        Datum::Bool(matches!(context, super::eval::DefinedCastContext::Explicit));
                }
                self.execute_routine(
                    slot,
                    &routine,
                    &arguments[..routine.argument_count],
                    input_collation,
                    super::eval::RoutineCallAccess::Caller,
                    input_progress::invocation_site(),
                    arena,
                )?
                .unwrap_or(Datum::Null)
            }
        };
        self.coerce_result(result, cast.target, arena, sequences)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "selected operator contract includes its expression collation"
    )]
    fn execute_catalog_operator<'a>(
        &self,
        schema: Option<&str>,
        name: &str,
        arguments: &[Datum<'a>],
        argument_type_oids: &[i32],
        input_collation: super::ast::Collation,
        argument_collations: &[super::ast::Collation],
        nulls: super::eval::OperatorNulls,
        arena: &'a Arena,
    ) -> Result<Option<super::eval::OperatorEvaluation<'a>>, SqlError> {
        if arguments.len() != argument_type_oids.len()
            || arguments.len() != argument_collations.len()
            || !(1..=2).contains(&arguments.len())
        {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "operator expression has an invalid argument contract"
            ));
        }
        let mut builtin_arguments = [Datum::Null; 2];
        let mut builtin_oids = [crate::sql::types::oid::UNKNOWN; 2];
        builtin_arguments[..arguments.len()].copy_from_slice(arguments);
        builtin_oids[..argument_type_oids.len()].copy_from_slice(argument_type_oids);
        if arguments.len() == 2 {
            let left = ColType::from_oid(builtin_oids[0]);
            let right = ColType::from_oid(builtin_oids[1]);
            match (left, right) {
                (None, Some(ColType::Geometry(known)))
                    if builtin_oids[0] == crate::sql::types::oid::UNKNOWN =>
                {
                    if let Some(kind) =
                        super::eval::funcs::geometry::unknown_operand_kind(name, known, true)
                    {
                        builtin_arguments[0] = super::eval::cast_to(
                            builtin_arguments[0],
                            ColType::Geometry(kind),
                            arena,
                        )?;
                        builtin_oids[0] = ColType::Geometry(kind).oid();
                    }
                }
                (Some(ColType::Geometry(known)), None)
                    if builtin_oids[1] == crate::sql::types::oid::UNKNOWN =>
                {
                    if let Some(kind) =
                        super::eval::funcs::geometry::unknown_operand_kind(name, known, false)
                    {
                        builtin_arguments[1] = super::eval::cast_to(
                            builtin_arguments[1],
                            ColType::Geometry(kind),
                            arena,
                        )?;
                        builtin_oids[1] = ColType::Geometry(kind).oid();
                    }
                }
                _ => {}
            }
        }
        if schema.is_none_or(|schema| schema.eq_ignore_ascii_case("pg_catalog"))
            && let Some(result) = super::eval::funcs::geometry::operator(
                name,
                &builtin_arguments[..arguments.len()],
                &builtin_oids[..argument_type_oids.len()],
                arena,
            )
        {
            return result.map(|value| {
                Some(super::eval::OperatorEvaluation {
                    value,
                    first_argument: builtin_arguments[0],
                })
            });
        }
        let (left_oid, right_oid) = if argument_type_oids.len() == 1 {
            (None, Some(argument_type_oids[0]))
        } else {
            (Some(argument_type_oids[0]), Some(argument_type_oids[1]))
        };
        let Some(slot) = self
            .storage
            .operator_slot_for_oids(schema, name, left_oid, right_oid, self.txid)?
        else {
            return Ok(None);
        };
        let operator = self.storage.operator_for(slot, self.txid);
        let mut expected = [crate::storage::RoutineResult::TEXT; 2];
        let mut expected_count = 0usize;
        for argument in [operator.signature.left, operator.signature.right]
            .into_iter()
            .flatten()
        {
            expected[expected_count] = argument;
            expected_count += 1;
        }
        if expected_count != arguments.len() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "operator catalog signature has an invalid arity"
            ));
        }
        let mut coerced = [Datum::Null; 2];
        for index in 0..expected_count {
            let expected_oid = self
                .storage
                .routine_type_oid(expected[index].ctype, expected[index].user_type, self.txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "operator argument type identity is unavailable"
                    )
                })?;
            coerced[index] = if argument_type_oids[index] == expected_oid {
                self.coerce_result(arguments[index], expected[index], arena, None)?
            } else if let Some(cast) = self.execute_defined_cast(
                argument_type_oids[index],
                expected_oid,
                -1,
                arguments[index],
                super::eval::DefinedCastContext::Implicit,
                argument_collations[index],
                arena,
                None,
            )? {
                cast
            } else {
                self.coerce_result(arguments[index], expected[index], arena, None)?
            };
        }
        let function_oid = operator
            .implementation
            .routine()
            .ok_or_else(|| sql_err!(sqlstate::UNDEFINED_FUNCTION, "operator is only a shell"))?;
        let function = self
            .storage
            .routine_slot_by_oid(function_oid, self.txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator function does not exist"
                )
            })?;
        self.storage.require_routine_execute(function, self.txid)?;
        if nulls == super::eval::OperatorNulls::ReturnNull
            && coerced[..expected_count].iter().any(Datum::is_null)
        {
            return Ok(Some(super::eval::OperatorEvaluation {
                value: Datum::Null,
                first_argument: coerced[0],
            }));
        }
        self.execute_routine(
            function,
            &self.storage.routine_for(function, self.txid),
            &coerced[..expected_count],
            input_collation,
            super::eval::RoutineCallAccess::Caller,
            input_progress::invocation_site(),
            arena,
        )?
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "operator function produced no scalar result"
            )
        })
        .map(|value| {
            Some(super::eval::OperatorEvaluation {
                value,
                first_argument: coerced[0],
            })
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "selected scalar calls retain source ownership in FROM and expression contexts"
    )]
    fn execute_routine<'a>(
        &self,
        slot: usize,
        routine: &crate::storage::RoutineDef,
        arguments: &[Datum<'a>],
        input_collation: super::ast::Collation,
        access: super::eval::RoutineCallAccess,
        source_position: Option<InvocationSite>,
        arena: &'a Arena,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        super::exec::reject_native_routine_call(routine, self.txid)?;
        if routine.attributes.strict && arguments.iter().any(Datum::is_null) {
            return Ok(Some(Datum::Null));
        }
        if let crate::storage::RoutineLanguage::Native(native) = routine.language {
            // Native routines bypass the stored-call handoff and can change
            // the backend's remote connections.
            super::step_gate::require_exclusive()?;
            return super::foreign::call_native(self.storage, self.txid, native, arguments)
                .map(Some);
        }
        let _input_body = input_progress::enter_body();
        let owner = crate::storage::SessionIdentity::bound(
            self.storage
                .capture_role_slot(routine.ownership.owner_to(self.txid).into(), self.txid)?,
        );
        let _security = routine
            .attributes
            .security_definer
            .then(|| super::eval::funcs::system::enter_current_user(owner));
        let _config = (!routine.configs().is_empty())
            .then(|| {
                super::guc::enter_active_routine_configs(self.storage, self.txid, routine.configs())
            })
            .transpose()?;
        let result_contract = match routine.kind {
            crate::storage::RoutineKind::Function { result }
            | crate::storage::RoutineKind::SetFunction { result } => Some(result),
            crate::storage::RoutineKind::RecordFunction {
                set_returning: false,
            } => None,
            _ => unreachable!("routine call resolution returns functions only"),
        };
        let result_type = result_contract.map_or(ColType::Record, |result| result.ctype);
        let result_shape = RoutineResultShape::bind(routine, self.storage, self.txid, arena)?;
        let _type_sources = self.storage.select_type_definition_graph(
            routine
                .arguments()
                .iter()
                .filter_map(|argument| argument.user_type)
                .chain(result_contract.and_then(|result| result.user_type))
                .chain(
                    routine.result_columns[..routine.result_column_count]
                        .iter()
                        .filter_map(|column| column.user_type),
                ),
            self.txid,
            arena,
        )?;
        if let Some(invocations) = self
            .invocations
            .filter(|invocations| invocations.resolves(routine))
        {
            return invocations.resolve(
                routine,
                arguments,
                self.statement_arena
                    .expect("routine invocation state has statement arena"),
                arena,
                source_position,
                input_collation,
                access,
            );
        }
        if let Some(result) = with_active_routine_invocations(|context| {
            context
                .filter(|(invocations, _)| invocations.resolves(routine))
                .map(|(invocations, statement_arena)| {
                    invocations.resolve(
                        routine,
                        arguments,
                        statement_arena,
                        arena,
                        source_position,
                        input_collation,
                        access,
                    )
                })
        }) {
            return result;
        }
        if routine.language == crate::storage::RoutineLanguage::PlPgSql {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "PL/pgSQL functions require a resumable query executor"
            )
            .routine_engine_required());
        }
        let _formal_scope = super::exec::enter_routine_parameter_types(
            routine.arguments(),
            Some(self),
            input_collation,
        )?;
        let dependencies = self.storage.snapshot_routine_dependencies_for(
            slot,
            self.txid,
            self.routine_workspace,
        )?;
        let inputs = if routine.body_kind == crate::storage::RoutineBodyKind::String {
            &[][..]
        } else {
            dependencies.type_inputs().detached_bindings(
                crate::storage::StoredInputSection::RoutineBody,
                self.routine_workspace,
            )?
        };
        // PostgreSQL parses the whole body `during startup`, then prepares
        // each statement as the call reaches it: the final statement's
        // analysis and result check run once the statements before it ran.
        let startup = crate::sql::error_context::SqlFunctionFrame {
            name: routine.name.as_str(),
            body: routine.body.as_str(),
            statement: core::cell::Cell::new(0),
            inlining: crate::sql::error_context::SqlFunctionInlining::Executed,
        };
        let function_program = startup.run(|| {
            parse_stored_routine_function_program(
                routine.body_kind,
                routine.body.as_str(),
                self.routine_workspace,
                RoutineResultContract::stored(
                    self.storage,
                    self.txid,
                    routine,
                    self.routine_workspace,
                )?,
                routine.name.as_str(),
                routine.arguments(),
                inputs,
                |parser| {
                    validate_stored_type_inputs(
                        parser,
                        self.storage,
                        self.txid,
                        dependencies.view(),
                    )
                },
                |statement| {
                    expand_outer_table_stars(
                        statement,
                        self.storage,
                        self.txid,
                        self.routine_workspace,
                    )
                },
            )
        })?;
        let check_final_statement = || -> Result<(), SqlError> {
            super::exec::check_called_sql_routine_result(
                self.storage,
                self.txid,
                &function_program,
                routine.kind,
                super::exec::record_columns(
                    routine.table_columns().unwrap_or(&[]),
                    routine.parameters(),
                    self.routine_workspace,
                )?,
                routine.arguments(),
                RoutineResultContract::stored(
                    self.storage,
                    self.txid,
                    routine,
                    self.routine_workspace,
                )?,
                stored_routine_path(self.storage, routine, self.txid)
                    .map(|path| (path, dependencies.view())),
                self.routine_workspace,
            )?;
            match super::exec::polymorphic_scalar_result(self.storage, self.txid, routine) {
                Some(resolved) => super::exec::check_polymorphic_result(
                    self.storage,
                    self.txid,
                    resolved,
                    &function_program,
                    self.routine_workspace,
                ),
                None => Ok(()),
            }
        };
        if function_program.preceding.is_empty() {
            if super::exec::routine_analysed_while_inlining(
                routine,
                &function_program,
                call_arguments_constant(),
            ) {
                let analysing = crate::sql::error_context::SqlFunctionFrame {
                    name: routine.name.as_str(),
                    body: routine.body.as_str(),
                    statement: core::cell::Cell::new(1),
                    inlining: crate::sql::error_context::SqlFunctionInlining::Inlining,
                };
                analysing.run_program(&function_program, || {
                    super::exec::analyse_sql_function_result(
                        self.storage,
                        self.txid,
                        function_program.result,
                        self.routine_workspace,
                    )
                })?;
            }
            let checking = crate::sql::error_context::SqlFunctionFrame {
                name: routine.name.as_str(),
                body: routine.body.as_str(),
                statement: core::cell::Cell::new(1),
                inlining: super::exec::routine_result_check_inlining(
                    routine,
                    &function_program,
                    call_arguments_constant(),
                ),
            };
            checking.run_program(&function_program, check_final_statement)?;
        }
        let program_access = routine_program_access(&function_program);
        if program_access == RoutineProgramAccess::Engine {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "data-modifying SQL functions require a resumable query executor"
            )
            .routine_engine_required());
        }

        let track = matches!(
            super::guc::active_track_functions(),
            super::guc::TrackFunctions::All
        );
        let timed = super::statistics::begin_function_timing(track)?;
        if track {
            self.storage
                .ensure_function_statistics(crate::storage::routine_oid(routine))?;
        }
        let frame = crate::sql::error_context::SqlFunctionFrame {
            name: routine.name.as_str(),
            body: routine.body.as_str(),
            statement: core::cell::Cell::new(0),
            inlining: super::exec::sql_function_inlining(
                routine,
                &function_program,
                call_arguments_constant(),
            ),
        };
        let output = frame.run_program(&function_program, || {
            super::sequence::with_statement_context(|context| {
                let recomputing = index_key_calls::recomputing_key_now();
                if program_access == RoutineProgramAccess::Sequences
                    && context.is_none()
                    && !recomputing
                {
                    return Err(sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "SQL sequence functions require an active statement session"
                    ));
                }
                let recomputed_sequences = recomputing.then(|| {
                    super::sequence::RecomputedKeySequences::new(self.storage, self.txid)
                });
                let live_sequences = context.filter(|_| !recomputing).map(|(_, session)| {
                    super::sequence::SeqEval::new(self.storage, session, self.txid)
                });
                let sequences = match (&recomputed_sequences, &live_sequences) {
                    (Some(sequences), _) => Some(sequences as &dyn SequenceAccess),
                    (None, Some(sequences)) => Some(sequences as &dyn SequenceAccess),
                    (None, None) => None,
                };
                let mut parameters = [Datum::Null; crate::storage::MAX_ROUTINE_ARGUMENTS];
                for (slot, argument) in arguments.iter().enumerate() {
                    let encoded = crate::sql::exec::encode_projected_pub(
                        &[*argument],
                        self.routine_workspace,
                    )?;
                    parameters[slot] = crate::sql::exec::decode_projected_col_record(
                        encoded,
                        0,
                        self.routine_workspace,
                    )?;
                }
                for (index, step) in function_program.preceding.iter().enumerate() {
                    frame.statement.set(index + 1);
                    let RoutinePrelude::Statement(statement) = step else {
                        let RoutinePrelude::Forbidden(statement) = step else {
                            unreachable!("routine prelude has two variants");
                        };
                        return Err(routine_forbidden_statement_error(statement));
                    };
                    let query = match statement {
                        Stmt::Select(query) => RoutineQuery::Select(query),
                        Stmt::SetQuery(query) => RoutineQuery::Set(query),
                        _ => unreachable!("mutable routine prelude was rejected above"),
                    };
                    execute_bound_routine_query(
                        &query,
                        self.storage,
                        slot,
                        routine,
                        self.txid,
                        self.routine_workspace,
                        &parameters[..arguments.len()],
                        true,
                        sequences,
                        &mut |_| Ok(()),
                    )?;
                }
                frame.statement.set(function_program.preceding.len() + 1);
                if !function_program.preceding.is_empty() {
                    check_final_statement()?;
                }
                let mut result = None;
                let result_query = match function_program.result {
                    RoutineFunctionResult::Query(result_query) => result_query,
                    RoutineFunctionResult::DataModification(_) => {
                        return Err(sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "data-modifying SQL function results require a resumable query executor"
                        )
                        .routine_engine_required());
                    }
                    RoutineFunctionResult::Void(statement) => {
                        let query = match statement {
                            Stmt::Select(query) => RoutineQuery::Select(query),
                            Stmt::SetQuery(query) => RoutineQuery::Set(query),
                            _ => {
                                return Err(sql_err!(
                                    sqlstate::FEATURE_NOT_SUPPORTED,
                                    "data-modifying SQL functions require a resumable query executor"
                                )
            .routine_engine_required());
                            }
                        };
                        execute_bound_routine_query(
                            &query,
                            self.storage,
                            slot,
                            routine,
                            self.txid,
                            self.routine_workspace,
                            &parameters[..arguments.len()],
                            true,
                            sequences,
                            &mut |_| Ok(()),
                        )?;
                        return Ok(Some(Datum::Text("")));
                    }
                    RoutineFunctionResult::Forbidden(statement) => {
                        return Err(routine_forbidden_statement_error(statement));
                    }
                    RoutineFunctionResult::Empty => {
                        return Ok(Some(Datum::Text("")));
                    }
                };
                execute_bound_routine_query(
                    result_query,
                    self.storage,
                    slot,
                    routine,
                    self.txid,
                    self.routine_workspace,
                    &parameters[..arguments.len()],
                    true,
                    sequences,
                    &mut |values| {
                        if result.is_none() {
                            result = Some(result_shape.capture(
                                values,
                                || {
                                    RoutineResultContract::stored(
                                        self.storage,
                                        self.txid,
                                        routine,
                                        arena,
                                    )
                                    .map(RoutineResultContract::name)
                                },
                                arena,
                            )?);
                        }
                        Ok(())
                    },
                )?;
                let result = result.unwrap_or(Datum::Null);
                let Some(result_contract) = result_contract else {
                    return Ok(Some(result));
                };
                let converted = if result_contract.polymorphic_type().is_some() {
                    result
                } else if matches!(result_type, ColType::Composite(_)) {
                    self.coerce_result(result, result_contract, arena, sequences)?
                } else {
                    super::eval::cast_to(result, result_type, arena)?
                };
                Ok(Some(converted))
            })
        });
        if let Some((total, own)) = timed.finish()
            && output.is_ok()
        {
            super::statistics::record_completed_call(
                self.storage,
                self.txid,
                crate::storage::routine_oid(routine),
                (total, own),
                self.routine_workspace,
            )?;
        }
        output
    }
}

fn brin_index_slot(storage: &Storage, txid: u32, oid: i32) -> Result<usize, SqlError> {
    if let Some((schema, name)) = super::catalog::index_identity_by_oid(storage, txid, oid) {
        let Some(slot) = storage.index_slot(schema.as_str(), name.as_str(), txid) else {
            return Err(sql_err!(
                sqlstate::WRONG_OBJECT_TYPE,
                "\"{}\" is not a BRIN index",
                name.as_str()
            ));
        };
        let index = storage
            .index_visible_to(slot, txid)
            .expect("resolved index slot remains visible");
        if index.method != crate::sql::ast::IndexAccessMethod::Brin
            || index.mutable_for(txid).kind.is_partitioned()
            || !index.mutable_for(txid).kind.ready()
        {
            return Err(sql_err!(
                sqlstate::WRONG_OBJECT_TYPE,
                "\"{}\" is not a BRIN index",
                name.as_str()
            ));
        }
        storage.require_owner(
            crate::storage::AccessObject {
                class: crate::storage::AccessClass::Index,
                slot: slot as u16,
            },
            txid,
            "index",
        )?;
        return Ok(slot);
    }
    for slot in 0..storage.table_count() {
        if storage.table_slot_visible_to(slot, txid)
            && super::catalog::user_table_oid(storage, slot) == oid
        {
            return Err(sql_err!(
                sqlstate::WRONG_OBJECT_TYPE,
                "\"{}\" is not an index",
                storage.table_def(slot, txid).name.as_str()
            ));
        }
    }
    Err(sql_err!(
        sqlstate::UNDEFINED_TABLE,
        "relation with OID {} does not exist",
        oid
    ))
}

impl super::eval::CatalogAccess for StorageCatalog<'_, '_, '_, '_> {
    fn data_change_subquery<'a>(
        &self,
        txid: u32,
        command: u32,
        expression: &Expr<'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        outer: &dyn ColumnLookup<'a>,
        sequences: Option<&dyn super::eval::SequenceAccess>,
    ) -> Result<super::eval::SubqueryResult<'a>, SqlError> {
        use super::eval::SubqueryExecution;
        DmlSubqueries::new(self.storage, txid, command)
            .evaluate(expression, arena, params, outer, sequences)
    }

    fn inline_sql_function<'a>(
        &self,
        call: &'a Expr<'a>,
        columns: &dyn super::exec::ColTypeResolver,
        active: &dyn Fn(i32) -> bool,
        arena: &'a Arena,
    ) -> Result<super::eval::Inlining<'a>, SqlError> {
        super::planner_inputs::inline::inline_call(
            call,
            columns,
            active,
            self.storage,
            self.txid,
            arena,
        )
    }

    fn relation_row_type(&self, schema: &str, name: &str) -> Option<crate::storage::TypeCreation> {
        let slot = self.storage.find_visible(schema, name, self.txid)?;
        Some(
            self.storage
                .relation_row_type_creation(crate::storage::RowTypeRelation::Table(slot)),
        )
    }

    fn builtin_routine_privileges_present(&self) -> bool {
        self.txid != 0 && self.storage.builtin_routine_count() != 0
    }

    fn builtin_routine_strict(&self, oid: i32) -> Option<bool> {
        let routine = crate::storage::BuiltinRoutineOid::parse(oid)?;
        Some(
            self.storage
                .builtin_routine_state(routine, self.txid)
                .attributes
                .attributes
                .strict,
        )
    }

    fn routine_privileges_present(&self) -> bool {
        self.txid != 0
            && (self.storage.builtin_routine_count() != 0 || self.storage.routine_count() != 0)
    }

    fn require_stored_routine_execute(&self, oid: i32) -> Result<(), SqlError> {
        match self.storage.routine_slot_by_oid(oid, self.txid) {
            Some(slot) => self.storage.require_routine_execute(slot, self.txid),
            None => Ok(()),
        }
    }

    fn require_subquery_routine_execute<'a>(
        &self,
        select: &Select<'a>,
        outer: &dyn super::eval::ColumnLookup<'a>,
        exists: bool,
    ) -> Result<(), SqlError> {
        if select.set_body.is_some() || !select.with.is_empty() {
            return Ok(());
        }
        let arena = self.routine_workspace;
        let mark = arena.mark();
        let result = (|| {
            let scope = select
                .from
                .as_ref()
                .map(|from| {
                    QueryScope::resolve_schema(self.storage, from, self.txid, arena, Some(outer))
                })
                .transpose()?;
            let schema = scope.as_ref().map(ScopeSchema);
            let row = scan::Chained {
                inner: schema.as_ref().map_or(
                    &super::eval::NoColumns as &dyn super::eval::ColumnLookup<'_>,
                    |schema| schema,
                ),
                outer: Some(outer),
            };
            require_select_expressions_execute(select, &row, self, exists)
        })();
        // The check returns no workspace-backed values.
        unsafe { arena.rewind_to(mark) };
        result
    }

    fn require_builtin_routine_execute(&self, oid: i32) -> Result<(), SqlError> {
        let Some(routine) = crate::storage::BuiltinRoutineOid::parse(oid) else {
            return Ok(());
        };
        if self.txid != 0 {
            let role = self.storage.current_role_slot(self.txid).ok_or_else(|| {
                sql_err!(
                    sqlstate::INSUFFICIENT_PRIVILEGE,
                    "current role is not present in the role catalog"
                )
            })?;
            let allowed = match self.storage.builtin_routine_slot(routine) {
                Some(slot) => self.storage.has_object_privilege(
                    crate::storage::AccessObject {
                        class: crate::storage::AccessClass::BuiltinRoutine,
                        slot: slot as u16,
                    },
                    role,
                    crate::storage::PrivilegeSet::EXECUTE,
                    self.txid,
                ),
                // Without a row the routine keeps its initdb ACL: `PUBLIC`
                // or only its bootstrap-superuser owner may execute it.
                None => {
                    super::catalog::intrinsic_routine_public_execute(oid) != Some(false)
                        || self.storage.role_has_privileges_of(
                            role,
                            usize::from(crate::storage::BOOTSTRAP_ROLE),
                            self.txid,
                        )
                        || super::catalog::builtin_routine_initial_grantees(oid).any(|grantee| {
                            self.storage
                                .role_has_privileges_of(role, grantee.slot(), self.txid)
                        })
                }
            };
            if !allowed {
                return Err(sql_err!(
                    sqlstate::INSUFFICIENT_PRIVILEGE,
                    "permission denied for function {}",
                    routine.signature().name
                ));
            }
        }
        Ok(())
    }

    fn validate_enum_input_literal(&self, text: &str, target_oid: i32) -> Result<(), SqlError> {
        crate::sql::catalog::validate_enum_input_literal(
            self.storage,
            self.txid,
            text,
            target_oid,
            self.routine_workspace,
        )
    }

    fn validate_literal_input(&self, text: &str, target_oid: i32) -> Result<(), SqlError> {
        crate::sql::catalog::validate_literal_input(
            self.storage,
            self.txid,
            text,
            target_oid,
            self.routine_workspace,
        )
    }

    fn validate_call_literal_inputs(
        &self,
        selection: crate::sql::eval::RoutineCallSelection,
        args: &[&crate::sql::ast::Expr<'_>],
        argument_names: &[Option<&str>],
        variadic: bool,
    ) -> Result<(), SqlError> {
        crate::sql::catalog::validate_call_literal_inputs(
            self.storage,
            self.txid,
            selection,
            args,
            argument_names,
            variadic,
            self.routine_workspace,
        )
    }

    fn validate_explicit_cast(
        &self,
        source: i32,
        target_oid: i32,
        target: ColType,
    ) -> Result<(), SqlError> {
        super::catalog::validate_explicit_cast(self.storage, self.txid, source, target_oid, target)
    }

    fn current_backend_pid(&self) -> Result<i32, SqlError> {
        let pid = self.storage.current_connection_id();
        if pid <= 0 {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "backend identity access is unavailable"
            ));
        }
        Ok(pid)
    }

    fn blocking_backend_pids(&self, backend_pid: i32, output: &mut [i32]) -> usize {
        self.storage.blocking_backend_pids(backend_pid, output)
    }

    fn blocking_backend_pid_count(&self, backend_pid: i32) -> usize {
        self.storage.blocking_backend_pid_count(backend_pid)
    }

    fn signal_backend(&self, backend_pid: i32, terminate: bool) -> Result<bool, SqlError> {
        self.storage
            .request_backend_signal(backend_pid, terminate, self.txid)
    }

    fn log_backend_memory_contexts(&self, backend_pid: i32) -> Result<bool, SqlError> {
        self.storage.log_backend_memory_contexts(backend_pid)
    }

    fn listening_channel_count(&self) -> usize {
        self.storage
            .listening_channel_count(self.storage.current_connection_id())
    }

    fn available_extension_rows<'a>(
        &self,
        versions: bool,
        arena: &'a Arena,
    ) -> Result<&'a [&'a [Datum<'a>]], SqlError> {
        super::catalog::available_extension_function_rows(self.storage, self.txid, versions, arena)
    }

    fn listening_channel_at(&self, index: usize) -> Option<crate::sql::notify::Channel> {
        self.storage
            .listening_channel_at(self.storage.current_connection_id(), index)
    }

    fn acquire_advisory_lock(
        &self,
        class_id: u32,
        object_id: u32,
        object_sub_id: i16,
        shared: bool,
        transaction_scope: bool,
        try_only: bool,
    ) -> Result<bool, SqlError> {
        let decision = self.storage.acquire_advisory_lock(
            self.txid,
            crate::sql::lock::AdvisoryKey {
                class_id,
                object_id,
                object_sub_id,
            },
            if shared {
                crate::sql::lock::AdvisoryMode::Shared
            } else {
                crate::sql::lock::AdvisoryMode::Exclusive
            },
            transaction_scope,
            try_only,
        )?;
        match decision {
            crate::sql::lock::AdvisoryDecision::Acquired => Ok(true),
            crate::sql::lock::AdvisoryDecision::Unavailable => Ok(false),
            crate::sql::lock::AdvisoryDecision::Waiting => Err(sql_err!(
                sqlstate::INTERNAL_LOCK_WAIT,
                "statement is waiting for an advisory lock"
            )),
        }
    }

    fn unlock_all_advisory_locks(&self) -> Result<(), SqlError> {
        self.storage.unlock_all_advisory_session()
    }

    fn current_transaction_id(&self, assign: bool) -> Result<Option<u64>, SqlError> {
        Ok(if assign {
            Some(self.storage.assign_transaction_identity(self.txid))
        } else {
            self.storage.assigned_transaction_identity(self.txid)
        })
    }

    fn brin_summarize_new_values(&self, index_oid: i32) -> Result<i32, SqlError> {
        let slot = brin_index_slot(self.storage, self.txid, index_oid)?;
        self.storage.brin_summarize_new_values(slot, self.txid)
    }

    fn brin_summarize_range(&self, index_oid: i32, block: u64) -> Result<i32, SqlError> {
        let slot = brin_index_slot(self.storage, self.txid, index_oid)?;
        self.storage.brin_summarize_range(slot, block, self.txid)
    }

    fn brin_desummarize_range(&self, index_oid: i32, block: u64) -> Result<(), SqlError> {
        let slot = brin_index_slot(self.storage, self.txid, index_oid)?;
        self.storage.brin_desummarize_range(slot, block, self.txid)
    }

    fn current_transaction_snapshot<'a>(
        &self,
        arena: &'a Arena,
    ) -> Result<super::snapshot::Snapshot<'a>, SqlError> {
        self.storage.current_transaction_snapshot(self.txid, arena)
    }

    fn transaction_status(&self, transaction_id: u64) -> Result<Option<&'static str>, SqlError> {
        self.storage.transaction_status(transaction_id)
    }

    fn transaction_id_age(&self, transaction_id: u32) -> Result<i32, SqlError> {
        if transaction_id < 3 {
            return Ok(i32::MAX);
        }
        let next = self.storage.latest_transaction_identity().wrapping_add(1) as u32;
        Ok(next.wrapping_sub(transaction_id) as i32)
    }

    fn replica_identity_index_oid(&self, relation_oid: i32) -> Option<i32> {
        super::catalog::replica_identity_index_oid(self.storage, self.txid, relation_oid)
    }

    fn resolve_collation(&self, schema: Option<&str>, name: &str) -> Option<super::ast::Collation> {
        self.storage.resolve_collation(schema, name, self.txid)
    }

    fn collation_miss(&self, schema: Option<&str>, name: &str) -> SqlError {
        self.storage.collation_miss(schema, name, self.txid)
    }

    fn collation_oid(&self, name: &str) -> Option<i32> {
        super::catalog::collation_oid_by_name(self.storage, self.txid, name)
    }

    fn collation_name<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        super::catalog::collation_name_by_oid(self.storage, self.txid, oid, arena)
    }

    fn resolve_text_search_configuration(&self, schema: Option<&str>, name: &str) -> Option<i32> {
        let slot = self.storage.text_search_slot_on_path(
            super::ast::TextSearchObjectKind::Configuration,
            schema,
            name,
            self.txid,
        )?;
        Some(
            self.storage
                .text_search_object(slot)
                .definition_for(self.txid)
                .oid(),
        )
    }

    fn rewrite_text_search_query<'a>(
        &self,
        source: &str,
        query_sql: &str,
        arena: &'a Arena,
    ) -> Result<&'a str, SqlError> {
        let _input_body = input_progress::enter_body();
        let query = super::parser::parse_query(query_sql, arena)?;
        let described = expand_ctes(query, self.storage, self.txid, arena)?;
        let mut columns = [ColDesc::new("", 0, 0); super::exec::MAX_PROJ];
        let count = describe_select(
            described,
            self.storage,
            self.txid,
            arena,
            &mut columns,
            crate::sql::exec::DescriptionTarget::Sql,
            None,
        )?;
        let valid = count == 2
            && columns[..count]
                .iter()
                .all(|column| column.type_oid == super::types::oid::TSQUERY);
        let query = RoutineQuery::Select(query);
        let mut rewriter = super::full_text::QueryRewriter::new(source, arena)?;
        execute_routine_query(
            &query,
            self.storage,
            self.txid,
            arena,
            &[],
            false,
            &mut |row| {
                // PostgreSQL checks the result description after executing
                // the query, including when it returns no rows.
                if !valid || row.iter().any(Datum::is_null) {
                    return Ok(());
                }
                debug_assert_eq!(row.len(), 2);
                let (Datum::TsQuery(target), Datum::TsQuery(replacement)) = (row[0], row[1]) else {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "ts_rewrite query must return two tsquery columns"
                    ));
                };
                rewriter.apply(target.as_str(), replacement.as_str())
            },
        )?;
        if !valid {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "ts_rewrite query must return two tsquery columns"
            ));
        }
        rewriter.finish()
    }

    fn text_search_configuration_name(&self, oid: i32) -> Option<crate::util::StackStr<128>> {
        let slot = self.storage.text_search_slot_by_oid(
            super::ast::TextSearchObjectKind::Configuration,
            oid,
            self.txid,
        )?;
        let definition = self
            .storage
            .text_search_object(slot)
            .definition_for(self.txid);
        let mut output = crate::util::StackStr::new();
        if definition.schema().as_str() != "pg_catalog"
            && !self
                .storage
                .schema_is_on_path(definition.schema(), self.txid)
        {
            use core::fmt::Write as _;
            write!(output, "{}.", definition.schema().as_str()).ok()?;
        }
        use core::fmt::Write as _;
        write!(output, "{}", definition.name().as_str()).ok()?;
        (!output.is_truncated()).then_some(output)
    }

    fn resolve_text_search_dictionary(&self, schema: Option<&str>, name: &str) -> Option<i32> {
        let slot = self.storage.text_search_slot_on_path(
            super::ast::TextSearchObjectKind::Dictionary,
            schema,
            name,
            self.txid,
        )?;
        Some(
            self.storage
                .text_search_object(slot)
                .definition_for(self.txid)
                .oid(),
        )
    }

    fn text_search_dictionary_name(&self, oid: i32) -> Option<crate::util::StackStr<128>> {
        let slot = self.storage.text_search_slot_by_oid(
            super::ast::TextSearchObjectKind::Dictionary,
            oid,
            self.txid,
        )?;
        let definition = self
            .storage
            .text_search_object(slot)
            .definition_for(self.txid);
        let mut output = crate::util::StackStr::new();
        if definition.schema().as_str() != "pg_catalog"
            && !self
                .storage
                .schema_is_on_path(definition.schema(), self.txid)
        {
            use core::fmt::Write as _;
            write!(output, "{}.", definition.schema().as_str()).ok()?;
        }
        use core::fmt::Write as _;
        write!(output, "{}", definition.name().as_str()).ok()?;
        (!output.is_truncated()).then_some(output)
    }

    fn lexize_text_search_dictionary<'a>(
        &self,
        dictionary_oid: i32,
        token: &str,
        arena: &'a Arena,
    ) -> Result<super::full_text::TextSearchLexeme<'a>, SqlError> {
        let slot = self
            .storage
            .text_search_slot_by_oid(
                super::ast::TextSearchObjectKind::Dictionary,
                dictionary_oid,
                self.txid,
            )
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "text search dictionary with OID {} does not exist",
                    dictionary_oid
                )
            })?;
        let super::super::storage::TextSearchDefinition::Dictionary { behavior, .. } = self
            .storage
            .text_search_object(slot)
            .definition_for(self.txid)
        else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid text-search dictionary catalog entry"
            ));
        };
        super::full_text::lexize_dictionary(behavior, token, arena)
    }

    fn normalize_text_search_token<'a>(
        &self,
        configuration_oid: i32,
        token_type: u8,
        token: &str,
        arena: &'a Arena,
    ) -> Result<super::full_text::TextSearchLexeme<'a>, SqlError> {
        let slot = self
            .storage
            .text_search_slot_by_oid(
                super::ast::TextSearchObjectKind::Configuration,
                configuration_oid,
                self.txid,
            )
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "text search configuration with OID {} does not exist",
                    configuration_oid
                )
            })?;
        let super::super::storage::TextSearchDefinition::Configuration { mappings, .. } = self
            .storage
            .text_search_object(slot)
            .definition_for(self.txid)
        else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid text-search configuration catalog entry"
            ));
        };
        super::full_text::lexize_mapped(&mappings, token_type, token, arena, |dictionary_oid| {
            let dictionary_slot = self
                .storage
                .text_search_slot_by_oid(
                    super::ast::TextSearchObjectKind::Dictionary,
                    dictionary_oid,
                    self.txid,
                )
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "text-search configuration references a missing dictionary"
                    )
                })?;
            match self
                .storage
                .text_search_object(dictionary_slot)
                .definition_for(self.txid)
            {
                super::super::storage::TextSearchDefinition::Dictionary { behavior, .. } => {
                    Ok(behavior)
                }
                _ => Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "invalid text-search dictionary catalog entry"
                )),
            }
        })
    }

    fn has_operator_candidate(&self, name: &str) -> bool {
        self.storage.has_operator_named_on_path(name, self.txid)
    }

    fn statistics_definition<'a>(
        &self,
        oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::extended_statistics_definition_by_oid(self.storage, self.txid, oid, arena)
    }
    fn statistics_expressions<'a>(
        &self,
        oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        super::catalog::extended_statistics_expressions_by_oid(self.storage, self.txid, oid, arena)
    }
    fn statistics_columns<'a>(
        &self,
        oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::extended_statistics_columns_by_oid(self.storage, self.txid, oid, arena)
    }
    fn tablespace_location<'a>(
        &self,
        oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::tablespace_location_by_oid(self.storage, self.txid, oid, arena)
    }
    fn materialize_enum<'a>(
        &self,
        value: Datum<'a>,
        arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        super::enum_values::resolve(value, self.storage, self.txid, arena)
    }

    fn enum_member_identity(
        &self,
        slot: crate::storage::TypeCreation,
        label: &str,
    ) -> Result<Option<super::types::EnumMemberId>, SqlError> {
        let Some(definition) = self.storage.read_enum_definition(
            crate::storage::TypeDefinitionTarget::by_creation(
                self.storage,
                crate::storage::NamedTypeKind::Enum,
                slot,
            )?,
            self.txid,
        )?
        else {
            return Ok(None);
        };
        Ok(definition
            .members()
            .position(|member| member.label.as_str() == label)
            .map(|index| {
                super::types::EnumMemberId::from_ordinal(index as u32)
                    .expect("validated enum member ordinal")
            }))
    }

    fn materialize_composite<'a>(
        &self,
        slot: crate::storage::TypeCreation,
        physical_fields: u16,
        text: &'a str,
        arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        super::exec::decode_stored_composite_text(
            text,
            slot,
            physical_fields,
            self.storage,
            self.txid,
            arena,
        )
    }

    fn stored_composite_fields<'a>(
        &self,
        slot: crate::storage::TypeCreation,
        physical_fields: u16,
        text: &'a str,
        arena: &'a Arena,
    ) -> Result<&'a [super::types::RecordField<'a>], SqlError> {
        super::exec::stored_composite_physical_fields(
            text,
            slot,
            physical_fields,
            self.storage,
            self.txid,
            arena,
        )
    }

    fn composite_field(
        &self,
        slot: crate::storage::TypeCreation,
        name: &str,
    ) -> Result<Option<(usize, Option<crate::storage::TypeCreation>)>, SqlError> {
        Ok(self
            .storage
            .require_row_type_definition(slot, self.txid)?
            .active_fields()
            .find(|field| field.name.as_str() == name)
            .map(|field| {
                let nested = match field.ctype {
                    ColType::Composite(nested) => nested,
                    _ => None,
                };
                (usize::from(field.attribute_number) - 1, nested)
            }))
    }

    fn composite_array_element<'a>(
        &self,
        value: Datum<'a>,
        slot: crate::storage::TypeCreation,
        arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        super::exec::coerce_user_type_array_element(
            value,
            super::types::ArrElem::Composite(Some(slot)),
            super::eval::DomainCoercion::Input,
            self.storage,
            self.txid,
            arena,
            None,
        )
    }

    fn null_composite_fields<'a>(
        &self,
        type_oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a [super::types::RecordField<'a>]>, SqlError> {
        if super::catalog::view_slot_by_row_type_oid(self.storage, self.txid, type_oid, false)
            .is_some()
        {
            return self.rowtype_fields(type_oid, arena).map(Some);
        }
        let Some((crate::storage::NamedTypeKind::Composite, creation, false)) =
            crate::storage::NamedTypeKind::from_oid(type_oid)
        else {
            return Ok(None);
        };

        let Some(definition) = self.storage.row_type_definition(creation, self.txid)? else {
            return Ok(None);
        };
        let fields = arena
            .alloc_slice_with(definition.active_field_count(), |_| {
                super::types::RecordField {
                    name: "",
                    type_oid: super::types::oid::UNKNOWN,
                    type_mod: -1,
                    value: Datum::Null,
                }
            })
            .map_err(|_| arena_full())?;
        for (out, field) in fields.iter_mut().zip(definition.active_fields()) {
            out.name = arena
                .alloc_str(field.name.as_str())
                .map_err(|_| arena_full())?;
            out.type_oid = match field.user_type {
                Some(identity) => self
                    .storage
                    .user_type_identity_oid(
                        identity,
                        matches!(field.ctype, ColType::Array(_)),
                        self.txid,
                    )
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "composite field type identity is unavailable"
                        )
                    })?,
                None => field.ctype.oid(),
            };
        }
        Ok(Some(fields))
    }

    fn visit_composite_fields(
        &self,
        creation: Option<crate::storage::TypeCreation>,
        visit: &mut dyn FnMut(&str, super::exec::StaticTypeMeta),
    ) -> Option<usize> {
        super::exec::visit_catalog_composite_fields(self.storage, self.txid, creation, visit)
    }

    fn visit_named_composite_fields(
        &self,
        name: &str,
        visit: &mut dyn FnMut(&str, super::exec::StaticTypeMeta),
    ) -> Result<Option<usize>, SqlError> {
        super::exec::visit_catalog_rowtype_fields(
            self.storage,
            self.txid,
            name,
            self.routine_workspace,
            visit,
        )
    }

    fn routine_record_field(
        &self,
        name: &str,
        kind: super::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
        index: usize,
    ) -> Option<(crate::util::StackStr<64>, super::exec::StaticTypeMeta)> {
        let columns = super::exec::CatalogCols {
            remote_ctid: false,
            definition: None,
            alias: None,
            output_aliases: &[],
            storage: self.storage,
            txid: self.txid,
            arena: self.routine_workspace,
        };
        super::exec::ColTypeResolver::routine_record_field(
            &columns,
            name,
            kind,
            bound_oid,
            argument_names,
            variadic,
            arguments,
            index,
        )
    }

    fn composite_base_type_oid(&self, type_oid: i32) -> Option<i32> {
        if super::catalog::table_slot_by_row_type_oid(self.storage, self.txid, type_oid, false)
            .is_some()
            || super::catalog::view_slot_by_row_type_oid(self.storage, self.txid, type_oid, false)
                .is_some()
        {
            return Some(type_oid);
        }
        let result = self.storage.routine_result_for_oid(type_oid, self.txid)?;
        match result.ctype {
            ColType::Composite(Some(creation)) => Some(super::types::oid::composite_oid(creation)),
            _ => None,
        }
    }

    fn composite_field_type_mods<'a>(
        &self,
        type_oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a [i32]>, SqlError> {
        if let Some(slot) =
            super::catalog::table_slot_by_row_type_oid(self.storage, self.txid, type_oid, false)
        {
            let definition = self.storage.table_def(slot, self.txid);
            return arena
                .alloc_slice_with(definition.n_columns, |index| {
                    definition.columns()[index].type_mod
                })
                .map(|modifiers| Some(&*modifiers))
                .map_err(|_| arena_full());
        }
        if let Some(slot) =
            super::catalog::view_slot_by_row_type_oid(self.storage, self.txid, type_oid, false)
        {
            let view = self.storage.view(slot);
            let width = view.columns_for(self.txid).names().len();
            let modifiers = arena
                .alloc_slice_with(width, |_| -1)
                .map_err(|_| arena_full())?;
            let mark = arena.mark();
            let result: Result<usize, SqlError> = (|| {
                let columns = arena
                    .alloc_slice_with(width, |_| super::types::ColDesc::new("", 0, 0))
                    .map_err(|_| arena_full())?;
                let count = super::catalog::describe_view(&view, self.txid, arena, columns)?;
                for (modifier, column) in modifiers.iter_mut().zip(&columns[..count]) {
                    *modifier = column.type_mod;
                }
                Ok(count)
            })();
            // Only modifiers allocated below the mark survive the temporary description.
            unsafe { arena.rewind_to(mark) };
            return Ok(Some(&modifiers[..result?]));
        }
        let Some((crate::storage::NamedTypeKind::Composite, creation, false)) =
            crate::storage::NamedTypeKind::from_oid(type_oid)
        else {
            return Ok(None);
        };

        let Some(definition) = self.storage.row_type_definition(creation, self.txid)? else {
            return Ok(None);
        };
        let modifiers = arena
            .alloc_slice_with(definition.active_field_count(), |_| -1)
            .map_err(|_| arena_full())?;
        for (modifier, field) in modifiers.iter_mut().zip(definition.active_fields()) {
            *modifier = field.type_mod;
        }
        Ok(Some(modifiers))
    }

    fn is_composite_type_name(&self, type_name: &str) -> bool {
        let type_name = type_name.strip_suffix("[]").unwrap_or(type_name);
        if self
            .storage
            .resolve_composite_slot(type_name, self.txid)
            .is_some()
        {
            return true;
        }
        let (qualifier, bare) = type_name
            .split_once('.')
            .map_or((None, type_name), |(schema, name)| (Some(schema), name));
        if self
            .storage
            .resolve_relation(qualifier, bare, self.txid)
            .is_some()
        {
            return true;
        }
        self.storage
            .resolve_domain_slot(type_name, self.txid)
            .is_some_and(|slot| {
                matches!(
                    self.storage.domain_for(slot, self.txid).base,
                    ColType::Composite(_)
                )
            })
    }

    fn compare_text(
        &self,
        collation: super::ast::Collation,
        left: &str,
        right: &str,
    ) -> Result<core::cmp::Ordering, SqlError> {
        self.storage.compare_text(collation, left, right)
    }

    fn table_row_type_oid(&self, slot: usize) -> Option<i32> {
        Some(super::catalog::table_row_type_oid(
            self.storage,
            slot,
            false,
        ))
    }

    fn compare_stored(
        &self,
        collation: super::ast::Collation,
        left: &Datum<'_>,
        right: &Datum<'_>,
    ) -> Result<core::cmp::Ordering, SqlError> {
        super::eval::compare_datums_collated(self.storage, self.txid, collation, left, right)
    }

    fn uses_full_unicode_case_mapping(
        &self,
        collation: super::ast::Collation,
    ) -> Result<bool, SqlError> {
        Ok(match collation {
            super::ast::Collation::PgUnicodeFast => true,
            super::ast::Collation::Catalog(selected) => selected.unicode_case(),
            _ => false,
        })
    }

    fn convert_encoding<'a>(
        &self,
        source: crate::storage::PgEncoding,
        destination: crate::storage::PgEncoding,
        input: &[u8],
        arena: &'a Arena,
    ) -> Result<&'a [u8], SqlError> {
        let procedure = if source == destination {
            None
        } else if source == crate::storage::PgEncoding::UTF8
            && destination == crate::storage::PgEncoding::LATIN1
        {
            Some(4375)
        } else if source == crate::storage::PgEncoding::LATIN1
            && destination == crate::storage::PgEncoding::UTF8
        {
            Some(4374)
        } else {
            self.storage
                .default_conversion(source, destination, self.txid)
                .map(|definition| definition.procedure)
        };
        super::eval::funcs::bytea::convert_encoding(source, destination, procedure, input, arena)
    }

    fn has_routine_candidate(&self, name: &str, arity: usize) -> bool {
        self.storage.has_callable_candidate(name, arity, self.txid)
    }

    fn resolve_routine_call<'name>(
        &self,
        name: &'name str,
        kind: super::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        argument_type_oids: &[i32],
    ) -> Result<Option<super::eval::RoutineCallTarget<'name>>, SqlError> {
        if kind == super::ast::CallKind::SqlSyntax
            && let Some((schema, operator)) = super::ast::catalog_operator_call(name)
        {
            return Ok(Some(super::eval::RoutineCallTarget::Operator {
                schema,
                name: operator,
            }));
        }
        if kind == super::ast::CallKind::SqlSyntax {
            return Ok(None);
        }
        let selected = if let Some(oid) = bound_oid {
            self.storage.routine_slot_by_oid(oid, self.txid).map_or(
                crate::storage::RoutineCallSelection::Absent,
                crate::storage::RoutineCallSelection::Stored,
            )
        } else {
            self.storage.select_routine_call(
                name,
                argument_names,
                argument_type_oids,
                variadic,
                self.txid,
                crate::storage::RoutineCallKind::Function,
            )
        };
        let slot = match selected {
            crate::storage::RoutineCallSelection::Stored(slot) => slot,
            crate::storage::RoutineCallSelection::Builtin { oid, schema } => {
                return Ok(Some(super::eval::RoutineCallTarget::Builtin {
                    oid,
                    schema,
                }));
            }
            crate::storage::RoutineCallSelection::Ambiguous => {
                return Err(super::exec::function_lookup_error(
                    name,
                    argument_type_oids,
                    argument_names,
                    super::exec::FunctionLookupFailure::Ambiguous,
                    &super::eval::RuntimeColumnTypes {
                        row: &super::eval::NoColumns,
                        catalog: Some(self),
                    },
                ));
            }
            crate::storage::RoutineCallSelection::WrongKind { .. } => {
                return Err(super::exec::function_lookup_error(
                    name,
                    argument_type_oids,
                    argument_names,
                    super::exec::FunctionLookupFailure::IsProcedure,
                    &super::eval::RuntimeColumnTypes {
                        row: &super::eval::NoColumns,
                        catalog: Some(self),
                    },
                ));
            }
            crate::storage::RoutineCallSelection::Absent => {
                return Err(super::exec::function_lookup_error(
                    name,
                    argument_type_oids,
                    argument_names,
                    super::exec::FunctionLookupFailure::Missing,
                    &super::eval::RuntimeColumnTypes {
                        row: &super::eval::NoColumns,
                        catalog: Some(self),
                    },
                ));
            }
        };
        let (oid, argument_mapping) = self
            .storage
            .routine_call_mapping(
                slot,
                argument_names,
                argument_type_oids.len(),
                variadic,
                self.txid,
            )
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "resolved routine input mapping is unavailable"
                )
            })?;
        Ok(Some(super::eval::RoutineCallTarget::Stored {
            oid,
            argument_mapping,
            variadic,
            bound_strict: None,
        }))
    }

    fn routine_evaluation(
        &self,
        name: &str,
        kind: super::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        argument_type_oids: &[i32],
    ) -> Result<Option<super::eval::ExpressionEvaluation>, SqlError> {
        let Some(super::eval::RoutineCallTarget::Stored { oid, .. }) = self.resolve_routine_call(
            name,
            kind,
            bound_oid,
            argument_names,
            variadic,
            argument_type_oids,
        )?
        else {
            return Ok(None);
        };
        let slot = self
            .storage
            .routine_slot_by_oid(oid, self.txid)
            .expect("resolved routine identity exists");
        let routine = self.storage.routine_for(slot, self.txid);
        Ok(Some(input_progress::evaluation(
            oid,
            // An aggregate's recorded immutability says nothing about its
            // transition functions, so its calls are evaluated at run time.
            if routine.attributes.volatility == crate::storage::RoutineVolatility::Immutable
                && !routine.kind.is_set_returning()
                && !matches!(routine.kind, crate::storage::RoutineKind::Aggregate(_))
            {
                super::eval::ExpressionEvaluation::Immutable
            } else {
                super::eval::ExpressionEvaluation::Runtime
            },
        )?))
    }

    fn operator_evaluation(
        &self,
        schema: Option<&str>,
        name: &str,
        arguments: &[i32],
    ) -> Result<Option<super::eval::ExpressionEvaluation>, SqlError> {
        if !(1..=2).contains(&arguments.len()) {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid operator input contract"
            ));
        }
        let (left, right) = if arguments.len() == 1 {
            (None, Some(arguments[0]))
        } else {
            (Some(arguments[0]), Some(arguments[1]))
        };
        let Some(slot) = self
            .storage
            .operator_slot_for_oids(schema, name, left, right, self.txid)?
        else {
            return Ok(None);
        };
        let operator = self.storage.operator_for(slot, self.txid);
        for (actual, expected) in [
            (left, operator.signature.left),
            (right, operator.signature.right),
        ] {
            let (Some(actual), Some(expected)) = (actual, expected) else {
                continue;
            };
            let expected = self
                .storage
                .routine_type_oid(expected.ctype, expected.user_type, self.txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "operator input type identity is unavailable"
                    )
                })?;
            if actual != expected
                && (matches!(
                    crate::storage::NamedTypeKind::from_oid(expected),
                    Some((crate::storage::NamedTypeKind::Domain, _, _))
                ) || self.cast_evaluation(actual, expected)?
                    == Some(super::eval::ExpressionEvaluation::Runtime))
            {
                return Ok(Some(super::eval::ExpressionEvaluation::Runtime));
            }
        }
        let Some(oid) = operator.implementation.routine() else {
            return Ok(Some(super::eval::ExpressionEvaluation::Runtime));
        };
        let slot = self
            .storage
            .routine_slot_by_oid(oid, self.txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator function does not exist"
                )
            })?;
        let routine = self.storage.routine_for(slot, self.txid);
        Ok(Some(input_progress::evaluation(
            oid,
            if routine.attributes.volatility == crate::storage::RoutineVolatility::Immutable {
                super::eval::ExpressionEvaluation::Immutable
            } else {
                super::eval::ExpressionEvaluation::Runtime
            },
        )?))
    }

    fn call_routine<'a>(
        &self,
        target: super::eval::RoutineCallTarget<'_>,
        arguments: &[&'a Expr<'a>],
        argument_type_oids: &[i32],
        argument_collation: &dyn Fn(
            &'a Expr<'a>,
        )
            -> Result<Option<super::eval::DerivedCollation>, SqlError>,
        evaluate: &mut dyn FnMut(&'a Expr<'a>) -> Result<Datum<'a>, SqlError>,
        arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        with_call_arguments(
            arguments
                .iter()
                .all(|argument| argument.folds_to_constant()),
            || {
                let (oid, mapping, variadic, bound_strict) = match target {
                    super::eval::RoutineCallTarget::Builtin { .. } => {
                        return Err(sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "builtin target must execute through expression evaluation"
                        ));
                    }
                    super::eval::RoutineCallTarget::Stored {
                        oid,
                        argument_mapping,
                        variadic,
                        bound_strict,
                    } => {
                        reject_trigger_function_call(self.storage, oid, self.txid)?;
                        (oid, argument_mapping, variadic, bound_strict)
                    }
                    super::eval::RoutineCallTarget::Operator { schema, name } => {
                        let collations = arena
                            .alloc_slice_with(arguments.len(), |_| super::ast::Collation::None)
                            .map_err(|_| arena_full())?;
                        let mut derived = None;
                        for (output, expression) in collations.iter_mut().zip(arguments) {
                            let argument = argument_collation(expression)?;
                            *output = argument_collation(super::eval::coercion_source(expression))?
                                .map_or(
                                    super::ast::Collation::None,
                                    super::eval::DerivedCollation::input_collation,
                                );
                            derived = super::eval::merge_derived_collations(derived, argument)?;
                        }
                        let input_collation = derived.map_or(
                            super::ast::Collation::None,
                            super::eval::DerivedCollation::input_collation,
                        );
                        let values = arena
                            .alloc_slice_with(arguments.len(), |_| Datum::Null)
                            .map_err(|_| arena_full())?;
                        for (value, expression) in values.iter_mut().zip(arguments) {
                            *value = evaluate(expression)?;
                        }
                        return self
                            .execute_catalog_operator(
                                schema,
                                name,
                                values,
                                argument_type_oids,
                                input_collation,
                                collations,
                                super::eval::OperatorNulls::RoutineStrictness,
                                arena,
                            )?
                            .map(|evaluation| evaluation.value)
                            .ok_or_else(|| match schema {
                                Some(schema)
                                    if !super::catalog::explicit_namespace_exists(
                                        self.storage,
                                        self.txid,
                                        schema,
                                    ) =>
                                {
                                    super::catalog::missing_namespace(schema)
                                }
                                _ => sql_err!(
                                    sqlstate::UNDEFINED_FUNCTION,
                                    "operator does not exist: {}",
                                    name
                                ),
                            });
                    }
                };
                let slot = self
                    .storage
                    .routine_slot_by_oid(oid, self.txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_FUNCTION,
                            "function with OID {} does not exist",
                            oid
                        )
                    })?;
                let mut declared = self.storage.routine_for(slot, self.txid);
                if let Some(strict) = bound_strict {
                    declared.attributes.strict = strict;
                }
                let Some(completed) = self.prepare_routine_inputs(
                    slot,
                    &mut declared,
                    RoutineCallInputs {
                        arguments,
                        argument_type_oids,
                        argument_collation,
                        mapping: &mapping,
                        variadic,
                        context: RoutineInputContext::Scalar,
                    },
                    evaluate,
                    arena,
                )?
                else {
                    return Ok(Datum::Null);
                };
                let routine = &declared;
                self.execute_routine(
                    slot,
                    routine,
                    &completed.values[..declared.argument_count],
                    completed.input_collation,
                    super::eval::RoutineCallAccess::Caller,
                    input_progress::invocation_site(),
                    arena,
                )?
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "resolved routine has no scalar result"
                    )
                })
            },
        )
    }

    fn call_routine_oid<'a>(
        &self,
        oid: i32,
        arguments: &[Datum<'a>],
        argument_type_oids: &[i32],
        input_collation: super::ast::Collation,
        access: super::eval::RoutineCallAccess,
        arena: &'a Arena,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        require_routine_call_access(self.storage, oid, self.txid, access)?;
        let Some(slot) = self.storage.routine_slot_by_oid(oid, self.txid) else {
            let declaration = super::catalog::builtin_callable_by_oid(oid).ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "bound support function with OID {} does not exist",
                    oid
                )
            })?;
            if declaration.kind != b'f'
                || declaration.returns_set
                || arguments.len() != argument_type_oids.len()
            {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "bound support function argument contract changed"
                ));
            }
            let expected = self
                .storage
                .builtin_call_input_oids(oid, &[], argument_type_oids, false, self.txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "bound support function argument contract does not match its inputs"
                    )
                })?;
            let values = arena
                .alloc_slice_with(arguments.len(), |_| Datum::Null)
                .map_err(|_| arena_full())?;
            for (index, output) in values.iter_mut().enumerate() {
                let source = argument_type_oids[index];
                let target = expected[index];
                let contract = self
                    .storage
                    .routine_result_for_oid(target, self.txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_OBJECT,
                            "bound support function input type is unavailable"
                        )
                    })?;
                *output = if source != target
                    && let Some(value) = self.execute_defined_cast(
                        source,
                        target,
                        -1,
                        arguments[index],
                        super::eval::DefinedCastContext::Implicit,
                        input_collation,
                        arena,
                        None,
                    )? {
                    value
                } else {
                    self.coerce_result(arguments[index], contract, arena, None)?
                };
            }
            if declaration.catalog.strict && values.iter().any(|value| value.is_null()) {
                return Ok(Some(Datum::Null));
            }
            let hooks = EvalHooks {
                catalog: Some(self),
                ..super::eval::NO_HOOKS
            };
            let result = super::eval::call_builtin_oid(
                oid,
                values,
                &expected[..arguments.len()],
                arena,
                &hooks,
            )?;
            return Ok(Some(result));
        };
        let routine = self.storage.routine_for(slot, self.txid);
        if arguments.len() != routine.argument_count || argument_type_oids.len() != arguments.len()
        {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "bound support function argument contract changed"
            ));
        }
        let routine = self
            .storage
            .routine_for_bound_call(slot, argument_type_oids, self.txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "bound support function polymorphic contract does not match its arguments"
                )
            })?;
        self.execute_routine(
            slot,
            &routine,
            arguments,
            input_collation,
            access,
            input_progress::invocation_site(),
            arena,
        )
    }

    fn cast_evaluation(
        &self,
        source_oid: i32,
        target_oid: i32,
    ) -> Result<Option<super::eval::ExpressionEvaluation>, SqlError> {
        let Some(selected) = selected_cast(
            self.storage,
            self.txid,
            source_oid,
            target_oid,
            super::eval::DefinedCastContext::Explicit,
            CastSelectionPhase::Analysis,
        )?
        else {
            return Ok(None);
        };
        let immutable = selected.volatility == crate::storage::RoutineVolatility::Immutable;
        Ok(Some(if immutable {
            super::eval::ExpressionEvaluation::Immutable
        } else {
            super::eval::ExpressionEvaluation::Runtime
        }))
    }

    fn json_serialization_cast(
        &self,
        type_oid: i32,
    ) -> Result<Option<super::eval::JsonSerializationCast>, SqlError> {
        let mut source = type_oid;
        while matches!(
            crate::storage::NamedTypeKind::from_oid(source),
            Some((crate::storage::NamedTypeKind::Domain, _, false))
        ) {
            source = self
                .storage
                .domain_base_type_for_oid(source, self.txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "JSON source domain is unavailable"
                    )
                })?
                .oid();
        }
        // PostgreSQL json_categorize_type checks user casts only for Other
        // types, after domains and the builtin/array/composite categories.
        if source < 16_384 {
            return Ok(None);
        }
        let physical = self
            .storage
            .routine_result_for_oid(source, self.txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "JSON source type is unavailable"
                )
            })?
            .ctype;
        if matches!(physical, ColType::Array(_) | ColType::Composite(_)) {
            return Ok(None);
        }
        let Some((_, cast)) =
            self.storage
                .cast_for_oids(source, super::types::oid::JSON, self.txid)
        else {
            return Ok(None);
        };
        match cast.method {
            crate::storage::CastMethod::Function(function_oid) => {
                Ok(Some(super::eval::JsonSerializationCast {
                    source_type_oid: source,
                    function_oid,
                }))
            }
            crate::storage::CastMethod::Binary | crate::storage::CastMethod::InOut => Ok(None),
        }
    }

    fn bind_defined_cast(
        &self,
        source_oid: i32,
        target_oid: i32,
        context: super::eval::DefinedCastContext,
    ) -> Result<Option<super::eval::BoundCast>, SqlError> {
        selected_cast(
            self.storage,
            self.txid,
            source_oid,
            target_oid,
            context,
            CastSelectionPhase::Execution,
        )
    }

    fn execute_bound_cast<'a>(
        &self,
        cast: &super::eval::BoundCast,
        value: Datum<'a>,
        target_type_mod: i32,
        input_collation: super::ast::Collation,
        arena: &'a Arena,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<Datum<'a>, SqlError> {
        self.execute_cast_path(
            cast,
            cast.source_oid,
            cast.target_oid,
            target_type_mod,
            value,
            input_collation,
            arena,
            sequences,
        )
    }

    fn cast_defined<'a>(
        &self,
        source_oid: i32,
        target_oid: i32,
        target_type_mod: i32,
        value: Datum<'a>,
        context: super::eval::DefinedCastContext,
        input_collation: super::ast::Collation,
        arena: &'a Arena,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        self.execute_defined_cast(
            source_oid,
            target_oid,
            target_type_mod,
            value,
            context,
            input_collation,
            arena,
            sequences,
        )
    }

    fn operator_first_argument_type(
        &self,
        name: &str,
        left: i32,
        right: i32,
    ) -> Result<Option<i32>, SqlError> {
        super::exec::catalog_operator_first_argument_type(
            self.storage,
            self.txid,
            name,
            left,
            right,
        )
        .map(|meta| meta.map(|meta| meta.type_oid))
    }

    fn call_operator<'a>(
        &self,
        name: &str,
        arguments: [Datum<'a>; 2],
        argument_type_oids: [i32; 2],
        input_collation: super::ast::Collation,
        argument_collations: [super::ast::Collation; 2],
        nulls: super::eval::OperatorNulls,
        arena: &'a Arena,
    ) -> Result<Option<super::eval::OperatorEvaluation<'a>>, SqlError> {
        self.execute_catalog_operator(
            None,
            name,
            &arguments,
            &argument_type_oids,
            input_collation,
            &argument_collations,
            nulls,
            arena,
        )
    }

    fn subquery_type(
        &self,
        expression: &Expr<'_>,
        outer: &dyn ColumnLookup<'_>,
    ) -> Result<Option<i32>, SqlError> {
        let mark = self.routine_workspace.mark();
        let result = subquery::subquery_expression_type(
            expression,
            self.storage,
            self.txid,
            self.routine_workspace,
            outer,
        );
        // Describing a result never exposes this workspace's temporary bytes.
        unsafe {
            self.routine_workspace.rewind_to(mark);
        }
        result
    }

    fn routine_call_selection(
        &self,
        name: &str,
        kind: super::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
    ) -> Option<crate::storage::RoutineCallSelection> {
        Some(if kind == super::ast::CallKind::SqlSyntax {
            crate::storage::RoutineCallSelection::Absent
        } else if let Some(oid) = bound_oid {
            self.storage.routine_slot_by_oid(oid, self.txid).map_or(
                crate::storage::RoutineCallSelection::Absent,
                crate::storage::RoutineCallSelection::Stored,
            )
        } else {
            self.storage.select_routine_call(
                name,
                argument_names,
                arguments,
                variadic,
                self.txid,
                crate::storage::RoutineCallKind::Function,
            )
        })
    }

    fn routine_result_oid(
        &self,
        name: &str,
        kind: super::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        argument_type_oids: &[i32],
    ) -> Option<i32> {
        if kind == super::ast::CallKind::SqlSyntax
            && let Some((schema, operator)) = super::ast::catalog_operator_call(name)
        {
            if !(1..=2).contains(&argument_type_oids.len()) {
                return None;
            }
            if let Some(ctype) = builtin_operator_call_result(schema, operator, argument_type_oids)
            {
                return Some(ctype.oid());
            }
            let (left_oid, right_oid) = if argument_type_oids.len() == 1 {
                (None, Some(argument_type_oids[0]))
            } else {
                (Some(argument_type_oids[0]), Some(argument_type_oids[1]))
            };
            let slot = self
                .storage
                .operator_slot_for_oids(schema, operator, left_oid, right_oid, self.txid)
                .ok()??;
            let result = self
                .storage
                .operator_for(slot, self.txid)
                .implementation
                .result()?;
            return self
                .storage
                .routine_type_oid(result.ctype, result.user_type, self.txid);
        }
        if kind == super::ast::CallKind::SqlSyntax {
            return None;
        }
        if let Some(crate::storage::RoutineCallSelection::Builtin { oid, .. }) = self
            .routine_call_selection(
                name,
                kind,
                bound_oid,
                argument_names,
                variadic,
                argument_type_oids,
            )
        {
            return self.storage.builtin_call_result_oid(
                oid,
                argument_names,
                argument_type_oids,
                variadic,
                self.txid,
            );
        }
        let routine = if let Some(oid) = bound_oid {
            self.storage.function_for_captured_call(
                oid,
                argument_names,
                argument_type_oids,
                variadic,
                self.txid,
            )
        } else if argument_names.is_empty() {
            self.storage.function_for_call_syntax_oids(
                name,
                argument_type_oids,
                variadic,
                self.txid,
            )
        } else {
            self.storage.function_for_named_call_oids(
                name,
                argument_names,
                argument_type_oids,
                variadic,
                self.txid,
            )
        };
        if let Some(routine) = routine {
            return self
                .storage
                .routine_function_result_oid(&routine, self.txid);
        }
        if bound_oid.is_none() && (!argument_names.is_empty() || variadic) {
            return None;
        }
        let result = super::exec::user_routine_call_result(
            self.storage,
            self.txid,
            name,
            bound_oid,
            argument_names,
            argument_type_oids,
            variadic,
        )?;
        self.storage
            .routine_type_oid(result.ctype, result.user_type, self.txid)
    }

    fn sequence_state_by_oid(&self, oid: i32) -> Option<(i64, bool)> {
        super::catalog::sequence_state_by_oid(self.storage, oid, self.txid)
    }

    fn database_name_by_oid(&self, oid: i32) -> Option<crate::storage::SqlName> {
        let database = crate::storage::DatabaseOid::parse(oid)?;
        self.storage
            .database_slot_by_oid(database, self.txid)
            .map(|slot| self.storage.database_definition(slot, self.txid).name)
    }

    fn attribute_default_column(&self, oid: i32) -> Option<(i32, i32)> {
        super::catalog::attribute_default_column(self.storage, self.txid, oid)
    }

    fn cast_type_oids(&self, oid: i32) -> Option<(i32, i32)> {
        super::catalog::cast_type_oids(self.storage, self.txid, oid)
    }

    fn default_acl_description<'a>(
        &self,
        oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::default_acl_description(self.storage, self.txid, oid, arena)?
            .map(|text| arena.alloc_str(text.as_str()).map_err(|_| arena_full()))
            .transpose()
    }

    fn relation_is_visible(&self, oid: i32) -> Option<bool> {
        super::catalog::relation_oid_visibility(self.storage, self.txid, oid)
    }

    fn publication_relation(
        &self,
        oid: i32,
    ) -> Result<Option<(i32, crate::storage::SqlName)>, SqlError> {
        Ok(
            super::catalog::publication_relation_by_oid(self.storage, self.txid, oid)?.map(
                |relation| {
                    (
                        super::catalog::user_table_oid(self.storage, relation.table),
                        self.storage
                            .publication_at(relation.publication_slot)
                            .name_for(self.txid),
                    )
                },
            ),
        )
    }

    fn user_mapping_description<'a>(
        &self,
        oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        let Some((_, entry)) = self
            .storage
            .foreign_user_mappings(self.txid)
            .find(|(_, entry)| entry.oid() == oid)
        else {
            return Ok(None);
        };
        let mapping = entry.definition_for(self.txid);
        let server = self
            .storage
            .foreign_server_by_slot(mapping.server as usize, self.txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "user mapping server is not visible"
                )
            })?;
        let user = match mapping.user {
            crate::storage::foreign::ForeignMappingUser::Public => {
                crate::storage::SqlName::parse("public")?
            }
            crate::storage::foreign::ForeignMappingUser::Role(slot) => {
                self.storage.role_name(slot as usize, self.txid)
            }
        };
        arena
            .alloc_str_display(format_args!(
                "user mapping for {} on server {}",
                user.as_str(),
                server.name.as_str()
            ))
            .map(Some)
            .map_err(|_| arena_full())
    }

    fn type_is_visible(&self, oid: i32) -> Option<bool> {
        super::catalog::type_oid_visibility(self.storage, self.txid, oid)
    }

    fn function_is_visible(&self, oid: i32) -> Option<bool> {
        super::catalog::function_oid_visibility(self.storage, self.txid, oid)
    }

    fn operator_is_visible(&self, oid: i32) -> Option<bool> {
        super::catalog::operator_oid_visibility(self.storage, self.txid, oid)
    }

    fn operator_class_is_visible(&self, oid: i32) -> Option<bool> {
        super::catalog::operator_class_oid_visibility(self.storage, self.txid, oid)
    }

    fn operator_family_is_visible(&self, oid: i32) -> Option<bool> {
        super::catalog::operator_family_oid_visibility(self.storage, self.txid, oid)
    }

    fn conversion_is_visible(&self, oid: i32) -> Option<bool> {
        super::catalog::conversion_oid_visibility(self.storage, self.txid, oid)
    }

    fn statistics_object_is_visible(&self, oid: i32) -> Option<bool> {
        super::catalog::statistics_oid_visibility(self.storage, self.txid, oid)
    }

    fn text_search_is_visible(
        &self,
        oid: i32,
        kind: super::ast::TextSearchObjectKind,
    ) -> Option<bool> {
        super::catalog::text_search_oid_visibility(self.storage, self.txid, oid, kind)
    }

    fn catalog_object(
        &self,
        class_id: i32,
        object_id: i32,
        sub_id: i32,
    ) -> Result<super::event_trigger::EventObject, SqlError> {
        super::event_trigger::catalog_object(self.storage, self.txid, class_id, object_id, sub_id)
    }

    fn catalog_object_address(
        &self,
        object_type: &str,
        names: &[&str],
        arguments: &[&str],
    ) -> Result<(i32, i32, i32), SqlError> {
        super::event_trigger::catalog_object_address(
            self.storage,
            self.txid,
            object_type,
            names,
            arguments,
        )
    }

    fn serial_sequence_name<'a>(
        &self,
        table: &str,
        column: &str,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::serial_sequence_name(self.storage, self.txid, table, column, arena)
    }

    fn function_sqlbody<'a>(
        &self,
        oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::function_sqlbody_text(self.storage, self.txid, oid, arena)
    }

    fn function_def<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        super::catalog::function_def_text(self.storage, self.txid, oid, arena)
    }

    fn trigger_def<'a>(
        &self,
        oid: i32,
        pretty: bool,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::trigger_def_text(self.storage, self.txid, oid, pretty, arena)
    }

    fn function_arguments<'a>(
        &self,
        oid: i32,
        identity: bool,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::function_arguments_text(self.storage, self.txid, oid, identity, arena)
    }

    fn function_result<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        super::catalog::function_result_text(self.storage, self.txid, oid, arena)
    }

    fn collation_is_visible(&self, oid: i32) -> Option<bool> {
        super::catalog::collation_oid_visibility(self.storage, self.txid, oid)
    }

    fn relation_is_publishable(&self, oid: i32) -> Option<bool> {
        super::catalog::relation_oid_is_visible(self.storage, self.txid, oid).then_some(
            super::catalog::relation_oid_is_publishable(self.storage, self.txid, oid),
        )
    }

    fn current_temporary_namespace_oid(&self) -> i32 {
        super::catalog::current_temporary_namespace_oid(self.storage, self.txid)
    }

    fn is_other_temporary_namespace(&self, oid: i32) -> bool {
        super::catalog::is_other_temporary_namespace(self.storage, self.txid, oid)
    }

    fn index_def<'a>(
        &self,
        oid: i32,
        col: i32,
        pretty: bool,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::index_def_text(self.storage, self.txid, oid, col, pretty, arena)
    }
    fn constraint_def<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        super::catalog::constraint_def_text(self.storage, self.txid, oid, false, arena)
    }
    fn constraint_def_pretty<'a>(
        &self,
        oid: i32,
        pretty: bool,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::constraint_def_text(self.storage, self.txid, oid, pretty, arena)
    }
    fn partition_ancestors<'a>(
        &self,
        relation: i32,
        arena: &'a Arena,
    ) -> Result<&'a [Datum<'a>], SqlError> {
        super::catalog::partition_ancestors(self.storage, self.txid, relation, arena)
    }
    fn expression_def<'a>(
        &self,
        node: &str,
        relation: i32,
        pretty: bool,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::expression_def_text(self.storage, self.txid, node, relation, pretty, arena)
    }
    fn partition_key_def<'a>(
        &self,
        oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::partition_key_def_text(self.storage, self.txid, oid, arena)
    }
    fn partition_constraint_def<'a>(
        &self,
        oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::partition_constraint_def_text(self.storage, self.txid, oid, arena)
    }
    fn satisfies_hash_partition(
        &self,
        oid: i32,
        modulus: i32,
        remainder: i32,
        types: &[i32],
        values: &[Datum<'_>],
    ) -> Result<bool, SqlError> {
        super::catalog::satisfies_hash_partition(
            self.storage,
            self.txid,
            oid,
            modulus,
            remainder,
            types,
            values,
        )
    }
    fn relname<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        super::catalog::relname_text(self.storage, self.txid, oid, arena)
    }

    fn reloid(&self, name: &str) -> Result<Option<i32>, SqlError> {
        super::catalog::reloid_of_name(self.storage, self.txid, name)
    }

    fn role_name<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        if let Some(slot) = self.storage.role_slot_by_oid(oid, self.txid) {
            let name = self.storage.role_name(slot, self.txid);
            Ok(Some(
                arena.alloc_str(name.as_str()).map_err(|_| arena_full())?,
            ))
        } else {
            Ok(None)
        }
    }

    fn role_oid(&self, name: &str) -> Option<i32> {
        self.storage
            .find_role_visible(name, self.txid)
            .map(|slot| self.storage.role_oid(slot))
    }

    fn written_role_oid(&self, name: &str) -> Option<i32> {
        super::catalog::role_oid_by_written(self.storage, self.txid, name)
    }

    fn object_acl<'a>(
        &self,
        classid: u32,
        objid: u32,
        objsubid: i32,
        arena: &'a Arena,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        super::catalog::object_acl_by_address(
            self.storage,
            self.txid,
            classid,
            objid,
            objsubid,
            arena,
        )
    }

    fn schema_name<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        let Some(name) = super::catalog::schema_name_by_oid(self.storage, self.txid, oid) else {
            return Ok(None);
        };
        Ok(Some(
            arena.alloc_str(name.as_str()).map_err(|_| arena_full())?,
        ))
    }

    fn type_schema_exists(&self, schema: &str) -> bool {
        self.storage.namespace_exists(schema, self.txid)
    }

    fn schema_oid(&self, name: &str) -> Option<i32> {
        super::catalog::schema_oid_by_name(self.storage, self.txid, name)
    }

    fn written_schema_oid(&self, name: &str) -> Option<i32> {
        super::catalog::schema_oid_by_written(self.storage, self.txid, name)
    }

    fn routine_name<'a>(
        &self,
        oid: i32,
        signature: bool,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::routine_name_by_oid(self.storage, self.txid, oid, signature, arena)
    }

    fn routine_oid(&self, name: &str, signature: bool) -> Result<Option<i32>, SqlError> {
        super::catalog::routine_oid_by_name(self.storage, self.txid, name, signature)
    }

    fn operator_name<'a>(
        &self,
        oid: i32,
        signature: bool,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::operator_name_by_oid(self.storage, self.txid, oid, signature, arena)
    }

    fn operator_oid(&self, name: &str, signature: bool) -> Result<Option<i32>, SqlError> {
        super::catalog::operator_oid_by_name(self.storage, self.txid, name, signature)
    }

    fn has_table_privilege(
        &self,
        role: Option<&str>,
        relation: PrivilegeRelation<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        let role = match privilege_role(self.storage, role, self.txid) {
            Some(role) => role,
            None => return Ok(None),
        };
        let object = match privilege_relation(self.storage, self.txid, relation)? {
            Some(crate::storage::ResolvedRelation::Table(slot)) => {
                self.storage.table_access_object(slot, self.txid)
            }
            Some(crate::storage::ResolvedRelation::View(slot)) => crate::storage::AccessObject {
                class: crate::storage::AccessClass::View,
                slot: slot as u16,
            },
            Some(crate::storage::ResolvedRelation::Catalog) => {
                let oid = privilege_relation_oid(self.storage, self.txid, relation)?;
                let (schema, name) = super::catalog::builtin_relation_name(oid)
                    .expect("catalog identity was resolved");
                // PostgreSQL 18.6 system_views.sql revokes PUBLIC access to
                // these views; initdb also protects pg_authid/pg_largeobject.
                // information_schema.sql grants PUBLIC SELECT on most of its
                // relations.
                let public_select = if schema == "information_schema" {
                    super::catalog::information_schema_relation_by_oid(oid)
                        .is_some_and(|relation| relation.public)
                } else {
                    !matches!(
                        name,
                        "pg_authid"
                            | "pg_largeobject"
                            | "pg_shadow"
                            | "pg_statistic"
                            | "pg_statistic_ext_data"
                            | "pg_file_settings"
                            | "pg_hba_file_rules"
                            | "pg_ident_file_mappings"
                            | "pg_config"
                            | "pg_shmem_allocations"
                            | "pg_shmem_allocations_numa"
                            | "pg_backend_memory_contexts"
                            | "pg_user_mapping"
                            | "pg_replication_origin_status"
                            | "pg_subscription"
                            | "pg_aios"
                    )
                };
                let owned = self
                    .storage
                    .role_slot_by_oid(10, self.txid)
                    .is_some_and(|owner| {
                        self.storage.role_has_privileges_of(role, owner, self.txid)
                    });
                let can_read = public_select
                    || super::catalog::foreign_information::private_relation(schema, name)
                        && super::catalog::foreign_information::privileged_reader(
                            self.storage,
                            role,
                            self.txid,
                        );
                return privilege_query(
                    privileges,
                    if can_read {
                        crate::storage::PrivilegeSet::SELECT
                    } else {
                        crate::storage::PrivilegeSet::NONE
                    },
                    crate::storage::PrivilegeSet::TABLE_ALL,
                    |_| owned,
                    |_| owned,
                )
                .map(Some);
            }
            None => return Ok(None),
        };
        privilege_query(
            privileges,
            crate::storage::PrivilegeSet::NONE,
            crate::storage::PrivilegeSet::TABLE_ALL,
            |privilege| {
                self.storage
                    .has_object_privilege(object, role, privilege, self.txid)
            },
            |privilege| {
                self.storage
                    .has_object_grant_option(object, role, privilege, self.txid)
            },
        )
        .map(Some)
    }

    fn has_column_privilege(
        &self,
        role: Option<&str>,
        relation: PrivilegeRelation<'_>,
        column: super::eval::PrivilegeColumn<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        let role = match privilege_role(self.storage, role, self.txid) {
            Some(role) => role,
            None => return Ok(None),
        };
        let (object, column) = match privilege_relation(self.storage, self.txid, relation)? {
            Some(crate::storage::ResolvedRelation::Table(slot)) => {
                let definition = self.storage.table_def(slot, self.txid);
                let column = match column {
                    super::eval::PrivilegeColumn::Name(name) => definition.column_index(name),
                    super::eval::PrivilegeColumn::Number(number) if number > 0 => {
                        definition.attribute_column(number as u16)
                    }
                    super::eval::PrivilegeColumn::Number(_) => None,
                };
                (self.storage.table_access_object(slot, self.txid), column)
            }
            Some(crate::storage::ResolvedRelation::View(slot)) => {
                let object = crate::storage::AccessObject {
                    class: crate::storage::AccessClass::View,
                    slot: slot as u16,
                };
                let view = self.storage.view(slot);
                let mut descriptions = [ColDesc::new("", 0, 0); super::exec::MAX_PROJ];
                let count = super::catalog::describe_view(
                    &view,
                    self.txid,
                    self.routine_workspace,
                    &mut descriptions,
                )?;
                let column = match column {
                    super::eval::PrivilegeColumn::Name(name) => descriptions[..count]
                        .iter()
                        .position(|description| description.name.eq_ignore_ascii_case(name)),
                    super::eval::PrivilegeColumn::Number(number) if number > 0 => {
                        let index = number as usize - 1;
                        (index < count).then_some(index)
                    }
                    super::eval::PrivilegeColumn::Number(_) => None,
                };
                (object, column)
            }
            Some(crate::storage::ResolvedRelation::Catalog) | None => return Ok(None),
        };
        let column =
            column.ok_or_else(|| sql_err!(sqlstate::UNDEFINED_COLUMN, "column does not exist"))?;
        let target = crate::storage::ColumnPrivilegeTarget::new(object, column as u16)?;
        let all = crate::storage::PrivilegeSet::SELECT
            .union(crate::storage::PrivilegeSet::INSERT)
            .union(crate::storage::PrivilegeSet::UPDATE)
            .union(crate::storage::PrivilegeSet::REFERENCES);
        privilege_query(
            privileges,
            crate::storage::PrivilegeSet::NONE,
            all,
            |privilege| {
                self.storage
                    .has_column_privilege(target, role, privilege, self.txid)
            },
            |privilege| {
                self.storage
                    .has_column_grant_option(target, role, privilege, self.txid)
            },
        )
        .map(Some)
    }

    fn has_any_column_privilege(
        &self,
        role: Option<&str>,
        relation: PrivilegeRelation<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        let role = match privilege_role(self.storage, role, self.txid) {
            Some(role) => role,
            None => return Ok(None),
        };
        let (object, columns) = match privilege_relation(self.storage, self.txid, relation)? {
            Some(crate::storage::ResolvedRelation::Table(slot)) => {
                let definition = self.storage.table_def(slot, self.txid);
                (
                    self.storage.table_access_object(slot, self.txid),
                    definition.n_columns,
                )
            }
            Some(crate::storage::ResolvedRelation::View(slot)) => {
                let view = self.storage.view(slot);
                let mut descriptions = [ColDesc::new("", 0, 0); super::exec::MAX_PROJ];
                let count = super::catalog::describe_view(
                    &view,
                    self.txid,
                    self.routine_workspace,
                    &mut descriptions,
                )?;
                (
                    crate::storage::AccessObject {
                        class: crate::storage::AccessClass::View,
                        slot: slot as u16,
                    },
                    count,
                )
            }
            Some(crate::storage::ResolvedRelation::Catalog) | None => return Ok(None),
        };
        let all = crate::storage::PrivilegeSet::SELECT
            .union(crate::storage::PrivilegeSet::INSERT)
            .union(crate::storage::PrivilegeSet::UPDATE)
            .union(crate::storage::PrivilegeSet::REFERENCES);
        privilege_query(
            privileges,
            crate::storage::PrivilegeSet::NONE,
            all,
            |privilege| {
                self.storage
                    .has_object_privilege(object, role, privilege, self.txid)
                    || (0..columns).any(|column| {
                        crate::storage::ColumnPrivilegeTarget::new(object, column as u16).is_ok_and(
                            |target| {
                                self.storage
                                    .has_column_privilege(target, role, privilege, self.txid)
                            },
                        )
                    })
            },
            |privilege| {
                self.storage
                    .has_object_grant_option(object, role, privilege, self.txid)
                    || (0..columns).any(|column| {
                        crate::storage::ColumnPrivilegeTarget::new(object, column as u16).is_ok_and(
                            |target| {
                                self.storage
                                    .has_column_grant_option(target, role, privilege, self.txid)
                            },
                        )
                    })
            },
        )
        .map(Some)
    }

    fn has_sequence_privilege(
        &self,
        role: Option<&str>,
        sequence: PrivilegeRelation<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        let role = match privilege_role(self.storage, role, self.txid) {
            Some(role) => role,
            None => return Ok(None),
        };
        let oid = privilege_relation_oid(self.storage, self.txid, sequence)?;
        let slot = super::catalog::sequence_slot_by_oid(self.storage, self.txid, oid);
        let Some(slot) = slot else {
            if super::catalog::relation_oid_visibility(self.storage, self.txid, oid).is_some() {
                return Err(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "object {} is not a sequence",
                    oid
                ));
            }
            return Ok(None);
        };
        let object = crate::storage::AccessObject {
            class: crate::storage::AccessClass::Sequence,
            slot: slot as u16,
        };
        privilege_query(
            privileges,
            crate::storage::PrivilegeSet::NONE,
            crate::storage::PrivilegeSet::SEQUENCE_ALL,
            |privilege| {
                self.storage
                    .has_object_privilege(object, role, privilege, self.txid)
            },
            |privilege| {
                self.storage
                    .has_object_grant_option(object, role, privilege, self.txid)
            },
        )
        .map(Some)
    }

    fn has_role_privilege(
        &self,
        role: Option<&str>,
        target: super::eval::PrivilegeObject<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        use super::eval::PrivilegeObject;
        let role = match privilege_role(self.storage, role, self.txid) {
            Some(role) => role,
            None => return Ok(None),
        };
        let target = match target {
            PrivilegeObject::Oid(oid) => match self.storage.role_slot_by_oid(oid, self.txid) {
                Some(slot) => slot,
                None => return Ok(None),
            },
            PrivilegeObject::Name(name) => self
                .storage
                .find_role_visible(name, self.txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "role \"{}\" does not exist",
                        name
                    )
                })?,
        };
        // PostgreSQL 18.6 convert_role_priv_string and pg_role_aclcheck.
        #[derive(Clone, Copy)]
        enum RolePrivilege {
            Member,
            Usage,
            Set,
            Admin,
        }
        let mut requested = [None; 4];
        for item in privileges.split(',') {
            let item = item.trim_matches(|c: char| c.is_ascii_whitespace());
            let privilege = [
                ("MEMBER", RolePrivilege::Member),
                ("USAGE", RolePrivilege::Usage),
                ("SET", RolePrivilege::Set),
            ]
            .into_iter()
            .find_map(|(name, privilege)| {
                if item.eq_ignore_ascii_case(name) {
                    return Some(privilege);
                }
                let rest = item
                    .get(..name.len())?
                    .eq_ignore_ascii_case(name)
                    .then(|| &item[name.len()..])?;
                (rest.eq_ignore_ascii_case(" WITH GRANT OPTION")
                    || rest.eq_ignore_ascii_case(" WITH ADMIN OPTION"))
                .then_some(RolePrivilege::Admin)
            })
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "unrecognized privilege type: \"{}\"",
                    item
                )
            })?;
            requested[privilege as usize] = Some(privilege);
        }
        let superuser = self.storage.role(role).attributes_to(self.txid).superuser;
        Ok(Some(requested.into_iter().flatten().any(
            |privilege| match privilege {
                RolePrivilege::Admin => {
                    superuser
                        || (role != target && self.storage.role_can_admin(role, target, self.txid))
                }
                RolePrivilege::Member => {
                    superuser || self.storage.role_is_member_of(role, target, self.txid)
                }
                RolePrivilege::Usage => {
                    self.storage.role_has_privileges_of(role, target, self.txid)
                }
                RolePrivilege::Set => {
                    superuser || self.storage.role_can_set(role, target, self.txid)
                }
            },
        )))
    }

    fn has_schema_privilege(
        &self,
        role: Option<&str>,
        schema: super::eval::PrivilegeObject<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        use super::eval::PrivilegeObject;
        use crate::storage::PrivilegeSet;
        let role = match privilege_role(self.storage, role, self.txid) {
            Some(role) => role,
            None => return Ok(None),
        };
        let oid = match schema {
            PrivilegeObject::Oid(oid) => oid,
            PrivilegeObject::Name(name) => {
                super::catalog::schema_oid_by_written(self.storage, self.txid, name).ok_or_else(
                    || {
                        sql_err!(
                            sqlstate::INVALID_SCHEMA_NAME,
                            "schema \"{}\" does not exist",
                            name
                        )
                    },
                )?
            }
        };
        let requested = PrivilegeRequirements::parse(privileges, PrivilegeSet::SCHEMA_ALL)?;
        if self.storage.role(role).attributes_to(self.txid).superuser {
            return Ok(Some(true));
        }
        let Some(schema) = super::catalog::schema_name_by_oid(self.storage, self.txid, oid) else {
            return Ok(None);
        };
        if matches!(
            schema.as_str(),
            "pg_catalog" | "information_schema" | "pg_toast"
        ) {
            let owner = self.storage.role_has_privileges_of(role, 0, self.txid);
            let public = schema.as_str() != "pg_toast";
            return Ok(Some(requested.allows(
                PrivilegeSet::NONE,
                |privilege| owner || (public && privilege == PrivilegeSet::USAGE),
                |_| owner,
            )));
        }
        let Some(slot) = self.storage.find_schema_visible(schema.as_str(), self.txid) else {
            return Ok(None);
        };
        let object = crate::storage::AccessObject {
            class: crate::storage::AccessClass::Schema,
            slot: slot as u16,
        };
        Ok(Some(requested.allows(
            crate::storage::PrivilegeSet::NONE,
            |privilege| {
                self.storage
                    .has_object_privilege(object, role, privilege, self.txid)
            },
            |privilege| {
                self.storage
                    .has_object_grant_option(object, role, privilege, self.txid)
            },
        )))
    }

    fn has_type_privilege(
        &self,
        role: Option<&str>,
        target: super::eval::PrivilegeObject<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        use crate::storage::{AccessClass, AccessObject, PrivilegeSet};
        let role = match privilege_role(self.storage, role, self.txid) {
            Some(role) => role,
            None => return Ok(None),
        };
        let type_oid = match target {
            super::eval::PrivilegeObject::Oid(oid) => oid,
            super::eval::PrivilegeObject::Name(name) => {
                let resolved = super::eval::regtype_cast(
                    Datum::Text(name),
                    Some(self),
                    self.routine_workspace,
                )?;
                let Datum::Regtype { referenced_oid, .. } = resolved else {
                    unreachable!("type name resolved to regtype")
                };
                referenced_oid
            }
        };
        let requested = PrivilegeRequirements::parse(privileges, PrivilegeSet::TYPE_ALL)?;
        if self.storage.role(role).attributes_to(self.txid).superuser {
            return Ok(Some(true));
        }
        let named = crate::storage::NamedTypeKind::from_oid(type_oid).and_then(|(kind, _, _)| {
            let result = self.storage.routine_result_for_oid(type_oid, self.txid)?;
            let reference =
                crate::storage::TypeReference::from_bound_name(result.user_type?).ok()?;
            let class = match kind {
                crate::storage::NamedTypeKind::Domain => AccessClass::Domain,
                crate::storage::NamedTypeKind::Enum => AccessClass::Enum,
                crate::storage::NamedTypeKind::Composite => AccessClass::Composite,
            };
            Some(AccessObject {
                class,
                slot: reference.catalog_slot(),
            })
        });
        if let Some(object) = named {
            let slot = usize::from(object.slot);
            let visible = match object.class {
                AccessClass::Domain => self.storage.domain_slot_visible_to(slot, self.txid),
                AccessClass::Enum => self.storage.enum_slot_visible_to(slot, self.txid),
                AccessClass::Composite => self.storage.composite_slot_visible_to(slot, self.txid),
                _ => unreachable!("named type object was classified"),
            };
            if !visible {
                return Ok(None);
            }
            return Ok(Some(requested.allows(
                PrivilegeSet::NONE,
                |privilege| {
                    self.storage
                        .has_object_privilege(object, role, privilege, self.txid)
                },
                |privilege| {
                    self.storage
                        .has_object_grant_option(object, role, privilege, self.txid)
                },
            )));
        }
        let owner = {
            let row_type = [false, true].into_iter().find_map(|array| {
                super::catalog::table_slot_by_row_type_oid(self.storage, self.txid, type_oid, array)
                    .map(|slot| AccessObject {
                        class: AccessClass::Table,
                        slot: slot as u16,
                    })
                    .or_else(|| {
                        super::catalog::view_slot_by_row_type_oid(
                            self.storage,
                            self.txid,
                            type_oid,
                            array,
                        )
                        .map(|slot| AccessObject {
                            class: AccessClass::View,
                            slot: slot as u16,
                        })
                    })
            });
            if let Some(object) = row_type {
                let slot = usize::from(object.slot);
                let visible = match object.class {
                    AccessClass::Table => self.storage.table_slot_visible_to(slot, self.txid),
                    AccessClass::View => self.storage.view_slot_visible_to(slot, self.txid),
                    _ => unreachable!("row type was classified"),
                };
                if !visible {
                    return Ok(None);
                }
                self.storage.object_owner(object, self.txid)
            } else {
                let builtins = super::catalog::builtin_type_rows();
                let owner = if let Ok(index) = builtins.binary_search_by_key(&type_oid, |ty| ty.oid)
                {
                    builtins[index].owner
                } else if super::information_schema_domains::InformationSchemaDomain::from_oid(
                    type_oid,
                )
                .is_some()
                    || super::catalog::information_schema_row_type(type_oid).is_some()
                {
                    10
                } else {
                    return Ok(None);
                };
                self.storage
                    .role_slot_by_oid(owner, self.txid)
                    .expect("built-in type owner exists")
            }
        };
        let owned = self.storage.role_has_privileges_of(role, owner, self.txid);
        Ok(Some(requested.allows(
            PrivilegeSet::USAGE,
            |_| owned,
            |_| owned,
        )))
    }

    fn has_language_privilege(
        &self,
        role: Option<&str>,
        target: super::eval::PrivilegeObject<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        object_privilege_query(
            self.storage,
            self.txid,
            role,
            crate::storage::AccessClass::Language,
            target,
            crate::storage::PrivilegeSet::USAGE,
            privileges,
        )
    }

    fn has_function_privilege(
        &self,
        role: Option<&str>,
        function: super::eval::PrivilegeObject<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        use super::eval::PrivilegeObject;
        use crate::storage::PrivilegeSet;
        let role = match privilege_role(self.storage, role, self.txid) {
            Some(role) => role,
            None => return Ok(None),
        };
        let oid = match function {
            PrivilegeObject::Oid(oid) => oid,
            PrivilegeObject::Name(name) => {
                super::catalog::routine_oid_by_name(self.storage, self.txid, name, true)?
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_FUNCTION,
                            "function \"{}\" does not exist",
                            name
                        )
                    })?
            }
        };
        let requested = PrivilegeRequirements::parse(privileges, PrivilegeSet::FUNCTION_ALL)?;
        if self.storage.role(role).attributes_to(self.txid).superuser {
            return Ok(Some(true));
        }
        let builtin = crate::storage::BuiltinRoutineOid::parse(oid)
            .filter(|_| self.storage.routine_slot_by_oid(oid, self.txid).is_none());
        let object = match builtin.and_then(|routine| self.storage.builtin_routine_slot(routine)) {
            Some(slot) => crate::storage::AccessObject {
                class: crate::storage::AccessClass::BuiltinRoutine,
                slot: slot as u16,
            },
            None => {
                if let Some(public) = super::catalog::intrinsic_routine_public_execute(oid) {
                    let owner = self.storage.role_has_privileges_of(role, 0, self.txid);
                    let granted =
                        super::catalog::builtin_routine_initial_grantees(oid).any(|grantee| {
                            self.storage
                                .role_has_privileges_of(role, grantee.slot(), self.txid)
                        });
                    return Ok(Some(requested.allows(
                        PrivilegeSet::NONE,
                        |_| owner || public || granted,
                        |_| owner,
                    )));
                }
                let Some(slot) = self.storage.routine_slot_by_oid(oid, self.txid) else {
                    return Ok(None);
                };
                crate::storage::Storage::routine_access_object(slot)
            }
        };
        Ok(Some(requested.allows(
            crate::storage::PrivilegeSet::NONE,
            |privilege| {
                self.storage
                    .has_object_privilege(object, role, privilege, self.txid)
            },
            |privilege| {
                self.storage
                    .has_object_grant_option(object, role, privilege, self.txid)
            },
        )))
    }

    fn has_database_privilege(
        &self,
        role: Option<&str>,
        target: super::eval::PrivilegeObject<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        object_privilege_query(
            self.storage,
            self.txid,
            role,
            crate::storage::AccessClass::Database,
            target,
            crate::storage::PrivilegeSet::DATABASE_ALL,
            privileges,
        )
    }

    fn has_tablespace_privilege(
        &self,
        role: Option<&str>,
        target: super::eval::PrivilegeObject<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        object_privilege_query(
            self.storage,
            self.txid,
            role,
            crate::storage::AccessClass::Tablespace,
            target,
            crate::storage::PrivilegeSet::CREATE,
            privileges,
        )
    }

    fn has_foreign_data_wrapper_privilege(
        &self,
        role: Option<&str>,
        target: super::eval::PrivilegeObject<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        object_privilege_query(
            self.storage,
            self.txid,
            role,
            crate::storage::AccessClass::ForeignDataWrapper,
            target,
            crate::storage::PrivilegeSet::USAGE,
            privileges,
        )
    }

    fn has_server_privilege(
        &self,
        role: Option<&str>,
        target: super::eval::PrivilegeObject<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        object_privilege_query(
            self.storage,
            self.txid,
            role,
            crate::storage::AccessClass::ForeignServer,
            target,
            crate::storage::PrivilegeSet::USAGE,
            privileges,
        )
    }

    fn has_largeobject_privilege(
        &self,
        role: Option<&str>,
        target: super::eval::PrivilegeObject<'_>,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        object_privilege_query(
            self.storage,
            self.txid,
            role,
            crate::storage::AccessClass::LargeObject,
            target,
            crate::storage::PrivilegeSet::LARGE_OBJECT_ALL,
            privileges,
        )
    }

    fn authorize_parameter_set(&self, parameter: &str) -> Result<(), SqlError> {
        crate::sql::guc::SettingAuthorization::set(self.storage, parameter, self.txid).map(|_| ())
    }

    fn has_parameter_privilege(
        &self,
        role: Option<&str>,
        parameter: &str,
        privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        let role = match privilege_role(self.storage, role, self.txid) {
            Some(role) => role,
            None => return Ok(None),
        };
        let parameter = match crate::sql::ast::ParameterName::parse(parameter) {
            Some(parameter) if crate::sql::guc::knows_parameter(parameter.as_str()) => parameter,
            _ => return Ok(None),
        };
        parameter_privilege_query(
            privileges,
            |privilege| {
                self.storage
                    .has_parameter_privilege(parameter, role, privilege, self.txid)
            },
            |privilege| {
                self.storage
                    .has_parameter_grant_option(parameter, role, privilege, self.txid)
            },
        )
        .map(Some)
    }

    fn comment<'a>(
        &self,
        target: crate::sql::eval::DescriptionTarget<'_>,
        oid: u32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::comment_text_for(self.storage, self.txid, target, oid, arena)
    }

    fn type_name<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        super::catalog::user_type_name_text(self.storage, self.txid, oid, arena)
    }

    fn type_name_fixed(&self, oid: i32) -> Result<Option<crate::util::StackStr<260>>, SqlError> {
        super::catalog::user_type_name_fixed(self.storage, self.txid, oid)
    }

    fn view_def<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        super::catalog::view_def_text(self.storage, self.txid, oid, arena)
    }

    fn view_def_pretty<'a>(
        &self,
        oid: i32,
        pretty: bool,
        wrap_column: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::view_def_text_pretty(
            self.storage,
            self.txid,
            oid,
            super::catalog::deparse::ViewLayout {
                pretty,
                wrap_column,
            },
            arena,
        )
    }

    fn rule_def<'a>(
        &self,
        oid: i32,
        pretty: bool,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        super::catalog::rule_def_text(self.storage, self.txid, oid, pretty, arena)
    }

    fn relation_size(&self, oid: i32) -> Result<Option<i64>, SqlError> {
        super::catalog::relation_size(self.storage, self.txid, oid)
    }

    fn database_size(&self) -> Result<i64, SqlError> {
        super::catalog::database_size(self.storage, self.txid)
    }

    fn enum_name<'a>(
        &self,
        slot: crate::storage::TypeCreation,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        let Some(def) = self.storage.read_enum_definition(
            crate::storage::TypeDefinitionTarget::by_creation(
                self.storage,
                crate::storage::NamedTypeKind::Enum,
                slot,
            )?,
            self.txid,
        )?
        else {
            return Ok(None);
        };
        if !def.visible_to(self.txid) {
            return Ok(None);
        }
        Ok(Some(
            arena
                .alloc_str(def.name.as_str())
                .map_err(|_| arena_full())?,
        ))
    }

    fn enum_label_sort(
        &self,
        slot: crate::storage::TypeCreation,
        label: &str,
    ) -> Result<Option<f64>, SqlError> {
        let Some(def) = self.storage.read_enum_definition(
            crate::storage::TypeDefinitionTarget::by_creation(
                self.storage,
                crate::storage::NamedTypeKind::Enum,
                slot,
            )?,
            self.txid,
        )?
        else {
            return Ok(None);
        };
        if !def.visible_to(self.txid) {
            return Ok(None);
        }
        super::exec::ensure_enum_value_is_safe(self.storage, slot, label, self.txid)?;
        Ok(def.sort_of(label))
    }

    fn ensure_enum_label_safe(
        &self,
        slot: crate::storage::TypeCreation,
        label: &str,
    ) -> Result<(), SqlError> {
        super::exec::ensure_enum_value_is_safe(self.storage, slot, label, self.txid)
    }

    fn enum_values<'a>(
        &self,
        slot: crate::storage::TypeCreation,
        arena: &'a Arena,
    ) -> Result<Option<&'a [Datum<'a>]>, SqlError> {
        let Some(def) = self.storage.read_enum_definition(
            crate::storage::TypeDefinitionTarget::by_creation(
                self.storage,
                crate::storage::NamedTypeKind::Enum,
                slot,
            )?,
            self.txid,
        )?
        else {
            return Ok(None);
        };
        if !def.visible_to(self.txid) {
            return Ok(None);
        }
        let values = arena
            .alloc_slice_with(def.members().len(), |_| Datum::Null)
            .map_err(|_| arena_full())?;
        for (index, (value, member)) in values.iter_mut().zip(def.members()).enumerate() {
            *value = Datum::Enum {
                slot,
                member: Some(
                    crate::sql::types::EnumMemberId::from_ordinal(index as u32)
                        .expect("validated enum member ordinal"),
                ),
                sort: member.sort,
                label: arena
                    .alloc_str(member.label.as_str())
                    .map_err(|_| arena_full())?,
            };
        }
        Ok(Some(values))
    }

    fn enum_creation_of_name(&self, type_name: &str) -> Option<crate::storage::TypeCreation> {
        self.storage
            .resolve_enum_slot(type_name, self.txid)
            .map(|slot| {
                crate::storage::TypeCreation::parse(
                    self.storage.enum_for(slot, self.txid).created_at,
                )
                .expect("admitted enum birth")
            })
    }

    fn coerce_domain_base<'a>(
        &self,
        type_name: &str,
        value: Datum<'a>,
        coercion: super::eval::DomainCoercion,
        arena: &'a Arena,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        let Some(slot) = self.storage.resolve_domain_slot(type_name, self.txid) else {
            return Ok(None);
        };
        super::exec::constraints::coerce_domain_base_value(
            self.storage,
            crate::storage::TypeDefinitionTarget::Slot(crate::storage::NamedTypeSlot::Domain(slot)),
            value,
            coercion,
            self.txid,
            arena,
        )
        .map(Some)
        .map_err(|error| domain_cast_error(error, type_name))
    }

    fn cast_user_type<'a>(
        &self,
        type_name: &str,
        value: Datum<'a>,
        coercion: super::eval::DomainCoercion,
        arena: &'a Arena,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        if let Some((domain, array)) =
            super::information_schema_domains::InformationSchemaDomain::from_name(
                type_name,
                self.storage.information_schema_on_path(),
            )
            .filter(|_| {
                type_name.starts_with("information_schema.")
                    || super::catalog::user_type_oid(self.storage, self.txid, type_name)
                        .is_some_and(|oid| {
                            super::information_schema_domains::InformationSchemaDomain::from_oid(
                                oid,
                            )
                            .is_some()
                        })
            })
        {
            if array {
                let element = super::types::ArrElem::from_coltype(domain.base())
                    .expect("information_schema domains have array element bases");
                // Array text is element input, which rejects an overlong value
                // where a cast from another array follows the cast's context.
                let coercion = if matches!(value, Datum::Text(_)) {
                    super::eval::DomainCoercion::Input
                } else {
                    coercion
                };
                let array = super::eval::cast_to(value, ColType::Array(element), arena)?;
                let array = super::exec::apply_coercion_typmod(
                    array,
                    ColType::Array(element),
                    domain.base_type_mod(),
                    coercion,
                    arena,
                )?;
                if let Datum::Array { raw, .. } = array {
                    for item in super::array::elements(raw, element) {
                        domain.validate(&item)?;
                    }
                }
                return Ok(Some(array));
            }
            let base = super::eval::cast_to(value, domain.base(), arena)?;
            let base = super::exec::apply_coercion_typmod(
                base,
                domain.base(),
                domain.base_type_mod(),
                coercion,
                arena,
            )?;

            domain.validate(&base)?;
            return Ok(Some(base));
        }
        if let Some(element_name) = type_name.strip_suffix("[]") {
            if let Some(slot) = self.storage.resolve_enum_slot(element_name, self.txid) {
                return super::exec::coerce_user_type_array(
                    value,
                    super::types::ArrElem::Enum(Some(
                        self.storage.enum_for(slot, self.txid).creation(),
                    )),
                    coercion,
                    self.storage,
                    self.txid,
                    arena,
                    sequences,
                )
                .map(Some);
            }
            if let Some(slot) = self.storage.resolve_domain_slot(element_name, self.txid) {
                let domain = self.storage.domain(slot);
                let Some(element) = super::types::ArrElem::domain(domain.creation(), domain.base)
                else {
                    return Err(sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "arrays of domain {} require a scalar base type",
                        element_name
                    ));
                };
                return super::exec::coerce_user_type_array(
                    value,
                    element,
                    coercion,
                    self.storage,
                    self.txid,
                    arena,
                    sequences,
                )
                .map(Some);
            }
            if let Some(slot) = self.storage.resolve_composite_slot(element_name, self.txid) {
                return super::exec::coerce_user_type_array(
                    value,
                    super::types::ArrElem::Composite(Some(
                        self.storage.composite_for(slot, self.txid).creation(),
                    )),
                    coercion,
                    self.storage,
                    self.txid,
                    arena,
                    sequences,
                )
                .map(Some);
            }
            if let Some(relation) = self
                .storage
                .resolve_relation_row_type(element_name, self.txid)
            {
                return super::exec::coerce_user_type_array(
                    value,
                    super::types::ArrElem::Composite(Some(
                        self.storage.relation_row_type_creation(relation),
                    )),
                    coercion,
                    self.storage,
                    self.txid,
                    arena,
                    sequences,
                )
                .map(Some);
            }
            return Ok(None);
        }
        if let Some(slot) = self.storage.resolve_domain_slot(type_name, self.txid) {
            return super::exec::coerce_domain_value(
                self.storage,
                crate::storage::TypeDefinitionTarget::Slot(crate::storage::NamedTypeSlot::Domain(
                    slot,
                )),
                value,
                coercion,
                self.txid,
                arena,
                super::eval::NO_PARAMS,
                sequences,
            )
            .map(Some)
            .map_err(|error| domain_cast_error(error, type_name));
        }
        if let Some(slot) = self.storage.resolve_composite_slot(type_name, self.txid) {
            return match value {
                Datum::Text(text) => super::exec::decode_composite_text(
                    text,
                    self.storage.composite_for(slot, self.txid).creation(),
                    self.storage,
                    self.txid,
                    arena,
                    sequences,
                ),
                value => super::exec::cast_composite_value(
                    value,
                    self.storage.composite_for(slot, self.txid).creation(),
                    self.storage,
                    self.txid,
                    arena,
                    sequences,
                ),
            }
            .map(Some);
        }
        let Some(slot) = self.storage.resolve_enum_slot(type_name, self.txid) else {
            // A table's or view's own row type.
            let Some(relation) = self.storage.resolve_relation_row_type(type_name, self.txid)
            else {
                return Ok(None);
            };
            let creation = self.storage.relation_row_type_creation(relation);
            return match value {
                Datum::Null => Ok(Datum::Null),
                Datum::Text(text) => super::exec::decode_composite_text(
                    text,
                    creation,
                    self.storage,
                    self.txid,
                    arena,
                    sequences,
                ),
                value => super::exec::cast_composite_value(
                    value,
                    creation,
                    self.storage,
                    self.txid,
                    arena,
                    sequences,
                ),
            }
            .map(Some);
        };
        super::exec::coerce_enum_value(
            value,
            Some(self.storage.enum_for(slot, self.txid).creation()),
            self.storage,
            self.txid,
            arena,
        )
        .map(Some)
    }

    fn user_type_name<'a>(
        &self,
        type_name: &str,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        self.user_type_oid(type_name).map_or(Ok(None), |oid| {
            super::catalog::user_type_name_text(self.storage, self.txid, oid, arena)
        })
    }

    fn user_type_oid(&self, type_name: &str) -> Option<i32> {
        super::catalog::user_type_oid(self.storage, self.txid, type_name)
    }

    fn information_schema_row_type_oid(&self, type_name: &str) -> Option<i32> {
        super::catalog::information_schema_row_type_oid(
            type_name,
            self.storage.information_schema_on_path(),
        )
    }

    fn declared_user_type_oid(
        &self,
        ctype: ColType,
        identity: crate::storage::UserTypeName,
    ) -> Option<i32> {
        self.storage
            .routine_type_oid(ctype, Some(identity), self.txid)
    }

    fn domain_base_type(&self, type_oid: i32) -> Option<ColType> {
        self.storage.domain_base_type_for_oid(type_oid, self.txid)
    }

    fn domain_collation(&self, type_oid: i32) -> Option<super::ast::Collation> {
        self.storage.domain_collation_for_oid(type_oid, self.txid)
    }

    fn compatible_element_oid(&self, inputs: &[(bool, i32)]) -> Option<i32> {
        self.storage.compatible_element_oid(inputs, self.txid)
    }

    fn select_common_type(&self, inputs: &[i32]) -> Result<i32, crate::storage::CommonTypeFailure> {
        self.storage.select_common_type(inputs, self.txid)
    }

    fn user_type_identity_oid(
        &self,
        identity: crate::storage::UserTypeName,
        array: bool,
    ) -> Option<i32> {
        self.storage
            .user_type_identity_oid(identity, array, self.txid)
    }
}

fn privilege_relation_oid(
    storage: &Storage,
    transaction: u32,
    relation: PrivilegeRelation<'_>,
) -> Result<i32, SqlError> {
    let written = match relation {
        PrivilegeRelation::Name(written) => written,
        PrivilegeRelation::Oid(oid) => return Ok(oid),
    };
    let parsed = super::identifiers::QualifiedObjectName::parse(written)?;
    parsed.require_database(storage.current_database_name(transaction))?;
    if let Some(schema) = parsed.schema.as_ref() {
        let schema_exists = if schema.as_str() == "pg_temp" {
            super::catalog::current_temporary_namespace_oid(storage, transaction) != 0
        } else {
            super::catalog::schema_oid_by_name(storage, transaction, schema.as_str()).is_some()
        };
        if !schema_exists {
            return Err(sql_err!(
                sqlstate::INVALID_SCHEMA_NAME,
                r#"schema "{}" does not exist"#,
                schema.as_str()
            ));
        }
        if storage
            .find_schema_visible(schema.as_str(), transaction)
            .is_some()
        {
            storage.require_schema_usage(schema.as_str(), transaction)?;
        }
    }
    super::catalog::relation_oid_for_name(
        storage,
        transaction,
        parsed.schema.as_ref().map(crate::storage::SqlName::as_str),
        parsed.name.as_str(),
    )
    .oid()
    .ok_or_else(|| {
        sql_err!(
            sqlstate::UNDEFINED_TABLE,
            r#"relation "{}" does not exist"#,
            written
        )
    })
}

pub(super) fn privilege_relation(
    storage: &Storage,
    transaction: u32,
    relation: PrivilegeRelation<'_>,
) -> Result<Option<crate::storage::ResolvedRelation>, SqlError> {
    let oid = privilege_relation_oid(storage, transaction, relation)?;
    if super::catalog::catalog_relation_oid_by_oid(oid) {
        return Ok(Some(crate::storage::ResolvedRelation::Catalog));
    }
    if let Some(slot) = super::catalog::table_slot_by_oid(storage, transaction, oid) {
        return Ok(Some(crate::storage::ResolvedRelation::Table(slot)));
    }
    let resolved = super::catalog::view_slot_by_oid(storage, transaction, oid)
        .map(crate::storage::ResolvedRelation::View);
    if resolved.is_none() && matches!(relation, PrivilegeRelation::Name(_)) {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "privilege lookup for this relation kind is not implemented"
        ));
    }
    Ok(resolved)
}

fn privilege_role(storage: &Storage, role: Option<&str>, txid: u32) -> Option<usize> {
    match role {
        Some(role) => storage.find_role_visible(role, txid),
        None => storage.current_role_slot(txid),
    }
}

/// A complete privilege request, checked before a missing-object result.
struct PrivilegeRequirements {
    ordinary: crate::storage::PrivilegeSet,
    grant_option: crate::storage::PrivilegeSet,
}

impl PrivilegeRequirements {
    fn parse(written: &str, all: crate::storage::PrivilegeSet) -> Result<Self, SqlError> {
        let mut requested = Self {
            ordinary: crate::storage::PrivilegeSet::NONE,
            grant_option: crate::storage::PrivilegeSet::NONE,
        };
        for item in written.split(',') {
            let item = item.trim();
            const GRANT_OPTION: &str = " WITH GRANT OPTION";
            let (name, grant_option) = if item
                .get(item.len().saturating_sub(GRANT_OPTION.len())..)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(GRANT_OPTION))
            {
                (item[..item.len() - GRANT_OPTION.len()].trim_end(), true)
            } else {
                (item, false)
            };
            let privilege = if name.eq_ignore_ascii_case("select") {
                crate::storage::PrivilegeSet::SELECT
            } else if name.eq_ignore_ascii_case("insert") {
                crate::storage::PrivilegeSet::INSERT
            } else if name.eq_ignore_ascii_case("update") {
                crate::storage::PrivilegeSet::UPDATE
            } else if name.eq_ignore_ascii_case("delete") {
                crate::storage::PrivilegeSet::DELETE
            } else if name.eq_ignore_ascii_case("truncate") {
                crate::storage::PrivilegeSet::TRUNCATE
            } else if name.eq_ignore_ascii_case("references") {
                crate::storage::PrivilegeSet::REFERENCES
            } else if name.eq_ignore_ascii_case("trigger") {
                crate::storage::PrivilegeSet::TRIGGER
            } else if name.eq_ignore_ascii_case("usage") {
                crate::storage::PrivilegeSet::USAGE
            } else if name.eq_ignore_ascii_case("create") {
                crate::storage::PrivilegeSet::CREATE
            } else if name.eq_ignore_ascii_case("execute") {
                crate::storage::PrivilegeSet::EXECUTE
            } else if name.eq_ignore_ascii_case("maintain") {
                crate::storage::PrivilegeSet::MAINTAIN
            } else if name.eq_ignore_ascii_case("connect") {
                crate::storage::PrivilegeSet::CONNECT
            } else if name.eq_ignore_ascii_case("temporary") || name.eq_ignore_ascii_case("temp") {
                crate::storage::PrivilegeSet::TEMPORARY
            } else {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "unrecognized privilege type: \"{}\"",
                    name
                ));
            };
            if !all.contains(privilege) {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "unrecognized privilege type: \"{}\"",
                    name
                ));
            }
            if grant_option {
                requested.grant_option = requested.grant_option.union(privilege);
            } else {
                requested.ordinary = requested.ordinary.union(privilege);
            }
        }
        Ok(requested)
    }

    fn allows(
        &self,
        catalog_default: crate::storage::PrivilegeSet,
        has_privilege: impl Fn(crate::storage::PrivilegeSet) -> bool,
        has_grant_option: impl Fn(crate::storage::PrivilegeSet) -> bool,
    ) -> bool {
        for bit in 0..u16::BITS {
            let privilege = crate::storage::PrivilegeSet(1 << bit);
            if self.ordinary.contains(privilege)
                && (catalog_default.contains(privilege) || has_privilege(privilege))
                || self.grant_option.contains(privilege) && has_grant_option(privilege)
            {
                return true;
            }
        }
        false
    }
}

fn privilege_query(
    written: &str,
    catalog_default: crate::storage::PrivilegeSet,
    all: crate::storage::PrivilegeSet,
    has_privilege: impl Fn(crate::storage::PrivilegeSet) -> bool,
    has_grant_option: impl Fn(crate::storage::PrivilegeSet) -> bool,
) -> Result<bool, SqlError> {
    Ok(PrivilegeRequirements::parse(written, all)?.allows(
        catalog_default,
        has_privilege,
        has_grant_option,
    ))
}

fn object_privilege_query(
    storage: &Storage,
    txid: u32,
    role: Option<&str>,
    class: crate::storage::AccessClass,
    target: super::eval::PrivilegeObject<'_>,
    all: crate::storage::PrivilegeSet,
    privileges: &str,
) -> Result<Option<bool>, SqlError> {
    use super::eval::PrivilegeObject;
    use crate::storage::{AccessClass, AccessObject, LargeObjectOid};
    enum Lookup {
        Named(AccessObject),
        Numeric(i32),
    }
    let Some(role) = privilege_role(storage, role, txid) else {
        return Ok(None);
    };
    let target = match target {
        PrivilegeObject::Name(value) if class == AccessClass::LargeObject => {
            let oid = super::eval::parse_oid(value)?;
            Lookup::Numeric(oid as i32)
        }
        PrivilegeObject::Name(name) => {
            let object = storage
                .resolve_access_object(class, "", name, txid)
                .ok_or_else(|| {
                    let label = match class {
                        AccessClass::Database => "database",
                        AccessClass::Tablespace => "tablespace",
                        AccessClass::Language => "language",
                        AccessClass::ForeignDataWrapper => "foreign-data wrapper",
                        AccessClass::ForeignServer => "server",
                        _ => unreachable!("object privilege class was classified"),
                    };
                    let state = if class == AccessClass::Database {
                        sqlstate::INVALID_CATALOG_NAME
                    } else {
                        sqlstate::UNDEFINED_OBJECT
                    };
                    sql_err!(state, r#"{} "{}" does not exist"#, label, name)
                })?;
            Lookup::Named(object)
        }
        PrivilegeObject::Oid(oid) => Lookup::Numeric(oid),
    };
    let requested = PrivilegeRequirements::parse(privileges, all)?;
    if class != AccessClass::LargeObject && storage.role(role).attributes_to(txid).superuser {
        return Ok(Some(true));
    }
    let object = match target {
        Lookup::Named(object) => Some(object),
        Lookup::Numeric(oid) => {
            let slot = match class {
                AccessClass::Database => crate::storage::DatabaseOid::parse(oid)
                    .and_then(|oid| storage.database_slot_by_oid(oid, txid)),
                AccessClass::Tablespace => {
                    storage
                        .tablespaces_visible_to(txid)
                        .find_map(|(slot, definition)| {
                            let actual = super::catalog::tablespace_oid(slot, definition);
                            (actual == oid).then_some(slot)
                        })
                }
                AccessClass::Language => super::catalog::procedural_language_name(oid)
                    .and_then(|_| u16::try_from(oid).ok())
                    .map(usize::from),
                AccessClass::ForeignDataWrapper => {
                    storage.foreign_wrappers(txid).find_map(|(slot, _)| {
                        (storage.foreign_wrapper_entry(slot).oid() == oid).then_some(slot)
                    })
                }
                AccessClass::ForeignServer => {
                    storage.foreign_servers(txid).find_map(|(slot, _)| {
                        (storage.foreign_server_entry(slot).oid() == oid).then_some(slot)
                    })
                }
                AccessClass::LargeObject => LargeObjectOid::parse(oid as u32)
                    .and_then(|oid| storage.large_object_slot(oid, txid)),
                _ => unreachable!("object privilege class was classified"),
            };
            slot.and_then(|slot| u16::try_from(slot).ok())
                .map(|slot| AccessObject { class, slot })
        }
    };
    let Some(object) = object else {
        return Ok(None);
    };
    Ok(Some(requested.allows(
        crate::storage::PrivilegeSet::NONE,
        |privilege| storage.has_object_privilege(object, role, privilege, txid),
        |privilege| storage.has_object_grant_option(object, role, privilege, txid),
    )))
}

fn parameter_privilege_query(
    written: &str,
    has_privilege: impl Fn(crate::sql::ast::ParameterPrivileges) -> bool,
    has_grant_option: impl Fn(crate::sql::ast::ParameterPrivileges) -> bool,
) -> Result<bool, SqlError> {
    let mut answer = false;
    for item in written.split(',') {
        let item = item.trim();
        const GRANT_OPTION: &str = " WITH GRANT OPTION";
        let (name, grant_option) = if item
            .get(item.len().saturating_sub(GRANT_OPTION.len())..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case(GRANT_OPTION))
        {
            (item[..item.len() - GRANT_OPTION.len()].trim_end(), true)
        } else {
            (item, false)
        };
        let privilege = if name.eq_ignore_ascii_case("set") {
            crate::sql::ast::ParameterPrivileges::SET
        } else if name.eq_ignore_ascii_case("alter system") {
            crate::sql::ast::ParameterPrivileges::ALTER_SYSTEM
        } else {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "unrecognized privilege type: \"{}\"",
                name
            ));
        };
        answer |= if grant_option {
            has_grant_option(privilege)
        } else {
            has_privilege(privilege)
        };
    }
    Ok(answer)
}

fn sql_ok() -> Outcome {
    Ok(Ok(()))
}

fn sql_fail(e: SqlError) -> Outcome {
    Ok(Err(e))
}

/// The sole query-result wire boundary. Composite values are stored in rows as
/// canonical text, so binary output materializes them before the retryable
/// responder writes the PostgreSQL send representation.
pub(crate) fn emit_data_row(
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    responder: &mut Responder,
    values: &[Datum],
) -> Outcome {
    let rows = match responder.cursor_row_output() {
        crate::pg::respond::CursorRowOutput::Wire => None,
        crate::pg::respond::CursorRowOutput::Save(rows) => Some(rows),
        crate::pg::respond::CursorRowOutput::Discard => return sql_ok(),
    };
    if values
        .iter()
        .any(|value| matches!(value, Datum::PgDdlCommand))
    {
        return sql_fail(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "cannot display a value of type pg_ddl_command"
        ));
    }
    if let Some(rows) = rows {
        let value_at = |index: usize| Ok(values[index]);
        let len = match super::exec::projected_row_len_by(values.len(), value_at) {
            Ok(len) => len,
            Err(error) => return sql_fail(error),
        };
        let Some(total) = len.checked_add(4) else {
            return sql_fail(super::cursor_result_too_large());
        };
        let Ok(length) = u32::try_from(len) else {
            return sql_fail(super::cursor_result_too_large());
        };
        let out = rows.writable();
        if total > out.len() {
            return sql_fail(super::cursor_result_too_large());
        }
        // Publish the row boundary only after every typed value is encoded.
        if let Err(error) =
            super::exec::encode_projected_by_into(values.len(), value_at, &mut out[4..total])
        {
            return sql_fail(error);
        }
        out[..4].copy_from_slice(&length.to_le_bytes());
        rows.advance(total);
        return sql_ok();
    }
    let formats = responder.result_formats();
    let catalog = storage_catalog(storage, arena, txid);
    let mut text_values = [Datum::Null; MAX_PROJ];
    for (index, output) in text_values.iter_mut().enumerate().take(values.len()) {
        *output =
            match super::eval::materialize_composite_text_output(values[index], &catalog, arena) {
                Ok(value) => value,
                Err(error) => return sql_fail(error),
            };
    }
    let text_values = &text_values[..values.len()];
    let any_binary = (0..values.len()).any(|index| formats.is_binary(index));
    if !any_binary {
        return responder.data_row(text_values).map(|()| Ok(()));
    }
    let mut plans = [super::exec::BinaryFieldPlan::Direct; MAX_PROJ];
    for (index, plan) in plans.iter_mut().enumerate().take(values.len()) {
        if formats.is_binary(index) {
            if formats.is_binary(index)
                && responder.result_type_oid(index).is_some_and(|oid| {
                    super::exec::binary_output_capability(storage, oid, txid)
                        == super::exec::BinaryOutputCapability::MissingAclItemSend
                })
            {
                return sql_fail(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "no binary output function available for type aclitem"
                ));
            }
            *plan = match super::exec::binary_field_plan(&values[index], storage, txid, arena) {
                Ok(plan) => plan,
                Err(error) => return sql_fail(error),
            };
            if formats.is_binary(index)
                && matches!(*plan, super::exec::BinaryFieldPlan::Unavailable)
            {
                return sql_fail(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "no binary output function available for type aclitem"
                ));
            }
        }
    }
    let render = responder.render_context();
    let emit = |message: &mut crate::pg::wire::MsgOut, selected: ResultFmt| {
        for (index, value) in values.iter().enumerate() {
            if selected.is_binary(index) {
                super::exec::encode_binary_field_plan(message, value, plans[index]);
            } else {
                Responder::encode_value_text(message, &text_values[index], render);
            }
        }
    };
    responder.data_row_prepared(values, &|message| emit(message, formats))?;
    sql_ok()
}

/// The aggregate hook data for a select's items: the aggregate-call node
/// addresses and their folded values.
type AggregateHookData<'a> = (&'a [*const Expr<'a>], &'a [Datum<'a>]);

/// FROM-less aggregation: PostgreSQL treats the missing FROM clause as a
/// single virtual row (zero rows when WHERE is false). Returns the aggregate
/// hook data for evaluating the select items, or None when the query yields
/// no output row at all (WHERE false under GROUP BY, or HAVING false).
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
pub(super) fn fromless_aggregate_hooks<'a, R: ColumnLookup<'a>>(
    statement: &'a Select<'a>,
    agg_nodes: &[(*const Expr<'a>, &'a Expr<'a>)],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &R,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Option<AggregateHookData<'a>>, SqlError> {
    let pass = match statement.where_clause {
        Some(w) => where_passes(w, arena, params, row, hooks)?,
        None => true,
    };
    let aggregate = instrument::node(instrument::Role::Aggregate);
    if pass {
        instrument::node(instrument::Role::Result).row();
    }
    if !statement.group_by.is_empty() && !pass {
        // Zero input rows grouped: zero groups, zero output rows (a plain
        // aggregate still emits its one row over the empty input).
        return Ok(None);
    }
    let states = arena
        .alloc_slice_with(agg_nodes.len(), |_| AggState::default())
        .map_err(|_| arena_full())?;
    let columns = subquery::SubqueryColumns {
        scope: None,
        outer: Some(row),
        catalog: super::exec::CatalogCols {
            remote_ctid: false,
            definition: None,
            alias: None,
            output_aliases: &[],
            storage,
            txid,
            arena,
        },
    };
    for (i, (_, node)) in agg_nodes.iter().enumerate() {
        states[i].init(node, storage, txid, &columns, arena)?;
    }
    if pass {
        for (i, (_, node)) in agg_nodes.iter().enumerate() {
            states[i].update(node, arena, params, row, hooks)?;
        }
    }
    let values = arena
        .alloc_slice_with(agg_nodes.len(), |_| Datum::Null)
        .map_err(|_| arena_full())?;
    for (i, state) in states[..agg_nodes.len()].iter_mut().enumerate() {
        state.initialize_direct_inputs(agg_nodes[i].1, arena, params, row, hooks)?;
        values[i] = state.finish(arena, hooks.catalog)?;
    }
    let ptrs: &[*const Expr] = arena
        .alloc_slice_with(agg_nodes.len(), |i| agg_nodes[i].0)
        .map_err(|_| arena_full())?;
    if let Some(h) = statement.having {
        let agg_hooks = EvalHooks {
            aggs: Some((ptrs, values)),
            ..*hooks
        };
        let held = matches!(
            eval_full(h, arena, params, row, &agg_hooks)?,
            Datum::Bool(true)
        );
        if !held {
            aggregate.filtered();
            return Ok(None);
        }
    }
    aggregate.row();
    Ok(Some((ptrs, values)))
}

/// A bare parameter whose type the description left as text takes its
/// bound value's type.
fn patch_param_column_types<'a>(
    items: &'a [SelectItem<'a>],
    scope: Option<&QueryScope<'a>>,
    params: &[Datum],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    columns: &mut [ColDesc],
) -> Result<(), SqlError> {
    let mut slot = 0usize;
    for item in items {
        match item {
            SelectItem::Wildcard(_) => slot += scope.map_or(0, |s| s.star_columns()),
            SelectItem::TableWildcard(q) => {
                slot += scope
                    .and_then(|s| s.qualified_star_columns(q).ok())
                    .unwrap_or(0);
            }
            SelectItem::RecordStar(base) => {
                slot += record_star_width(base, scope, None, storage, txid, arena)?;
            }
            SelectItem::Expr { expression, .. } => {
                if slot < columns.len()
                    && let Expr::Param(n) = **expression
                    && let Some(v) = params.get(n as usize - 1)
                    && !v.is_null()
                    && columns[slot].type_oid == super::types::oid::TEXT
                    && let Some(ct) = super::exec::coltype_of_oid(v.type_oid())
                {
                    columns[slot] = ColDesc::of_type(columns[slot].name, ct);
                }
                slot += 1;
            }
        }
    }
    Ok(())
}

/// PostgreSQL checks `EXECUTE` on every function a plan calls when the
/// executor starts, so a revoked function fails even when no row reaches it.
pub(super) fn require_select_routine_execute<'a>(
    statement: &Select<'a>,
    scope: &QueryScope<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<(), SqlError> {
    let catalog = storage_catalog(storage, arena, txid);
    if !super::eval::CatalogAccess::routine_privileges_present(&catalog) {
        return Ok(());
    }
    require_select_expressions_execute(statement, &ScopeSchema(scope), &catalog, false)
}

/// [`require_select_routine_execute`] for one `SELECT` of an `INSERT` source
/// whose routine calls run later, as each row is inserted: the plan still
/// checks them when it starts.
pub(crate) fn require_source_routine_execute<'s, 'a: 's>(
    statement: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'s Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<(), SqlError> {
    let catalog = storage_catalog(storage, arena, txid);
    if !super::eval::CatalogAccess::routine_privileges_present(&catalog) {
        return Ok(());
    }
    match statement.from.as_ref() {
        Some(from) => {
            let from: &'s FromClause<'s> = from;
            let scope = QueryScope::resolve_schema(storage, from, txid, arena, outer)?;
            require_select_expressions_execute(statement, &ScopeSchema(&scope), &catalog, false)
        }
        None => match outer {
            Some(outer) => require_select_expressions_execute(statement, outer, &catalog, false),
            None => require_select_expressions_execute(
                statement,
                &super::eval::NoColumns,
                &catalog,
                false,
            ),
        },
    }
}

/// Checks `EXECUTE` behind each expression of one `SELECT` level; `exists`
/// skips the select list an `EXISTS` test discards.
fn require_select_expressions_execute<'a>(
    statement: &Select<'a>,
    row: &dyn ColumnLookup<'a>,
    catalog: &dyn super::eval::CatalogAccess,
    exists: bool,
) -> Result<(), SqlError> {
    let hooks = super::eval::EvalHooks {
        catalog: Some(catalog),
        ..super::eval::NO_HOOKS
    };
    let items = statement
        .items
        .iter()
        .filter(|_| !exists)
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                Some(*expression)
            }
            _ => None,
        });
    let joins = statement
        .from
        .iter()
        .flat_map(|from| from.joins.iter().filter_map(|join| join.on));
    let orders = statement.order_by.iter().map(|order| order.expression);
    for expression in items
        .chain(statement.where_clause)
        .chain(statement.group_by.iter().copied())
        .chain(statement.having)
        .chain(statement.distinct_on.iter().copied())
        .chain(joins)
        .chain(orders)
        .chain(statement.limit)
        .chain(statement.offset)
    {
        super::eval::require_expression_builtin_execute(expression, row, &hooks)?;
    }
    Ok(())
}

/// Checks a SQL-language routine body statement as PostgreSQL's parse
/// analysis does at `CREATE FUNCTION`: a query's relations, columns,
/// functions and types, and a data-changing statement's target relation.
/// Nothing is read or written.
pub(crate) fn analyse_routine_statement<'a>(
    statement: &'a Stmt<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let statement = expand_outer_table_stars(statement, storage, txid, arena)?;
    let target = match statement {
        Stmt::Select(select) => {
            let mark = arena.mark();
            let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
            let described = expand_ctes(select, storage, txid, arena).and_then(|select| {
                describe_select(
                    select,
                    storage,
                    txid,
                    arena,
                    &mut columns,
                    crate::sql::exec::DescriptionTarget::Sql,
                    None,
                )
            });
            // Only the verdict leaves; the description is discarded.
            unsafe { arena.rewind_to(mark) };
            return described.map(|_| ());
        }
        Stmt::Insert(statement) => statement.table,
        Stmt::Update(statement) => statement.table,
        Stmt::Delete(statement) => statement.table,
        _ => return Ok(()),
    };
    if storage
        .resolve_relation(target.schema, target.name, txid)
        .is_some()
    {
        // Target columns and the values assigned to them are analysed with
        // the statement.
        return validate_dml_assignment_casts(statement, storage, txid, arena, None);
    }
    if let Some(relation) =
        super::catalog::named_relation(storage, txid, target.schema, target.name)
    {
        use super::catalog::RelationKind;
        let error = match relation.kind {
            RelationKind::Toast => sql_err!(
                sqlstate::WRONG_OBJECT_TYPE,
                "cannot change TOAST relation \"{}\"",
                target.name
            ),
            RelationKind::Sequence => sql_err!(
                sqlstate::WRONG_OBJECT_TYPE,
                "cannot change sequence \"{}\"",
                target.name
            ),
            _ => relation.open_error(target.name),
        };
        return Err(crate::sql::error_position::at_reference(
            error,
            target.schema.unwrap_or(target.name),
        ));
    }
    let error = match target.schema {
        Some(schema) => sql_err!(
            sqlstate::UNDEFINED_TABLE,
            "relation \"{}.{}\" does not exist",
            schema,
            target.name
        ),
        None => sql_err!(
            sqlstate::UNDEFINED_TABLE,
            "relation \"{}\" does not exist",
            target.name
        ),
    };
    Err(crate::sql::error_position::at_reference(
        error,
        target.schema.unwrap_or(target.name),
    ))
}

/// PostgreSQL's parse analysis of a stored query (`PREPARE`): the operators,
/// functions and condition types of the query, its join conditions, its set
/// operation branches, derived tables and subqueries resolve before it ever
/// runs. `select` has its views and `WITH` queries expanded. `LATERAL`
/// derived tables and `FROM`-less subqueries are analysed when they run.
/// Constant folding errors wait for planning, as in PostgreSQL.
pub(crate) fn analyse_select<'a>(
    select: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<(), SqlError> {
    // `transformLimitClause` coerces OFFSET, then LIMIT, to bigint.
    for clause in [select.offset, select.limit].into_iter().flatten() {
        if let Expr::Str(literal) = clause {
            convert_literal(literal, Some(ColType::Int8), arena)?;
        }
    }
    if let Some(body) = select.set_body {
        return analyse_set_tree(body, storage, txid, arena, outer);
    }
    let Some(from) = select.from.as_ref() else {
        return match outer {
            None => analyse_fromless_select(select, storage, txid, arena),
            // A level without FROM reads only its enclosing queries' columns.
            Some(row) => level_expressions(select)
                .try_for_each(|expression| analyse_sublinks(expression, storage, txid, arena, row)),
        };
    };
    for table in core::iter::once(&from.base).chain(from.joins.iter().map(|join| &join.table)) {
        if let Some(subquery) = table.subquery
            && !table.lateral
        {
            analyse_select(subquery, storage, txid, arena, outer)?;
        }
    }
    let scope = QueryScope::resolve_schema(storage, from, txid, arena, outer)?;
    let schema = ScopeSchema(&scope);
    let row = Chained {
        inner: &schema,
        outer,
    };
    let catalog = CatalogScopeCols {
        scope: &scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    // `transformFromClause` analyses join conditions before the output list.
    for join in from.joins {
        if let Some(condition) = join.on {
            if outer.is_none() {
                super::exec::infer_type_res(condition, &catalog)?;
            }
            analyse_sublinks(condition, storage, txid, arena, &row)?;
        }
    }
    check_select_types(select, &scope, storage, txid, arena, outer)?;
    // Unknown literals convert during analysis, before constants fold.
    check_key_types(select, &scope, arena, storage, txid)?;
    for expression in level_expressions(select) {
        analyse_sublinks(expression, storage, txid, arena, &row)?;
    }
    Ok(())
}

/// A query level's output list, `WHERE`, `GROUP BY`, `HAVING` and `ORDER BY`
/// expressions, in the order PostgreSQL's analysis reaches their sublinks.
fn level_expressions<'a>(select: &'a Select<'a>) -> impl Iterator<Item = &'a Expr<'a>> {
    select
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                Some(*expression)
            }
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => None,
        })
        .chain(select.where_clause)
        .chain(select.group_by.iter().copied())
        .chain(select.having)
        .chain(select.order_by.iter().map(|key| key.expression))
}

/// [`analyse_select`] for the condition of a stored `UPDATE` or `DELETE`,
/// over its target and `FROM`/`USING` tables.
pub(crate) fn analyse_dml_condition<'a>(
    statement: &'a Stmt<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<(), SqlError> {
    let (target, alias, extra, condition) = match statement {
        Stmt::Update(update) => (update.table, update.alias, update.from, update.where_clause),
        Stmt::Delete(delete) => (
            delete.table,
            delete.alias,
            delete.using,
            delete.where_clause,
        ),
        _ => return Ok(()),
    };
    let Some(condition) = condition else {
        return Ok(());
    };
    let scope =
        dependencies::dml_dependency_scope(storage, target, alias, extra, txid, arena, None)?;
    let columns = CatalogScopeCols {
        scope: &scope,
        outer,
        storage,
        txid,
        arena,
    };
    super::exec::infer_type_res(condition, &columns)?;
    check_condition_type("WHERE", condition, &columns, storage, txid, arena)?;
    check_literal_operands(condition, &scope, storage, txid, arena)?;
    let schema = ScopeSchema(&scope);
    let row = Chained {
        inner: &schema,
        outer,
    };
    analyse_sublinks(condition, storage, txid, arena, &row)
}

/// PostgreSQL's analysis of an `INSERT` rule action's `RETURNING` list: the
/// rule's OLD and NEW exist but cannot be reached there, where `old` and
/// `new` name the inserted row.
pub(crate) fn check_rule_insert_returning<'a>(
    statement: &'a Stmt<'a>,
    storage: &Storage,
    txid: u32,
    rule: &dyn ColumnLookup<'a>,
) -> Result<(), SqlError> {
    let Stmt::Insert(insert) = statement else {
        return Ok(());
    };
    let returning = insert.returning;
    let Some(crate::storage::ResolvedRelation::Table(slot)) =
        storage.resolve_relation(insert.table.schema, insert.table.name, txid)
    else {
        return Ok(());
    };
    let definition = storage.table_def(slot, txid);
    let mut hidden = None;
    for item in returning.items {
        if let SelectItem::Expr { expression, .. } = item {
            expression.for_each_column_reference(&mut |qualifier, name| {
                if hidden.is_none()
                    && let Some(qualifier) = qualifier
                    && (qualifier == returning.old_name() || qualifier == returning.new_name())
                    && definition.column_index(name).is_none()
                    && rule.col_type(Some(qualifier), name).is_some()
                {
                    hidden = Some(crate::sql::error_position::at_reference(
                        crate::sql::error_position::with_detail(
                            sql_err!(
                                sqlstate::UNDEFINED_COLUMN,
                                "column {}.{} does not exist",
                                qualifier,
                                name
                            ),
                            format_args!(
                                "There is a column named \"{}\" in table \"{}\", but it cannot be referenced from this part of the query.",
                                name, qualifier
                            ),
                        ),
                        qualifier,
                    ));
                }
            });
        }
    }
    hidden.map_or(Ok(()), Err)
}

/// PostgreSQL's parse analysis of a rewrite rule action at `CREATE RULE`,
/// with OLD and NEW typed by `transition`: a query's relations, operators
/// and types, and a data-changing statement's condition and assignments.
/// Nothing is read or written.
/// PostgreSQL's grouping check of a rule action's query: the rule's OLD and
/// NEW are range table entries of the action's own query, so a grouped
/// query reads them only through its grouping keys or aggregates.
fn check_rule_query_grouping(select: &Select<'_>) -> Result<(), SqlError> {
    fn ungrouped<'a>(expression: &'a Expr<'a>, keys: &[&Expr<'_>]) -> Result<(), SqlError> {
        if keys.iter().any(|key| **key == *expression) || expression.is_aggregate_use() {
            return Ok(());
        }
        if let Expr::Column {
            qualifier: Some(qualifier),
            name,
        } = expression
            && (qualifier.eq_ignore_ascii_case("old") || qualifier.eq_ignore_ascii_case("new"))
        {
            return Err(crate::sql::error_position::at_reference(
                sql_err!(
                    sqlstate::GROUPING_ERROR,
                    "column \"{}.{}\" must appear in the GROUP BY clause or be used in an aggregate function",
                    qualifier,
                    name
                ),
                qualifier,
            ));
        }
        if matches!(
            expression,
            Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) | Expr::RowSubquery { .. }
        ) {
            return Ok(());
        }
        walk_children(expression, &mut |child| ungrouped(child, keys))
    }
    let items = || {
        select.items.iter().filter_map(|item| match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                Some(*expression)
            }
            _ => None,
        })
    };
    let grouped = select.groups_rows()
        || items().chain(select.having).any(|expression| {
            let mut aggregate = false;
            let _ = walk_expression_tree(expression, &mut |node| {
                aggregate |= node.is_aggregate_use();
            });
            aggregate
        });
    if !grouped {
        return Ok(());
    }
    for expression in items().chain(select.having) {
        ungrouped(expression, select.group_by)?;
    }
    Ok(())
}

pub(crate) fn analyse_rule_action<'a>(
    statement: &'a Stmt<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    transition: &dyn ColumnLookup<'a>,
) -> Result<(), SqlError> {
    match statement {
        Stmt::Select(select) => {
            let mark = arena.mark();
            let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
            let analysed = expand_ctes(select, storage, txid, arena).and_then(|select| {
                describe_select(
                    select,
                    storage,
                    txid,
                    arena,
                    &mut columns,
                    crate::sql::exec::DescriptionTarget::Sql,
                    Some(&scope::OuterColumnTypes(transition)),
                )?;
                analyse_select(select, storage, txid, arena, Some(transition))?;
                check_rule_query_grouping(select)?;
                if select.from.is_none() && select.set_body.is_none() {
                    let catalog = storage_catalog(storage, arena, txid);
                    let columns = super::eval::RuntimeColumnTypes {
                        row: transition,
                        catalog: Some(&catalog),
                    };
                    for item in select.items {
                        if let SelectItem::Expr { expression, .. } = item {
                            check_literal_operands_typed(
                                expression,
                                &|other| {
                                    super::exec::infer_type_res(other, &columns)
                                        .ok()
                                        .and_then(|(oid, _)| ColType::from_oid(oid))
                                },
                                storage,
                                txid,
                                arena,
                            )?;
                        }
                    }
                }
                Ok(())
            });
            // Only the verdict leaves; the description is discarded.
            unsafe { arena.rewind_to(mark) };
            analysed
        }
        Stmt::SetQuery(query) => {
            analyse_set_tree(query.body, storage, txid, arena, Some(transition))
        }
        Stmt::Insert(insert)
            if insert
                .select
                .is_some_and(|select| select.set_body.is_none() && select.from.is_some()) =>
        {
            // The inserted query is analysed as a SELECT action is, with
            // OLD and NEW as its outer row.
            let select = insert.select.expect("checked above");
            let mark = arena.mark();
            let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
            let analysed = expand_ctes(select, storage, txid, arena).and_then(|select| {
                describe_select(
                    select,
                    storage,
                    txid,
                    arena,
                    &mut columns,
                    crate::sql::exec::DescriptionTarget::Sql,
                    Some(&scope::OuterColumnTypes(transition)),
                )?;
                analyse_select(select, storage, txid, arena, Some(transition))
            });
            unsafe { arena.rewind_to(mark) };
            analysed?;
            check_rule_query_grouping(select)?;
            validate_dml_assignment_casts(statement, storage, txid, arena, Some(transition))
        }
        Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) => {
            if let Stmt::Insert(crate::sql::ast::Insert {
                select: Some(select),
                ..
            }) = statement
            {
                check_rule_query_grouping(select)?;
            }
            // Views the action reads are analysed through their queries.
            let expanded =
                cte::expand_dml_ctes_schema(statement, &[], storage, txid, None, None, arena)?;
            analyse_dml_condition(expanded, storage, txid, arena, Some(transition))?;
            validate_dml_assignment_casts(statement, storage, txid, arena, Some(transition))
        }
        _ => Ok(()),
    }
}

/// [`analyse_select`] for every subquery of `expression`, with `row` as the
/// outer query's columns.
pub(crate) fn analyse_sublinks<'a>(
    expression: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    row: &dyn ColumnLookup<'a>,
) -> Result<(), SqlError> {
    match expression {
        Expr::Subquery(select)
        | Expr::Exists(select)
        | Expr::ArraySubquery(select)
        | Expr::RowSubquery { select, .. } => {
            analyse_select(select, storage, txid, arena, Some(row))
        }
        Expr::InSubquery {
            operand, select, ..
        }
        | Expr::QuantifiedSubquery {
            operand, select, ..
        } => {
            analyse_sublinks(operand, storage, txid, arena, row)?;
            analyse_select(select, storage, txid, arena, Some(row))
        }
        _ => walk_children(expression, &mut |child| {
            analyse_sublinks(child, storage, txid, arena, row)
        }),
    }
}

/// [`analyse_select`] for every branch of a set-operation query.
pub(crate) fn analyse_set_query<'a>(
    query: &'a crate::sql::ast::SetQuery<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    analyse_set_tree(query.body, storage, txid, arena, None)
}

fn analyse_set_tree<'a>(
    tree: &'a crate::sql::ast::SetTree<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<(), SqlError> {
    match tree {
        crate::sql::ast::SetTree::Select(select) => {
            analyse_select(select, storage, txid, arena, outer)
        }
        crate::sql::ast::SetTree::Op { left, right, .. } => {
            analyse_set_tree(left, storage, txid, arena, outer)?;
            analyse_set_tree(right, storage, txid, arena, outer)
        }
    }
}

/// [`analyse_routine_statement`] for every statement of a parsed body.
pub(crate) fn analyse_routine_program<'a>(
    program: &RoutineFunctionProgram<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    for prelude in program.preceding {
        if let RoutinePrelude::Statement(statement) = prelude {
            analyse_routine_statement(statement, storage, txid, arena)?;
        }
    }
    match program.result {
        RoutineFunctionResult::Query(RoutineQuery::Select(select)) => {
            let statement = arena
                .alloc(Stmt::Select(**select))
                .map_err(|_| arena_full())?;
            analyse_routine_statement(statement, storage, txid, arena)
        }
        RoutineFunctionResult::DataModification(statement)
        | RoutineFunctionResult::Void(statement) => {
            analyse_routine_statement(statement, storage, txid, arena)
        }
        _ => Ok(()),
    }
}

/// PostgreSQL resolves an operator between a typed value and an
/// unknown-type literal by converting the literal to the value's type while
/// analysing the query, so `WHERE a = 'abc'` on an integer column fails
/// before any row is read, pointing at the literal.
fn check_literal_operands<'a>(
    expression: &'a Expr<'a>,
    scope: &QueryScope<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    check_literal_operands_typed(
        expression,
        &|other| {
            infer_scope_type(other, scope, storage, txid, arena)
                .ok()
                .and_then(|(oid, _)| ColType::from_oid(oid))
        },
        storage,
        txid,
        arena,
    )
}

/// [`check_literal_operands`] with `infer` naming each operand's type.
pub(crate) fn check_literal_operands_typed<'a>(
    expression: &'a Expr<'a>,
    infer: &dyn Fn(&'a Expr<'a>) -> Option<ColType>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    use crate::sql::ast::BinaryOp;
    // The literal takes the type PostgreSQL's operator resolution gives it.
    let convert_operand =
        |literal: &'a str, other: &'a Expr<'a>, operator: &BinaryOp, left: bool| {
            let (Some(ctype), Some(symbol)) = (infer(other), operator.operator_name()) else {
                return Ok(());
            };
            if record_comparison(operator, ctype) {
                return Err(anonymous_record_input(literal));
            }
            // Object-identifier types compare with the `oid` operators, so the
            // literal converts to `oid`, not to the other operand's type.
            let ctype = if ctype == ColType::Regtype || ctype.is_reg_object() {
                ColType::Oid
            } else {
                ctype
            };
            let (known, unknown) = (Some(ctype.oid()), Some(super::types::oid::UNKNOWN));
            let inputs = if left {
                super::catalog::builtin_operator_input_oids(symbol, unknown, known)
            } else {
                super::catalog::builtin_operator_input_oids(symbol, known, unknown)
            };
            let target = inputs.and_then(
                |(left_input, right_input)| {
                    if left { left_input } else { right_input }
                },
            );
            convert_literal(literal, target.and_then(ColType::from_oid), arena)
        };
    match expression {
        Expr::Binary {
            operator,
            left,
            right,
            ..
        } => {
            check_literal_operands_typed(left, infer, storage, txid, arena)?;
            check_literal_operands_typed(right, infer, storage, txid, arena)?;
            match (left, right) {
                (Expr::Str(_), Expr::Str(_)) => Ok(()),
                (Expr::Str(literal), other) => convert_operand(literal, other, operator, true),
                (other, Expr::Str(literal)) => convert_operand(literal, other, operator, false),
                _ => Ok(()),
            }
        }
        Expr::InList { operand, list, .. } => {
            check_literal_operands_typed(operand, infer, storage, txid, arena)?;
            for item in *list {
                match item {
                    Expr::Str(literal) if !matches!(operand, Expr::Str(_)) => {
                        convert_operand(literal, operand, &BinaryOp::Eq, false)?
                    }
                    item => check_literal_operands_typed(item, infer, storage, txid, arena)?,
                }
            }
            Ok(())
        }
        // The arguments PostgreSQL resolves to one common type convert to it.
        Expr::Call {
            name,
            args,
            over: None,
            ..
        } if matches!(*name, "coalesce" | "greatest" | "least")
            && args
                .iter()
                .any(|argument| !matches!(argument, Expr::Str(_))) =>
        {
            let common = super::eval::funcs::conditional::literal_argument_type(args, infer);
            for argument in *args {
                match argument {
                    Expr::Str(literal) => convert_literal(literal, common, arena)?,
                    argument => {
                        check_literal_operands_typed(argument, infer, storage, txid, arena)?
                    }
                }
            }
            Ok(())
        }
        Expr::Call {
            name: "nullif",
            args: [left, right],
            over: None,
            ..
        } => {
            check_literal_operands_typed(left, infer, storage, txid, arena)?;
            check_literal_operands_typed(right, infer, storage, txid, arena)?;
            match (left, right) {
                (Expr::Str(_), Expr::Str(_)) => Ok(()),
                (Expr::Str(literal), other) => convert_operand(literal, other, &BinaryOp::Eq, true),
                (other, Expr::Str(literal)) => {
                    convert_operand(literal, other, &BinaryOp::Eq, false)
                }
                _ => Ok(()),
            }
        }
        // An array constructor's unknown elements take its element type.
        Expr::Array(items)
            if items.iter().any(|item| matches!(item, Expr::Str(_)))
                && items.iter().any(|item| !matches!(item, Expr::Str(_))) =>
        {
            match infer(expression) {
                Some(ColType::Array(element)) => convert_array_elements(
                    expression,
                    element.to_coltype(),
                    infer,
                    storage,
                    txid,
                    arena,
                ),
                _ => walk_children(expression, &mut |child| {
                    check_literal_operands_typed(child, infer, storage, txid, arena)
                }),
            }
        }
        // `ARRAY['1', 'x']::int[]` converts each unknown element to the
        // element type, as PostgreSQL coerces the array constructor.
        Expr::Cast {
            operand: operand @ Expr::Array(_),
            type_name,
            ..
        } => match ColType::from_sql_name(type_name) {
            Some(ColType::Array(element)) => {
                convert_array_elements(operand, element.to_coltype(), infer, storage, txid, arena)
            }
            _ => check_literal_operands_typed(operand, infer, storage, txid, arena),
        },
        // An unknown literal passed to a builtin function converts to the
        // parameter type of the candidate PostgreSQL's function resolution
        // selects, given the other arguments' types.
        Expr::Call {
            kind: crate::sql::ast::CallKind::Routine,
            name,
            args,
            argument_names: [],
            variadic: false,
            star: false,
            over: None,
            ..
        } if args.iter().any(|argument| matches!(argument, Expr::Str(_))) => {
            let mut oids = [super::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
            if args.len() > oids.len() {
                return Ok(());
            }
            for (oid, argument) in oids.iter_mut().zip(*args) {
                if matches!(argument, Expr::Str(_) | Expr::Null) {
                    continue;
                }
                check_literal_operands_typed(argument, infer, storage, txid, arena)?;
                let Some(ctype) = infer(argument) else {
                    return Ok(());
                };
                *oid = ctype.oid();
            }
            let oids = &oids[..args.len()];
            let crate::storage::RoutineCallSelection::Builtin { oid, .. } = storage
                .select_routine_call(
                    name,
                    &[],
                    oids,
                    false,
                    txid,
                    crate::storage::RoutineCallKind::Function,
                )
            else {
                return Ok(());
            };
            let Some(parameters) = storage.builtin_call_input_oids(oid, &[], oids, false, txid)
            else {
                return Ok(());
            };
            for (argument, parameter) in args.iter().zip(parameters) {
                if let Expr::Str(literal) = argument {
                    convert_literal(literal, ColType::from_oid(parameter), arena)?;
                }
            }
            Ok(())
        }
        Expr::Case {
            operand: None,
            whens,
            otherwise,
            ..
        } => {
            let common = infer(expression);
            for (condition, result) in *whens {
                check_literal_operands_typed(condition, infer, storage, txid, arena)?;
                match result {
                    Expr::Str(literal) => convert_literal(literal, common, arena)?,
                    result => check_literal_operands_typed(result, infer, storage, txid, arena)?,
                }
            }
            match otherwise {
                Some(Expr::Str(literal)) => convert_literal(literal, common, arena),
                Some(result) => check_literal_operands_typed(result, infer, storage, txid, arena),
                None => Ok(()),
            }
        }
        // `row = ANY('{...}')` reads the literal as `record[]`.
        Expr::AnyAll {
            operand,
            operator,
            array: Expr::Str(literal),
            ..
        } if infer(operand).is_some_and(|ctype| record_comparison(operator, ctype)) => {
            check_literal_operands_typed(operand, infer, storage, txid, arena)?;
            Err(anonymous_record_input(literal))
        }
        Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_)
        | Expr::RowSubquery { .. }
        | Expr::InSubquery { .. }
        | Expr::QuantifiedSubquery { .. } => Ok(()),
        _ => walk_children(expression, &mut |child| {
            check_literal_operands_typed(child, infer, storage, txid, arena)
        }),
    }
}

/// Whether `operator` compares a row value of type `ctype` through
/// PostgreSQL's `record` operators, which read an unknown literal as an
/// anonymous `record`.
fn record_comparison(operator: &crate::sql::ast::BinaryOp, ctype: ColType) -> bool {
    use crate::sql::ast::BinaryOp::{Eq, Gt, GtEq, Lt, LtEq, NotEq};
    matches!(ctype, ColType::Record | ColType::Composite(_))
        && matches!(operator, Eq | NotEq | Lt | LtEq | Gt | GtEq)
}

/// `record_in`'s refusal of an untyped row literal, at the literal.
fn anonymous_record_input(literal: &str) -> SqlError {
    crate::sql::error_position::at_subject(
        sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "input of anonymous composite types is not implemented"
        ),
        literal,
    )
}

/// Converts the unknown literals of a (nested) array constructor to its
/// element type.
fn convert_array_elements<'a>(
    constructor: &'a Expr<'a>,
    element: ColType,
    infer: &dyn Fn(&'a Expr<'a>) -> Option<ColType>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let Expr::Array(items) = constructor else {
        return check_literal_operands_typed(constructor, infer, storage, txid, arena);
    };
    for item in *items {
        match item {
            Expr::Str(literal) => convert_literal(literal, Some(element), arena)?,
            Expr::Array(_) => convert_array_elements(item, element, infer, storage, txid, arena)?,
            item => check_literal_operands_typed(item, infer, storage, txid, arena)?,
        }
    }
    Ok(())
}

/// Converts an unknown-type literal to the builtin type analysis gave it,
/// positioned at the literal when its input fails. Text-like and
/// unresolved targets accept any string.
pub(super) fn convert_literal<'a>(
    literal: &'a str,
    target: Option<ColType>,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let Some(target) = target.filter(|target| super::type_inputs::builtin_input_type(*target))
    else {
        return Ok(());
    };
    super::type_inputs::note_literal_target(literal, target.oid());
    // Catalog references resolve their names through the catalog, which
    // evaluation reaches; text types convert without an input function.
    if target.is_reg_object()
        || matches!(
            target,
            ColType::Regtype | ColType::Text | ColType::Varchar | ColType::Bpchar
        )
        || matches!(target, ColType::Array(element) if element.is_catalog_reference())
    {
        return Ok(());
    }
    // The input function runs on the literal, raising its notices here.
    match crate::sql::eval::with_input_subject(literal, || {
        crate::sql::eval::cast_to(Datum::Text(literal), target, arena)
    }) {
        Ok(_) => Ok(()),
        Err(error) if error.sqlstate == sqlstate::FEATURE_NOT_SUPPORTED => Ok(()),
        Err(error) => Err(crate::sql::error_position::at_subject(error, literal)),
    }
}

/// PostgreSQL has no equality or ordering for `json` — two documents differing
/// only in whitespace or key order are the same value but not the same text, so
/// it declines rather than answer by a rule it does not hold to, and offers
/// canonicalized `jsonb` instead. The `=` operator already declines here; these
/// three sort and deduplicate by the projected encoding and so never consult
/// it, which is why each has to be checked where its keys are known rather than
/// where they are compared. `cid` and `cid[]` have equality but no ordering.
fn check_key_types<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<(), SqlError> {
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } = item {
            check_literal_operands(expression, scope, storage, txid, arena)?;
        }
    }
    for expression in statement
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } => Some(*expression),
            _ => None,
        })
        .chain(statement.where_clause)
        .chain(statement.having)
    {
        subquery::check_subquery_literals(expression, Some(scope), storage, txid, arena)?;
    }
    for expression in statement
        .where_clause
        .into_iter()
        .chain(statement.having)
        .chain(
            statement
                .from
                .iter()
                .flat_map(|from| from.joins.iter().filter_map(|join| join.on)),
        )
    {
        check_literal_operands(expression, scope, storage, txid, arena)?;
    }
    for key in statement.distinct_on {
        check_literal_operands(key, scope, storage, txid, arena)?;
    }
    let mut window_literals = |spec: &'a crate::sql::ast::WindowSpec<'a>| {
        for key in spec
            .partition_by
            .iter()
            .copied()
            .chain(spec.order_by.iter().map(|key| key.expression))
        {
            check_literal_operands(key, scope, storage, txid, arena)?;
        }
        Ok(())
    };
    for spec in statement.windows {
        window_literals(spec)?;
    }
    for expression in select_window_owners(statement) {
        for_each_inline_window(expression, &mut window_literals)?;
    }
    let noncomparable = |e: &Expr<'a>| {
        infer_scope_type(e, scope, storage, txid, arena)
            .ok()
            .and_then(|(oid, _)| ColType::from_oid(oid))
            .filter(|ctype| !ctype.has_default_equality())
    };
    let unordered_cid = |e: &Expr<'a>| {
        infer_scope_type(e, scope, storage, txid, arena)
            .ok()
            .and_then(|(oid, _)| ColType::from_oid(oid))
            .is_some_and(|ctype| ctype.has_default_equality() && !ctype.has_builtin_ordering())
    };
    let distinct_items = statement
        .items
        .iter()
        .filter(|_| statement.distinct && statement.distinct_on.is_empty())
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } => Some(*expression),
            _ => None,
        });
    require_select_routine_execute(statement, scope, arena, storage, txid)?;
    let scope_type = |e: &Expr<'a>| {
        infer_scope_type(e, scope, storage, txid, arena)
            .ok()
            .and_then(|(oid, _)| ColType::from_oid(oid))
    };
    for expression in aggregate_bearing_expressions(statement) {
        check_aggregate_key_types(expression, &scope_type)?;
    }
    let catalog = storage_catalog(storage, arena, txid);
    for key in statement
        .group_by
        .iter()
        .copied()
        .chain(statement.distinct_on.iter().copied())
        .chain(distinct_items)
    {
        if let Some(ctype) = noncomparable(key) {
            return Err(crate::sql::error_position::at_expression(
                sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "could not identify an equality operator for type {}",
                    ctype.name()
                ),
                key,
            ));
        }
        // Grouping and duplicate removal call the key type's `=` function,
        // which PostgreSQL's executor checks for EXECUTE.
        // A key whose type is not known yet reports that when evaluated.
        if super::eval::CatalogAccess::builtin_routine_privileges_present(&catalog)
            && let Ok((oid, _)) = infer_scope_type(key, scope, storage, txid, arena)
        {
            let oid = super::eval::CatalogAccess::domain_base_type(&catalog, oid)
                .map_or(oid, ColType::oid);
            super::eval::require_builtin_operator_types_execute(&catalog, "=", Some(oid), oid)?;
        }
    }
    for order in statement.order_by {
        let target = resolve_order_target(
            order.expression,
            statement.items,
            scope,
            arena,
            storage,
            txid,
            None,
        )?;
        if let Some(ctype) = noncomparable(target) {
            return Err(crate::sql::error_position::at_expression(
                crate::sql::error_position::missing_ordering_operator(&ctype.name()),
                order.expression,
            ));
        }
        if unordered_cid(target) {
            let type_name = if matches!(
                infer_scope_type(target, scope, storage, txid, arena)
                    .ok()
                    .and_then(|(oid, _)| ColType::from_oid(oid)),
                Some(ColType::Array(_))
            ) {
                "cid[]"
            } else {
                "cid"
            };
            return Err(crate::sql::error_position::at_expression(
                crate::sql::error_position::missing_ordering_operator(&type_name),
                order.expression,
            ));
        }
    }
    if statement.distinct {
        for item in statement.items {
            if let SelectItem::Expr { expression, .. } = item
                && let Some(ctype) = noncomparable(expression)
            {
                return Err(crate::sql::error_position::at_expression(
                    sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "could not identify an equality operator for type {}",
                        ctype.name()
                    ),
                    expression,
                ));
            }
        }
    }
    Ok(())
}

/// `coerce_record_to_complex`: a row constructor given as the composite
/// type `slot` converts field by field while the statement is analysed. An
/// unknown literal field runs the field type's input, and the constructor
/// must have exactly the type's fields; both are reported where written.
pub(crate) fn check_row_constructor_fields<'a>(
    argument: &'a Expr<'a>,
    slot: crate::storage::TypeCreation,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let Expr::Call { args, .. } = argument else {
        return Ok(());
    };
    if !argument.is_row_constructor() {
        return Ok(());
    }
    let definition = storage.require_row_type_definition(slot, txid)?;
    let mismatch = |detail: &'static str| -> Result<(), SqlError> {
        let target = super::types::oid::composite_oid(slot);
        let error = sql_err!(
            sqlstate::CANNOT_COERCE,
            "cannot cast type record to {}",
            crate::sql::catalog::format_type_name(storage, txid, target)?.as_str()
        );
        crate::sql::eval::stash_diagnostic(
            Some(crate::sql::eval::DiagnosticText::copy(detail)),
            None,
        );
        Err(crate::sql::error_position::at_expression(error, argument))
    };
    let mut width = 0;
    for (index, field) in definition.active_fields().enumerate() {
        width += 1;
        let Some(value) = args.get(index) else {
            return mismatch("Input has too few columns.");
        };
        if let Expr::Str(text) = value
            && let Some(field_oid) = storage.routine_type_oid(field.ctype, field.user_type, txid)
        {
            crate::sql::catalog::validate_literal_input(storage, txid, text, field_oid, arena)
                .map_err(|error| crate::sql::error_position::at_subject(error, text))?;
        }
    }
    if args.len() > width {
        return mismatch("Input has too many columns.");
    }
    Ok(())
}

/// `SELECT DISTINCT`'s error for an `ORDER BY` key, as written, that is not
/// in the select list.
pub(super) fn distinct_order_key_missing(written: &Expr<'_>) -> SqlError {
    crate::sql::error_position::at_expression(
        sql_err!(
            sqlstate::INVALID_COLUMN_REFERENCE,
            "for SELECT DISTINCT, ORDER BY expressions must appear in select list"
        ),
        written,
    )
}

/// An aggregate's `DISTINCT` arguments and `ORDER BY` keys need their types'
/// default equality and ordering, exactly as a statement's keys do.
fn check_aggregate_key_types<'a>(
    expression: &'a Expr<'a>,
    type_of: &dyn Fn(&Expr<'a>) -> Option<ColType>,
) -> Result<(), SqlError> {
    if let Expr::Call {
        distinct,
        args,
        order_by,
        over: None,
        ..
    } = expression
    {
        for argument in args.iter().filter(|_| *distinct) {
            if let Some(ctype) = type_of(argument).filter(|ctype| !ctype.has_default_equality()) {
                return Err(crate::sql::error_position::at_expression(
                    sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "could not identify an equality operator for type {}",
                        ctype.name()
                    ),
                    argument,
                ));
            }
        }
        for order in *order_by {
            if let Some(ctype) =
                type_of(order.expression).filter(|ctype| !ctype.has_builtin_ordering())
            {
                return Err(crate::sql::error_position::at_expression(
                    crate::sql::error_position::missing_ordering_operator(&ctype.name()),
                    order.expression,
                ));
            }
        }
    }
    walk_children(expression, &mut |child| {
        check_aggregate_key_types(child, type_of)
    })
}

/// The expressions of one query level that can hold aggregate calls.
fn aggregate_bearing_expressions<'a>(
    statement: &'a Select<'a>,
) -> impl Iterator<Item = &'a Expr<'a>> {
    statement
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } => Some(*expression),
            _ => None,
        })
        .chain(statement.having)
        .chain(statement.order_by.iter().map(|order| order.expression))
}

/// `GROUP BY <n>` names the *n*th select-list column, exactly as `ORDER BY <n>`
/// does. Resolved once, against the scope so a star item expands the same way,
/// and the resolved expressions replace the ordinals — so grouping, HAVING,
/// grouping sets and the ungrouped-column check all see what the position
/// stood for rather than the literal integer. A bare integer only; `GROUP BY
/// 1+0` is a constant expression in PostgreSQL too, and errors as one.
fn resolve_group_ordinals<'a>(
    statement: &'a Select<'a>,
    scope: Option<&QueryScope<'a>>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<&'a Select<'a>, SqlError> {
    let scoped_columns = scope.map(|scope| CatalogScopeCols {
        scope,
        outer,
        storage,
        txid,
        arena,
    });
    let empty_columns = super::exec::CatalogCols {
        remote_ctid: false,
        definition: None,
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    let columns: &dyn super::exec::ColTypeResolver = scoped_columns.as_ref().map_or(
        &empty_columns as &dyn super::exec::ColTypeResolver,
        |columns| columns,
    );
    // An aggregate cannot be a grouping key, however it got there — written
    // directly, nested in an expression, or named by a position. Checked after
    // resolution so `GROUP BY 1` naming an aggregate item is caught too.
    let refuse_aggregates = |keys: &[&'a Expr<'a>]| -> Result<(), SqlError> {
        for key in keys {
            let mut nodes = ArenaList::new(arena);
            collect_aggs(key, &mut nodes, storage, txid, columns)?;
            if let Some((_, aggregate)) = nodes.as_slice().first() {
                return Err(crate::sql::error_position::at_expression(
                    sql_err!(
                        sqlstate::GROUPING_ERROR,
                        "aggregate functions are not allowed in GROUP BY"
                    ),
                    aggregate,
                ));
            }
        }
        Ok(())
    };
    // A bare name that no FROM column answers names an output column, as
    // PostgreSQL's findTargetlistEntrySQL92 allows for GROUP BY.
    let output_name = |grouping: &Expr<'_>| match grouping {
        Expr::Column {
            qualifier: None,
            name,
        } => scope.is_none_or(|scope| {
            matches!(scope.find_column(None, name),
                Err(error) if error.sqlstate == sqlstate::UNDEFINED_COLUMN)
                && scope.entry_index(name).is_err()
        }),
        _ => false,
    };
    let has_ordinals = statement
        .group_by
        .iter()
        .any(|grouping| matches!(grouping, Expr::Int(_)) || output_name(grouping));
    let resolved: &[&Expr] = if has_ordinals {
        let resolved = arena
            .alloc_slice_with(statement.group_by.len(), |_| &Expr::Null)
            .map_err(|_| arena_full())?;
        for (slot, grouping) in resolved.iter_mut().zip(statement.group_by) {
            *slot = match grouping {
                Expr::Int(_) => resolve_position_target(
                    grouping,
                    statement.items,
                    scope,
                    arena,
                    storage,
                    txid,
                    "GROUP BY",
                    outer,
                )?,
                _ if output_name(grouping) => {
                    super::exec::resolve_output_name(grouping, statement.items, "GROUP BY")
                        .map_err(|error| {
                            crate::sql::error_position::at_expression(error, grouping)
                        })?
                }
                _ => grouping,
            };
        }
        &*resolved
    } else {
        statement.group_by
    };
    refuse_aggregates(resolved)?;

    // PostgreSQL stores visible expressions and otherwise absent grouping
    // expressions in one target list. Enforce that combined boundary rather
    // than accepting 1,664 hidden keys beside an additional visible result.
    let mut target_entries = 0usize;
    for item in statement.items {
        target_entries += match item {
            SelectItem::Wildcard(_) => scope.map_or(0, QueryScope::star_columns),
            SelectItem::TableWildcard(qualifier) => match scope {
                Some(scope) => scope.qualified_star_columns(qualifier)?,
                None => 0,
            },
            SelectItem::RecordStar(expression) => {
                record_star_width(expression, scope, outer, storage, txid, arena)?
            }
            SelectItem::Expr { .. } => 1,
        };
    }
    for (index, grouping) in resolved.iter().enumerate() {
        let already_visible = statement.items.iter().any(|item| {
            let SelectItem::Expr { expression, .. } = item else {
                return false;
            };
            **expression == **grouping
                || scope.is_some_and(|scope| group::same_scope_column(scope, expression, grouping))
        });
        let already_counted = resolved[..index].iter().any(|previous| {
            **previous == **grouping
                || scope.is_some_and(|scope| group::same_scope_column(scope, previous, grouping))
        });
        if !already_visible && !already_counted {
            target_entries += 1;
        }
        if target_entries > super::parser::MAX_GROUP_TERMS {
            return Err(sql_err!(
                sqlstate::TOO_MANY_COLUMNS,
                "target lists can have at most 1664 entries"
            ));
        }
    }
    if has_ordinals {
        let mut rewritten = *statement;
        rewritten.group_by = resolved;
        Ok(&*arena.alloc(rewritten).map_err(|_| arena_full())?)
    } else {
        Ok(statement)
    }
}

/// ORDER BY `n` refers to the n-th *output* column: select-list stars count
/// one position per expanded column, as in PostgreSQL. A position inside a
/// star synthesizes the column reference; names and expressions delegate to
/// the select-list name-binding rules.
pub(super) fn resolve_order_target<'a>(
    expression: &'a Expr<'a>,
    items: &'a [SelectItem<'a>],
    scope: &QueryScope<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<&'a Expr<'a>, SqlError> {
    resolve_position_target(
        expression,
        items,
        Some(scope),
        arena,
        storage,
        txid,
        "ORDER BY",
        outer,
    )
}

#[derive(Clone, Copy)]
enum SortKeySource {
    Projection(usize),
    EarlierKey(usize),
    Expression,
}

/// A sort key retains the output slot selected by an alias or position.
/// Equal expressions in two output slots can have different volatile values.
#[derive(Clone, Copy)]
pub(super) struct ResolvedSortKey<'a> {
    expression: &'a Expr<'a>,
    source: SortKeySource,
}

enum SortProjection {
    Key,
    Reuse(usize),
    Other,
}

/// A separate output can reuse an identical sort expression. If this
/// output itself was named as a key, its own value must be evaluated.
fn sort_projection(
    expression: &Expr<'_>,
    column: usize,
    keys: &[Option<ResolvedSortKey<'_>>],
) -> SortProjection {
    let mut matched = None;
    for (index, key) in keys.iter().enumerate() {
        let Some(key) = key else { continue };
        if matches!(key.source, SortKeySource::Projection(projected) if projected == column) {
            return SortProjection::Key;
        }
        if matched.is_none() && key.expression == expression {
            matched = Some(index);
        }
    }
    matched.map_or(SortProjection::Other, SortProjection::Reuse)
}

/// Whether a one-column select list computes its value (an expression, not
/// a column read from a stored row), which sizes a datum sort's copy.
pub(super) fn sole_item_computed(items: &[SelectItem<'_>]) -> bool {
    matches!(items.first(), Some(SelectItem::Expr { expression, .. }) if !matches!(expression, Expr::Column { .. }))
}

/// The columns of a projected row of `width` output columns followed by
/// `keys`' values that PostgreSQL's sort holds: the output columns and a
/// junk column for each key that is not one of them or an earlier key
/// (`findTargetlistEntrySQL92`). Writes them to `columns` and returns how
/// many there are.
pub(super) fn postgres_sort_columns(
    width: usize,
    items: &[SelectItem<'_>],
    keys: &[Option<ResolvedSortKey<'_>>],
    columns: &mut [usize; MAX_PROJ],
) -> usize {
    // A column a `*` lists is an output column too.
    let wildcard = items
        .iter()
        .any(|item| matches!(item, SelectItem::Wildcard(_) | SelectItem::TableWildcard(_)));
    let mut count = 0;
    for column in 0..width.min(MAX_PROJ) {
        columns[count] = column;
        count += 1;
    }
    for (index, key) in keys.iter().enumerate() {
        if count == MAX_PROJ {
            break;
        }
        if key.is_some_and(|key| {
            matches!(key.source, SortKeySource::Expression)
                && !(wildcard && matches!(key.expression, Expr::Column { .. }))
        }) {
            columns[count] = width + index;
            count += 1;
        }
    }
    count
}

impl<'a> ResolvedSortKey<'a> {
    pub(super) fn value(
        self,
        projected: &[Datum<'a>],
        earlier: &[Datum<'a>],
        evaluate: impl FnOnce(&'a Expr<'a>) -> Result<Datum<'a>, SqlError>,
    ) -> Result<Datum<'a>, SqlError> {
        match self.source {
            SortKeySource::Projection(index) => Ok(projected[index]),
            SortKeySource::EarlierKey(index) => Ok(earlier[index]),
            SortKeySource::Expression => evaluate(self.expression),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "key resolution reads the enclosing levels' columns explicitly"
)]
pub(super) fn resolve_sort_key<'a>(
    original: &'a Expr<'a>,
    items: &'a [SelectItem<'a>],
    scope: &QueryScope<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
    earlier: &[Option<ResolvedSortKey<'a>>],
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<ResolvedSortKey<'a>, SqlError> {
    resolve_clause_key(
        original, items, scope, arena, storage, txid, earlier, "ORDER BY", outer,
    )
}

/// A `DISTINCT ON` expression, resolved as an `ORDER BY` key.
#[expect(
    clippy::too_many_arguments,
    reason = "key resolution reads the enclosing levels' columns explicitly"
)]
pub(super) fn resolve_distinct_on_key<'a>(
    original: &'a Expr<'a>,
    items: &'a [SelectItem<'a>],
    scope: &QueryScope<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
    earlier: &[Option<ResolvedSortKey<'a>>],
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<ResolvedSortKey<'a>, SqlError> {
    resolve_clause_key(
        original,
        items,
        scope,
        arena,
        storage,
        txid,
        earlier,
        "DISTINCT ON",
        outer,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_clause_key<'a>(
    original: &'a Expr<'a>,
    items: &'a [SelectItem<'a>],
    scope: &QueryScope<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
    earlier: &[Option<ResolvedSortKey<'a>>],
    clause: &str,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<ResolvedSortKey<'a>, SqlError> {
    let expression = resolve_position_target(
        original,
        items,
        Some(scope),
        arena,
        storage,
        txid,
        clause,
        outer,
    )?;
    let source = if let Expr::Int(position) = original {
        // Resolution above checked this against the expanded output width.
        SortKeySource::Projection(*position as usize - 1)
    } else {
        let mut index = 0;
        let mut equal_output = None;
        let mut named_output = None;
        for item in items {
            match item {
                SelectItem::Expr {
                    expression: output,
                    alias,
                } => {
                    if matches!(original, Expr::Column { qualifier: None, name }
                        if *name == alias.unwrap_or(super::exec::derived_name(output)))
                    {
                        named_output = Some(index);
                        break;
                    }
                    if equal_output.is_none() && **output == *expression {
                        equal_output = Some(index);
                    }
                    index += 1;
                }
                SelectItem::Wildcard(_) => index += scope.star_columns(),
                SelectItem::TableWildcard(qualifier) => {
                    index += scope.qualified_star_columns(qualifier)?;
                }
                SelectItem::RecordStar(base) => {
                    index += record_star_width(base, Some(scope), outer, storage, txid, arena)?;
                }
            }
        }
        if let Some(index) = named_output.or(equal_output) {
            SortKeySource::Projection(index)
        } else if let Some(index) = earlier
            .iter()
            .position(|key| key.is_some_and(|key| *key.expression == *expression))
        {
            SortKeySource::EarlierKey(index)
        } else {
            SortKeySource::Expression
        }
    };
    Ok(ResolvedSortKey { expression, source })
}

/// An `ORDER BY` / `GROUP BY` target: a bare integer is a 1-based position in
/// the select list (a star item expanding to its columns), anything else is the
/// expression itself, matched against the select list's aliases.
#[expect(
    clippy::too_many_arguments,
    reason = "key resolution reads the enclosing levels' columns explicitly"
)]
pub(super) fn resolve_position_target<'a>(
    expression: &'a Expr<'a>,
    items: &'a [SelectItem<'a>],
    scope: Option<&QueryScope<'_>>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
    clause: &str,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<&'a Expr<'a>, SqlError> {
    // `findTargetlistEntrySQL92`: any other constant is neither a position
    // nor a useful key.
    if matches!(
        expression,
        Expr::Str(_) | Expr::NumericLit(_) | Expr::Bool(_) | Expr::Null | Expr::BitLit(_)
    ) {
        return Err(crate::sql::error_position::at_expression(
            sql_err!(sqlstate::SYNTAX_ERROR, "non-integer constant in {}", clause),
            expression,
        ));
    }
    let Expr::Int(n) = expression else {
        return super::exec::resolve_order_expr_pub(expression, items);
    };
    let index = *n;
    let position_error = || {
        crate::sql::error_position::at_expression(
            sql_err!(
                sqlstate::INVALID_COLUMN_REFERENCE,
                "{} position {} is not in select list",
                clause,
                index
            ),
            expression,
        )
    };
    if index < 1 {
        return Err(position_error());
    }
    let column_ref = |qualifier: Option<&str>, name: &str| {
        let qualifier = qualifier
            .map(|name| arena.alloc_str(name))
            .transpose()
            .map_err(|_| arena_full())?;
        let name = arena.alloc_str(name).map_err(|_| arena_full())?;
        Ok(&*arena
            .alloc(Expr::Column { qualifier, name })
            .map_err(|_| arena_full())?)
    };
    let mut remaining = index as usize - 1;
    for item in items {
        match item {
            SelectItem::Expr { expression, .. } => {
                if remaining == 0 {
                    return Ok(expression);
                }
                remaining -= 1;
            }
            SelectItem::Wildcard(_) => {
                // A star without a FROM is invalid before any position could
                // resolve into it, so a missing scope reports the position.
                let Some(scope) = scope else {
                    return Err(position_error());
                };
                let width = scope.star_columns();
                if remaining < width {
                    return match scope.star_entry(remaining) {
                        ResolvedColumn::Table(t, c) => {
                            let (qualifier, name) = scope.column_reference_name(t, c);
                            column_ref(Some(qualifier), name)
                        }
                        // The merged column as the star produced it. Its bare
                        // name can be ambiguous with another FROM item's column.
                        entry @ (ResolvedColumn::Merged(_) | ResolvedColumn::TableOid(_)) => {
                            scope.copied_output_expression(entry, arena)
                        }
                    };
                }
                remaining -= width;
            }
            SelectItem::TableWildcard(q) => {
                let Some(scope) = scope else {
                    return Err(position_error());
                };
                let width = scope.qualified_star_columns(q)?;
                if remaining < width {
                    let entry = scope.qualified_star_entry(q, remaining)?;
                    return column_ref(Some(q), scope.output_name(entry));
                }
                remaining -= width;
            }
            // `(t).*` of a whole-row reference is the table's columns, as the
            // grouping expands it.
            SelectItem::RecordStar(
                Expr::WholeRow(q)
                | Expr::Column {
                    qualifier: None,
                    name: q,
                },
            ) if scope.is_some_and(|scope| {
                scope.probe_column(None, q).is_none() && scope.has_entry_named(q)
            }) =>
            {
                let scope = scope.expect("checked above");
                let q: &str = q;
                let width = scope.qualified_star_columns(q)?;
                if remaining < width {
                    let entry = scope.qualified_star_entry(q, remaining)?;
                    return column_ref(Some(q), scope.output_name(entry));
                }
                remaining -= width;
            }
            SelectItem::RecordStar(base) => {
                let width = record_star_width(base, scope, outer, storage, txid, arena)?;
                if remaining < width {
                    let target = remaining;
                    let mut result = None;
                    let mut index = 0usize;
                    let scoped_columns = scope.map(|scope| CatalogScopeCols {
                        scope,
                        outer,
                        storage,
                        txid,
                        arena,
                    });
                    let empty_columns = super::exec::CatalogCols {
                        remote_ctid: false,
                        definition: None,
                        alias: None,
                        output_aliases: &[],
                        storage,
                        txid,
                        arena,
                    };
                    let columns: &dyn super::exec::ColTypeResolver =
                        scoped_columns.as_ref().map_or(
                            &empty_columns as &dyn super::exec::ColTypeResolver,
                            |columns| columns,
                        );
                    super::exec::record_shape_metadata(base, columns, |name, _| {
                        if result.is_none() && index == target {
                            result =
                                Some(arena.alloc_str(name).map_err(|_| arena_full()).and_then(
                                    |field| {
                                        arena
                                            .alloc(Expr::Field { base, field })
                                            .map(|expression| &*expression)
                                            .map_err(|_| arena_full())
                                    },
                                ));
                        }
                        index += 1;
                    })?;
                    return result.unwrap_or_else(|| Err(position_error()));
                }
                remaining -= width;
            }
        }
    }
    Err(position_error())
}

/// The type of a USING/NATURAL-merged column: PostgreSQL's
/// `select_common_type` of the left side's type, then the right one's
/// (`buildMergedJoinVar`). Of two string types that convert implicitly
/// both ways the left one stays (`varchar` with `text` is `varchar`,
/// `text` with `varchar` is `text`). `None` means the pair has no `=`
/// operator: an error, as in PostgreSQL.
fn using_common_type(
    storage: &Storage,
    txid: u32,
    left: ColType,
    right: ColType,
) -> Option<ColType> {
    if left == right {
        return Some(left);
    }
    // A row from a function returning `record` takes the composite type.
    if let (ColType::Composite(slot), ColType::Record)
    | (ColType::Record, ColType::Composite(slot)) = (left, right)
    {
        return Some(ColType::Composite(slot));
    }
    let common = storage
        .select_common_type(&[left.oid(), right.oid()], txid)
        .ok()?;
    if common == left.oid() {
        Some(left)
    } else if common == right.oid() {
        Some(right)
    } else {
        ColType::from_oid(common)
    }
}

/// PostgreSQL's error for a trigger function read as a `FROM` source.
pub(super) fn trigger_function_source_error(
    storage: &Storage,
    slot: usize,
    written: &str,
    txid: u32,
) -> Option<SqlError> {
    let routine = storage.routine_for(slot, txid);
    let type_name = match routine.kind {
        crate::storage::RoutineKind::Trigger => "trigger",
        crate::storage::RoutineKind::EventTrigger => "event_trigger",
        _ => return None,
    };
    Some(crate::sql::error_position::at_subject(
        sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "function \"{}\" in FROM has unsupported return type {}",
            routine.name_for(txid).as_str(),
            type_name
        ),
        written,
    ))
}

/// A trigger or event trigger function runs only from its trigger; a call
/// fails as PostgreSQL's PL/pgSQL compiler fails it.
fn reject_trigger_function_call(storage: &Storage, oid: i32, txid: u32) -> Result<(), SqlError> {
    let Some(slot) = storage.routine_slot_by_oid(oid, txid) else {
        return Ok(());
    };
    let routine = storage.routine_for(slot, txid);
    if !matches!(
        routine.kind,
        crate::storage::RoutineKind::Trigger | crate::storage::RoutineKind::EventTrigger
    ) {
        return Ok(());
    }
    let name = routine.name_for(txid);
    let frame = crate::sql::error_context::PlpgsqlCompilationFrame {
        name: name.as_str(),
    };
    crate::sql::error_context::within(&frame, || {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "trigger functions can only be called as triggers"
        ))
    })
}

/// Rejects pseudo-type view outputs after the query-descriptor boundary.
pub fn validate_view_columns(columns: &[ColDesc<'_>]) -> Result<(), SqlError> {
    for column in columns {
        if let Some(type_name) =
            ColType::from_oid(column.type_oid).and_then(ColType::rejected_column_pseudo_type)
        {
            return Err(sql_err!(
                sqlstate::INVALID_TABLE_DEFINITION,
                "column \"{}\" has pseudo-type {}",
                column.name,
                type_name
            ));
        }
        if matches!(
            column.collation_derivation,
            super::types::CollationDerivation::Indeterminate
        ) {
            let error = sql_err!(
                sqlstate::INDETERMINATE_COLLATION,
                "could not determine which collation to use for view column \"{}\"",
                column.name
            );
            super::eval::stash_diagnostic(
                None,
                Some(crate::sql::eval::DiagnosticText::copy(
                    "Use the COLLATE clause to set the collation explicitly.",
                )),
            );
            return Err(error);
        }
    }
    Ok(())
}

/// Resolves a query's output columns (name / type OID / typmod) without running
/// it — for CREATE VIEW validation and for building a CREATE TABLE AS backing
/// table. Returns the column count written into `out`.
pub(crate) fn describe_query<'a>(
    sql: &'a str,
    variables: &'a [super::parser::NamedParameter<'a>],
    storage: &'a Storage,
    txid: u32,
    arena: &'a Arena,
    out: &mut [ColDesc<'a>],
) -> Result<usize, SqlError> {
    let (sel, _) = super::parser::parse_query_with_parameters(sql, variables, arena)?;
    let sel = expand_outer_query_stars(sel, storage, txid, arena)?;
    let sel = expand_ctes(sel, storage, txid, arena)?;
    describe_select(
        sel,
        storage,
        txid,
        arena,
        out,
        crate::sql::exec::DescriptionTarget::Sql,
        None,
    )
}

/// Resolves a stored view body's output under the creator's captured search
/// path, rather than the session path of the client inspecting the view.
pub(crate) fn describe_query_under<'a>(
    sql: &'a str,
    storage: &'a Storage,
    txid: u32,
    path: crate::storage::PathContext,
    inputs: &'a [super::type_inputs::Binding<'a>],
    arena: &'a Arena,
    out: &mut [ColDesc<'a>],
) -> Result<usize, SqlError> {
    let select = super::parser::parse_query_with_type_inputs(sql, inputs, arena, |parser| {
        super::type_inputs::validate_restored(parser, storage, txid)
    })?;
    let select = expand_outer_query_stars(select, storage, txid, arena)?;
    let select = expand_ctes_under(select, storage, txid, path, arena)?;
    let count = describe_select(
        select,
        storage,
        txid,
        arena,
        out,
        crate::sql::exec::DescriptionTarget::Sql,
        None,
    )?;
    analyse_select(select, storage, txid, arena, None)?;
    Ok(count)
}

#[expect(
    clippy::too_many_arguments,
    reason = "stored query metadata uses its captured source, path, and dependencies"
)]
pub(crate) fn describe_stored_query<'a>(
    sql: &'a str,
    input_source: &str,
    storage: &'a Storage,
    txid: u32,
    path: crate::storage::PathContext,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    arena: &'a Arena,
    out: &mut [ColDesc<'a>],
) -> Result<usize, SqlError> {
    let select = parse_stored_query(sql, input_source, storage, txid, dependencies, arena)?;
    let select = expand_stored_query(select, storage, txid, path, dependencies, arena)?;
    describe_select(
        select,
        storage,
        txid,
        arena,
        out,
        crate::sql::exec::DescriptionTarget::Sql,
        None,
    )
}

pub(crate) fn describe_select<'a, 'o>(
    sel: &'a crate::sql::ast::Select<'a>,
    storage: &'a Storage,
    txid: u32,
    arena: &'a Arena,
    out: &mut [ColDesc<'a>],
    description_target: crate::sql::exec::DescriptionTarget,
    outer: Option<&dyn ColumnLookup<'o>>,
) -> Result<usize, SqlError>
where
    'a: 'o,
{
    let sel = if outer.is_some() || !sel.with.is_empty() {
        // A nested `WITH` query reads the names around the statement by type.
        let types = outer.map(scope::OuterColumnTypes);
        cte::expand_ctes_in(
            sel,
            storage,
            txid,
            types.as_ref().map(|types| types as &dyn ColumnLookup<'a>),
            arena,
        )?
    } else {
        sel
    };
    // Set operations unify every branch before exposing SQL or wire types.
    if let Some(body) = sel.set_body {
        return setops::describe_set_body(
            storage,
            body,
            txid,
            out,
            arena,
            None,
            description_target,
            outer,
        );
    }
    if let Some(outer) = outer {
        let scope = sel
            .from
            .as_ref()
            .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, Some(outer)))
            .transpose()?;
        return describe_contextual_items(
            sel.items,
            scope.as_ref(),
            outer,
            storage,
            txid,
            arena,
            out,
            description_target,
        );
    }
    match &sel.from {
        Some(from) => {
            let scope = QueryScope::resolve_schema(storage, from, txid, arena, None)?;
            // `transformFromClause` analyses join conditions before the
            // output list.
            let catalog = CatalogScopeCols {
                scope: &scope,
                outer: None,
                storage,
                txid,
                arena,
            };
            for condition in from.joins.iter().filter_map(|join| join.on) {
                super::exec::infer_type_res(condition, &catalog)?;
            }
            validate_static_grouping(sel, &scope, None, storage, txid, arena)?;
            describe_select_items(
                sel.items,
                Some(&scope),
                storage,
                txid,
                arena,
                out,
                description_target,
            )
        }
        None => describe_select_items(
            sel.items,
            None,
            storage,
            txid,
            arena,
            out,
            description_target,
        ),
    }
}

/// PostgreSQL checks a grouped query's ungrouped columns while analyzing it,
/// so a statement that only describes the query (`CREATE VIEW`, `PREPARE`)
/// fails as running it would.
pub(crate) fn validate_static_grouping<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    outer: Option<&dyn ColumnLookup<'_>>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let columns = subquery::SubqueryColumns {
        scope: Some(scope),
        outer,
        catalog: super::exec::CatalogCols {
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
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
            collect_aggs(expression, &mut agg_nodes, storage, txid, &columns)?;
        }
    }
    if let Some(having) = statement.having {
        collect_aggs(having, &mut agg_nodes, storage, txid, &columns)?;
    }
    if statement.group_by.is_empty()
        && statement.grouping_sets.is_empty()
        && statement.having.is_none()
        && agg_nodes.as_slice().is_empty()
    {
        return Ok(());
    }
    let statement = resolve_group_ordinals(statement, Some(scope), arena, storage, txid, None)?;
    group::validate_grouped_columns(statement, scope, agg_nodes.as_slice(), storage, txid, arena)
}

#[expect(
    clippy::too_many_arguments,
    reason = "procedural output uses the execution scope and explicit type boundary"
)]
fn describe_contextual_items<'a, 'o>(
    items: &[SelectItem<'a>],
    scope: Option<&QueryScope<'a>>,
    outer: &dyn ColumnLookup<'o>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    out: &mut [ColDesc<'a>],
    description_target: crate::sql::exec::DescriptionTarget,
) -> Result<usize, SqlError>
where
    'a: 'o,
{
    use crate::sql::exec::ColTypeResolver;
    let columns = subquery::SubqueryColumns {
        scope,
        outer: Some(outer),
        catalog: super::exec::CatalogCols {
            remote_ctid: false,
            definition: None,
            alias: None,
            output_aliases: &[],
            storage,
            txid,
            arena,
        },
    };
    let schema = scope.map(ScopeSchema);
    let empty = super::eval::NoColumns;
    let row = Chained {
        inner: schema
            .as_ref()
            .map_or(&empty as &dyn ColumnLookup<'o>, |schema| schema),
        outer: Some(outer),
    };
    let catalog = storage_catalog(storage, arena, txid);
    let mut count = 0;
    for item in items {
        if matches!(item, SelectItem::Wildcard(_) | SelectItem::TableWildcard(_)) {
            let scope = scope.ok_or_else(|| {
                sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "SELECT * with no tables specified is not valid"
                )
            })?;
            count += describe_scope_items(
                core::slice::from_ref(item),
                scope,
                None,
                storage,
                txid,
                arena,
                &mut out[count..],
                super::exec::DescriptionTarget::Sql,
            )?;
            continue;
        }
        let mut push = |name: &str, metadata: super::exec::StaticTypeMeta| {
            if count == out.len() {
                return Err(sql_err!(
                    sqlstate::TOO_MANY_COLUMNS,
                    "target lists can have at most 1664 entries"
                ));
            }
            out[count] = ColDesc::new(
                arena.alloc_str(name).map_err(|_| arena_full())?,
                metadata.type_oid,
                metadata.ctype.typlen(),
            )
            .with_type_mod(metadata.type_mod)
            .with_collation(metadata.collation);
            count += 1;
            Ok(())
        };
        match item {
            SelectItem::RecordStar(base) => {
                super::exec::check_row_field_types(base, &columns)?;
                let mut error = None;
                super::exec::record_shape_metadata(base, &columns, |name, metadata| {
                    if error.is_none() {
                        error = push(name, metadata).err();
                    }
                })?
                .ok_or_else(|| super::exec::could_not_identify("*"))?;
                if let Some(error) = error {
                    return Err(error);
                }
            }
            SelectItem::Expr { expression, alias } => {
                let type_oid = super::exec::infer_routine_argument_oid(expression, &columns)?;
                let type_oid = if type_oid == super::types::oid::UNKNOWN {
                    super::types::oid::TEXT
                } else {
                    type_oid
                };
                let ctype = super::eval::constructor_type_from_oid(type_oid, &|oid| {
                    columns.domain_base_type(oid)
                })
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "output column's declared type is unavailable"
                    )
                })?;
                let metadata = match expression {
                    Expr::Column { qualifier, name } => columns.column_meta(*qualifier, name),
                    Expr::Field { base, field } => {
                        Some(super::exec::record_field_metadata(base, field, &columns)?)
                    }
                    _ => super::exec::routine_result_metadata(expression, &columns),
                };
                let type_mod = match expression {
                    Expr::Cast { type_mod, .. } | Expr::BoundLiteral { type_mod, .. } => *type_mod,
                    _ => metadata.map_or(-1, |metadata| metadata.type_mod),
                };
                let collation =
                    super::eval::described_expression_collation(expression, &row, Some(&catalog))?;
                push(
                    alias.unwrap_or(super::exec::derived_name(expression)),
                    super::exec::StaticTypeMeta {
                        ctype,
                        type_oid,
                        type_mod,
                        collation: collation.0,
                    },
                )?;
                out[count - 1].collation_derivation = collation.1;
            }
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => {
                unreachable!("wildcards were described")
            }
        }
    }
    description_target.finish(&mut out[..count], Some(storage), txid)?;
    Ok(count)
}

/// Classifies the selected routine without evaluating any of its inputs.
pub(super) fn selected_aggregate_call(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
    columns: &dyn super::exec::ColTypeResolver,
) -> Result<bool, SqlError> {
    Ok(aggregate_routine(expression, storage, txid, columns)?.is_some())
}

/// The routine an aggregate call runs, as the call's resolution selects it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AggregateRoutine {
    /// An aggregate the SQL grammar spells (`xmlagg`), with no catalog call.
    Syntax,
    Builtin(i32),
    Stored(usize),
}

/// The aggregate `expression` calls, or `None` when it is not an aggregate
/// call.
pub(crate) fn aggregate_routine(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
    columns: &dyn super::exec::ColTypeResolver,
) -> Result<Option<AggregateRoutine>, SqlError> {
    use crate::storage::{RoutineCallKind, RoutineCallSelection, RoutineKind};
    let Expr::Call {
        name,
        bound_oid,
        args,
        argument_names,
        variadic,
        order_by,
        star,
        distinct,
        filter,
        over,
        source_position,
        ..
    } = expression
    else {
        return Ok(None);
    };
    // Analysis reports a call used against its kind at the call.
    let at_call = |error| crate::sql::error_position::at_source_position(error, *source_position);
    if super::eval::is_sql_syntax_call(expression) {
        return Ok(expression
            .is_aggregate()
            .then_some(AggregateRoutine::Syntax));
    }
    let mut argument_oids = [0; crate::storage::MAX_ROUTINE_ARGUMENTS];
    if args.len() > argument_oids.len() {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "routine input count exceeds MAX_ROUTINE_ARGUMENTS ({})",
            argument_oids.len()
        ));
    }
    for (index, argument) in args.iter().enumerate() {
        argument_oids[index] = super::exec::infer_routine_argument_oid(argument, columns)?;
    }
    let mut diagnostic_count = args.len();
    let mut selected = if let Some(oid) = bound_oid {
        storage.routine_slot_by_oid(*oid, txid).map_or_else(
            || {
                super::catalog::builtin_callable_by_oid(*oid).map_or(
                    RoutineCallSelection::Absent,
                    |signature| RoutineCallSelection::Builtin {
                        oid: *oid,
                        schema: signature.schema,
                    },
                )
            },
            RoutineCallSelection::Stored,
        )
    } else {
        storage.select_routine_call(
            name,
            argument_names,
            &argument_oids[..args.len()],
            *variadic,
            txid,
            RoutineCallKind::Function,
        )
    };
    // Ordered-set aggregates declare their WITHIN GROUP inputs as arguments.
    // Ordinary aggregate ORDER BY keys are not additional function arguments.
    if selected == RoutineCallSelection::Absent
        && !order_by.is_empty()
        && bound_oid.is_none()
        && argument_names.is_empty()
    {
        let count = args
            .len()
            .checked_add(order_by.len())
            .filter(|count| *count <= argument_oids.len())
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "routine input count exceeds MAX_ROUTINE_ARGUMENTS ({})",
                    argument_oids.len()
                )
            })?;
        for (index, order) in order_by.iter().enumerate() {
            argument_oids[args.len() + index] =
                super::exec::infer_routine_argument_oid(order.expression, columns)?;
        }
        selected = storage.select_routine_call(
            name,
            &[],
            &argument_oids[..count],
            *variadic,
            txid,
            RoutineCallKind::Function,
        );
        diagnostic_count = count;
    }
    let aggregate = match selected {
        RoutineCallSelection::Stored(slot) => {
            let kind = storage.routine_for(slot, txid).kind;
            if over.is_some() && !matches!(kind, RoutineKind::Aggregate(_)) {
                return Err(at_call(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "OVER specified, but {} is not a window function nor an aggregate function",
                    name
                )));
            }
            match kind {
                RoutineKind::Aggregate(_) => Ok(Some(AggregateRoutine::Stored(slot))),
                RoutineKind::Procedure => Err(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "{} is a procedure",
                    name
                )),
                _ => Ok(None),
            }
        }
        RoutineCallSelection::Builtin { oid, .. } => {
            let signature = super::catalog::builtin_callable_by_oid(oid).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "selected builtin declaration is unavailable"
                )
            })?;
            if over.is_some() && !matches!(signature.kind, b'a' | b'w') {
                return Err(at_call(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "OVER specified, but {} is not a window function nor an aggregate function",
                    name
                )));
            }
            if over.is_none() && signature.kind == b'w' {
                return Err(at_call(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "window function {} requires an OVER clause",
                    name
                )));
            }
            Ok((signature.kind == b'a').then_some(AggregateRoutine::Builtin(oid)))
        }
        RoutineCallSelection::Ambiguous => Err(super::exec::function_lookup_error(
            name,
            &argument_oids[..diagnostic_count],
            argument_names,
            super::exec::FunctionLookupFailure::Ambiguous,
            columns,
        )),
        RoutineCallSelection::WrongKind { .. } => Err(sql_err!(
            sqlstate::WRONG_OBJECT_TYPE,
            "{} is a procedure",
            name
        )),
        RoutineCallSelection::Absent => {
            if bound_oid.is_some()
                || super::catalog::builtin_callable_schema(name.rsplit('.').next().unwrap_or(name))
                    .is_some()
            {
                return Err(super::exec::function_lookup_error(
                    name,
                    &argument_oids[..diagnostic_count],
                    argument_names,
                    super::exec::FunctionLookupFailure::Missing,
                    columns,
                ));
            }
            Ok(None)
        }
    }?;
    if aggregate.is_none()
        && over.is_none()
        && (*star || *distinct || !order_by.is_empty() || filter.is_some())
    {
        let decoration = if *distinct {
            "DISTINCT"
        } else if !order_by.is_empty() {
            "ORDER BY"
        } else if filter.is_some() {
            "FILTER"
        } else {
            "*"
        };
        return Err(at_call(sql_err!(
            sqlstate::WRONG_OBJECT_TYPE,
            "{} specified, but {} is not an aggregate function",
            decoration,
            name
        )));
    }
    Ok(aggregate)
}

/// Walks an expression tree collecting aggregate call nodes. A windowed call
/// (`sum(x) OVER (...)`) is not one: it is a window function, and counting it
/// here would send the query down the grouped executor instead of the window
/// one — so its arguments are walked into like any other expression.
pub(super) fn collect_aggs<'a>(
    expression: &'a Expr<'a>,
    out: &mut ArenaList<'a, (*const Expr<'a>, &'a Expr<'a>)>,
    storage: &Storage,
    txid: u32,
    columns: &dyn super::exec::ColTypeResolver,
) -> Result<(), SqlError> {
    if matches!(expression, Expr::Call { over: None, .. })
        && selected_aggregate_call(expression, storage, txid, columns)?
    {
        if out
            .as_slice()
            .iter()
            .any(|(p, _)| core::ptr::eq(*p, expression))
        {
            return Ok(());
        }
        out.push((expression as *const _, expression))
            .map_err(|_| arena_full())?;
        return Ok(()); // aggregate arguments evaluate per input row
    }
    if is_sublink(expression) {
        push_owned_outer_aggregates(expression, out)?;
    }
    walk_children(expression, &mut |child| {
        collect_aggs(child, out, storage, txid, columns)
    })
}

fn is_sublink(expression: &Expr<'_>) -> bool {
    matches!(
        expression,
        Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::ArraySubquery(_)
            | Expr::RowSubquery { .. }
            | Expr::InSubquery { .. }
            | Expr::QuantifiedSubquery { .. }
    )
}

/// Adds the aggregates that `expression`'s nested queries read from this
/// query (see `aggregate_levels`), once each.
fn push_owned_outer_aggregates<'a>(
    expression: &'a Expr<'a>,
    out: &mut ArenaList<'a, (*const Expr<'a>, &'a Expr<'a>)>,
) -> Result<(), SqlError> {
    aggregate_levels::visit_owned_outer_aggregates(expression, &mut |call| {
        if !out.as_slice().iter().any(|(p, _)| core::ptr::eq(*p, call)) {
            out.push((call as *const _, call))
                .map_err(|_| arena_full())?;
        }
        Ok(())
    })
}

/// Collects window-function call nodes (a `Call` with an `OVER` clause).
pub(super) fn collect_windows<'a>(
    expression: &'a Expr<'a>,
    out: &mut ArenaList<'a, &'a Expr<'a>>,
    storage: &Storage,
    txid: u32,
    columns: &dyn super::exec::ColTypeResolver,
) -> Result<(), SqlError> {
    if let Expr::Call {
        over: Some(_),
        distinct,
        order_by,
        filter,
        ..
    } = expression
    {
        // PostgreSQL rejects these call decorations on window functions in
        // parse analysis; accepting them would silently compute a different
        // query.
        if *distinct {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "DISTINCT is not implemented for window functions"
            ));
        }
        if !order_by.is_empty() {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "aggregate ORDER BY is not implemented for window functions"
            ));
        }
        let aggregate = selected_aggregate_call(expression, storage, txid, columns)?;
        if filter.is_some() && !aggregate {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "FILTER is not implemented for non-aggregate window functions"
            ));
        }
        if out.as_slice().iter().any(|e| core::ptr::eq(*e, expression)) {
            return Ok(());
        }
        out.push(expression).map_err(|_| arena_full())?;
        // The arguments and PARTITION/ORDER expressions evaluate per input row;
        // a window function nested inside another is not supported and would be
        // found by the analysis pass, not here.
        return Ok(());
    }
    walk_children(expression, &mut |child| {
        collect_windows(child, out, storage, txid, columns)
    })
}

/// Builds a `JoinRow` view over one flat materialized row (all scope columns
/// concatenated, table by table).
fn window_row<'r, 'a>(
    scope: &'r QueryScope<'a>,
    flat: &'r [Datum<'a>],
    offs: &'r [usize],
    arena: &'a Arena,
) -> JoinRow<'r, 'a, 'a> {
    JoinRow {
        scope,
        values: scan::JoinRowValues::Flat {
            values: flat,
            offsets: offs,
            present: &[],
        },
        rowids: &[],
        visible: scope.n,
        arena,
    }
}

/// Collects aggregate-call nodes for a grouped window query: aggregates
/// outside window functions plus those inside window arguments and keys
/// (`sum(sum(v)) OVER (...)`: the inner sum aggregates per group).
fn collect_grouped_aggs<'a>(
    e: &'a Expr<'a>,
    out: &mut ArenaList<'a, (*const Expr<'a>, &'a Expr<'a>)>,
    storage: &Storage,
    txid: u32,
    columns: &dyn super::exec::ColTypeResolver,
) -> Result<(), SqlError> {
    if let Expr::Call {
        over: Some(spec),
        args,
        filter,
        ..
    } = e
    {
        for a in *args {
            collect_grouped_aggs(a, out, storage, txid, columns)?;
        }
        for pk in spec.partition_by {
            collect_grouped_aggs(pk, out, storage, txid, columns)?;
        }
        for o in spec.order_by {
            collect_grouped_aggs(o.expression, out, storage, txid, columns)?;
        }
        if let Some(frame) = &spec.frame {
            for bound in [&frame.start, &frame.end] {
                if let FrameBound::Preceding(x) | FrameBound::Following(x) = bound {
                    collect_grouped_aggs(x, out, storage, txid, columns)?;
                }
            }
        }
        if let Some(f) = filter {
            collect_grouped_aggs(f, out, storage, txid, columns)?;
        }
        return Ok(());
    }
    if selected_aggregate_call(e, storage, txid, columns)? {
        return collect_aggs(e, out, storage, txid, columns);
    }
    // GROUPING() reads the current grouping-set mask, so it must evaluate in
    // the inner grouped select, like an aggregate.
    if let Expr::Call {
        name: "grouping",
        kind: super::ast::CallKind::SqlSyntax,
        over: None,
        ..
    } = e
    {
        if out.as_slice().iter().any(|(p, _)| core::ptr::eq(*p, e)) {
            return Ok(());
        }
        out.push((e as *const _, e)).map_err(|_| arena_full())?;
        return Ok(());
    }
    if is_sublink(e) {
        // A subquery reading an aggregate this query owns runs once per group
        // in the grouped derived table, where that aggregate has its value;
        // the window layer reads its result like an aggregate's.
        let mut owns = false;
        aggregate_levels::visit_owned_outer_aggregates(e, &mut |_| {
            owns = true;
            Ok(())
        })?;
        if owns {
            if !out.as_slice().iter().any(|(p, _)| core::ptr::eq(*p, e)) {
                out.push((e as *const _, e)).map_err(|_| arena_full())?;
            }
            return Ok(());
        }
    }
    walk_children(e, &mut |child| {
        collect_grouped_aggs(child, out, storage, txid, columns)
    })
}

/// Adds the subqueries of a grouped window query's output to `out` after its
/// aggregates: each runs once per group in the grouped derived table, where
/// its references to this query's grouping keys resolve and an ungrouped one
/// fails as in a grouped query without windows. A subquery inside an
/// aggregate's arguments runs per input row and stays there; one whose
/// operand holds a window function stays in the window layer.
pub(super) fn collect_grouped_sublinks<'a>(
    e: &'a Expr<'a>,
    out: &mut ArenaList<'a, (*const Expr<'a>, &'a Expr<'a>)>,
) -> Result<(), SqlError> {
    if out.as_slice().iter().any(|(p, _)| core::ptr::eq(*p, e)) {
        return Ok(());
    }
    if is_sublink(e) && !expr_has_window(e) {
        return out.push((e as *const _, e)).map_err(|_| arena_full());
    }
    if let Expr::Call {
        over: Some(spec),
        args,
        filter,
        ..
    } = e
    {
        for argument in args
            .iter()
            .copied()
            .chain(spec.partition_by.iter().copied())
        {
            collect_grouped_sublinks(argument, out)?;
        }
        for key in spec.order_by {
            collect_grouped_sublinks(key.expression, out)?;
        }
        if let Some(frame) = &spec.frame {
            for bound in [&frame.start, &frame.end] {
                if let FrameBound::Preceding(x) | FrameBound::Following(x) = bound {
                    collect_grouped_sublinks(x, out)?;
                }
            }
        }
        if let Some(filter) = filter {
            collect_grouped_sublinks(filter, out)?;
        }
        return Ok(());
    }
    if e.is_aggregate_use() {
        return Ok(());
    }
    walk_children(e, &mut |child| collect_grouped_sublinks(child, out))
}

/// Context for [`rewrite_grouped_expr`]: the inner derived table's exposed
/// columns for each grouping key and aggregate.
struct GroupedRewrite<'a, 's> {
    group_by: &'a [&'a Expr<'a>],
    group_names: &'a [&'a str],
    aggs: &'a [(*const Expr<'a>, &'a Expr<'a>)],
    agg_names: &'a [&'a str],
    /// The source scope, to distinguish an unknown column (42703) from a
    /// known-but-ungrouped one (42803), as PostgreSQL.
    scope: Option<&'s QueryScope<'a>>,
}

/// The alias of a grouped window query's grouped derived table.
pub(super) const GROUPED_WINDOW_SOURCE: &str = "?grouped";

/// Rewrites an outer-select expression of a grouped window query: aggregate
/// nodes and grouping-key expressions become references to the inner derived
/// table's columns; window calls keep their shape with rewritten insides. A
/// leftover bare column is the PostgreSQL grouping error (42803).
fn rewrite_grouped_expr<'a>(
    e: &'a Expr<'a>,
    context: &GroupedRewrite<'a, '_>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    if let Some(i) = context.aggs.iter().position(|(p, _)| core::ptr::eq(*p, e)) {
        return Ok(&*arena
            .alloc(Expr::Column {
                qualifier: None,
                name: context.agg_names[i],
            })
            .map_err(|_| arena_full())?);
    }
    if let Some(i) = context.group_by.iter().position(|g| **g == *e) {
        return Ok(&*arena
            .alloc(Expr::Column {
                qualifier: None,
                name: context.group_names[i],
            })
            .map_err(|_| arena_full())?);
    }
    let rewrite = |x: &'a Expr<'a>| rewrite_grouped_expr(x, context, arena);
    let alloc = |x: Expr<'a>| -> Result<&'a Expr<'a>, SqlError> {
        Ok(&*arena.alloc(x).map_err(|_| arena_full())?)
    };
    match e {
        Expr::WholeRow(t) => Err(sql_err!(
            sqlstate::GROUPING_ERROR,
            "column \"{}.*\" must appear in the GROUP BY clause or be used in an aggregate function",
            t
        )),
        Expr::SchemaColumn { table, name, .. } => Err(sql_err!(
            sqlstate::GROUPING_ERROR,
            "column \"{}.{}\" must appear in the GROUP BY clause or be used in an aggregate function",
            table,
            name
        )),
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::NumericLit(_)
        | Expr::Str(_)
        | Expr::BoundLiteral { .. }
        | Expr::BitLit(_)
        | Expr::Param(_)
        | Expr::OuterAggregate { .. }
        | Expr::DefaultMarker
        // Subqueries evaluate through their own hooks, not the group.
        | Expr::Subquery(_)
        | Expr::RowSubquery { .. }
        | Expr::Exists(_)
        | Expr::ArraySubquery(_) => Ok(e),
        Expr::RoutineParam {
            qualifier, name, ..
        } => {
            if context
                .scope
                .is_some_and(|scope| scope.find_column(*qualifier, name).is_ok())
            {
                return Err(sql_err!(
                    sqlstate::GROUPING_ERROR,
                    "column \"{}{}{}\" must appear in the GROUP BY clause or be used in an aggregate function",
                    qualifier.unwrap_or(""),
                    if qualifier.is_some() { "." } else { "" },
                    name
                ));
            }
            Ok(e)
        }
        Expr::Column { qualifier, name } => {
            // A name outside the query's sources is an outer reference, such as
            // a PL/pgSQL variable, and stays constant in every group; evaluation
            // reports it if nothing defines it. A known one is ungrouped.
            match context.scope {
                Some(scope) if scope.find_column(*qualifier, name).is_err() => Ok(e),
                Some(scope) => Err(group::ungrouped_error(e, scope)),
                None => Err(sql_err!(
                    sqlstate::GROUPING_ERROR,
                    "column \"{}{}{}\" must appear in the GROUP BY clause or be used in an aggregate function",
                    qualifier.unwrap_or(""),
                    if qualifier.is_some() { "." } else { "" },
                    name
                )),
            }
        }
        Expr::Unary { operator, operand , .. } => {
            alloc(Expr::Unary {source_position: e.source_position(),  operator: *operator, operand: rewrite(operand)? })
        }
        Expr::Binary { operator, left, right , .. } => alloc(Expr::Binary {source_position: e.source_position(),
            operator: *operator,
            left: rewrite(left)?,
            right: rewrite(right)?,
        }),
        Expr::Cast { operand, type_name, type_mod, binding, context, .. } => alloc(Expr::Cast {source_position: e.source_position(),
            operand: rewrite(operand)?,
            type_name,
            type_mod: *type_mod,
            binding: *binding,
            context: *context,
        }),
        Expr::BoundDefault { expression, type_oid } => alloc(Expr::BoundDefault {
            expression: rewrite(expression)?,
            type_oid: *type_oid,
        }),
        Expr::Collate { source_position, operand, collation } => alloc(Expr::Collate {
            source_position: *source_position,
            operand: rewrite(operand)?,
            collation: *collation,
        }),
        Expr::IsNull { operand, negated } => {
            alloc(Expr::IsNull { operand: rewrite(operand)?, negated: *negated })
        }
        Expr::InList { source_position, operand, list, negated } => {
            let mut items = ArenaList::new(arena);
            for x in list.iter() {
                items.push(rewrite(x)?).map_err(|_| arena_full())?;
            }
            alloc(Expr::InList {
                source_position: *source_position,
                operand: rewrite(operand)?,
                list: items.as_slice(),
                negated: *negated,
            })
        }
        Expr::Like { source_position, operand, pattern, negated, case_insensitive, escape } => alloc(Expr::Like {
            source_position: *source_position,
            operand: rewrite(operand)?,
            pattern: rewrite(pattern)?,
            negated: *negated,
            case_insensitive: *case_insensitive,
            escape: match escape {
                Some(e) => Some(rewrite(e)?),
                None => None,
            },
        }),
        Expr::Match { source_position, operand, pattern, negated, case_insensitive } => alloc(Expr::Match {
            source_position: *source_position,
            operand: rewrite(operand)?,
            pattern: rewrite(pattern)?,
            negated: *negated,
            case_insensitive: *case_insensitive,
        }),
        Expr::Case { operand, whens, otherwise, origin } => {
            let operand = match operand {
                Some(o) => Some(rewrite(o)?),
                None => None,
            };
            let mut pairs = ArenaList::new(arena);
            for (c, r) in whens.iter() {
                pairs
                    .push((rewrite(c)?, rewrite(r)?))
                    .map_err(|_| arena_full())?;
            }
            let whens = pairs.as_slice();
            let otherwise = match otherwise {
                Some(o) => Some(rewrite(o)?),
                None => None,
            };
            alloc(Expr::Case { operand, whens, otherwise, origin: *origin })
        }
        Expr::Call {
            name,
            bound_oid,
            args,
            argument_names,
            variadic,
            star,
            distinct,
            order_by,
            over,
            filter,
            bound_strict,
            kind,
            source_position,
        } => {
            let mut rewritten = ArenaList::new(arena);
            for a in args.iter() {
                rewritten.push(rewrite(a)?).map_err(|_| arena_full())?;
            }
            let args = rewritten.as_slice();
            let over = match over {
                None => None,
                Some(spec) => {
                    let mut parts = ArenaList::new(arena);
                    for pk in spec.partition_by.iter() {
                        parts.push(rewrite(pk)?).map_err(|_| arena_full())?;
                    }
                    let partition_by = parts.as_slice();
                    let mut obs = ArenaList::new(arena);
                    for o in spec.order_by.iter() {
                        obs.push(OrderBy { expression: rewrite(o.expression)?, ..*o })
                            .map_err(|_| arena_full())?;
                    }
                    let order_by = obs.as_slice();
                    let frame = match &spec.frame {
                        None => None,
                        Some(f) => {
                            let bound = |b: &FrameBound<'a>| -> Result<FrameBound<'a>, SqlError> {
                                Ok(match b {
                                    FrameBound::Preceding(x) => FrameBound::Preceding(rewrite(x)?),
                                    FrameBound::Following(x) => FrameBound::Following(rewrite(x)?),
                                    other => *other,
                                })
                            };
                            Some(WindowFrame {
                                units: f.units,
                                between: f.between,
                                start: bound(&f.start)?,
                                end: bound(&f.end)?,
                                exclusion: f.exclusion,
                            })
                        }
                    };
                    let spec = super::ast::WindowSpec {
                        partition_by,
                        order_by,
                        frame,
                        ..**spec
                    };
                    Some(&*arena.alloc(spec).map_err(|_| arena_full())?)
                }
            };
            let filter = match filter {
                None => None,
                Some(f) => Some(rewrite(f)?),
            };
            alloc(Expr::Call {
                name,
                kind: *kind,
                bound_oid: *bound_oid,
                bound_strict: *bound_strict,
                source_position: *source_position,
                args,
                argument_names,
                variadic: *variadic,
                star: *star,
                distinct: *distinct,
                order_by,
                over,
                filter,
            })
        }
        Expr::InSubquery { operand, select, negated } => alloc(Expr::InSubquery {
            operand: rewrite(operand)?,
            select,
            negated: *negated,
        }),
        Expr::HashedExists { exists, any } => alloc(Expr::HashedExists {
            exists,
            any: rewrite(any)?,
        }),
        Expr::QuantifiedSubquery {
            operand,
            operator,
            select,
            all,
        } => alloc(Expr::QuantifiedSubquery {
            operand: rewrite(operand)?,
            operator: *operator,
            select,
            all: *all,
        }),
        Expr::Array(items) => {
            let mut rewritten = ArenaList::new(arena);
            for x in items.iter() {
                rewritten.push(rewrite(x)?).map_err(|_| arena_full())?;
            }
            alloc(Expr::Array(rewritten.as_slice()))
        }
        Expr::Subscript { base, index } => {
            alloc(Expr::Subscript { base: rewrite(base)?, index: rewrite(index)? })
        }
        Expr::Slice { base, lower, upper } => alloc(Expr::Slice {
            base: rewrite(base)?,
            lower: lower.map(rewrite).transpose()?,
            upper: upper.map(rewrite).transpose()?,
        }),
        Expr::Field { base, field } => alloc(Expr::Field { base: rewrite(base)?, field }),
        Expr::RecordFieldIndex { base, index } => {
            alloc(Expr::RecordFieldIndex { base: rewrite(base)?, index: *index })
        }
        Expr::AnyAll { source_position, operand, operator, array, all } => alloc(Expr::AnyAll {
            source_position: *source_position,
            operand: rewrite(operand)?,
            operator: *operator,
            array: rewrite(array)?,
            all: *all,
        }),
        Expr::RecursiveState { .. } => Ok(e),
    }
}

fn validate_projection_source(
    item: &SelectItem<'_>,
    scope: &QueryScope<'_>,
) -> Result<(), SqlError> {
    match item {
        SelectItem::Wildcard(_) if scope.n == 0 => Err(crate::sql::error_position::at_item(
            sql_err!(
                sqlstate::SYNTAX_ERROR,
                "SELECT * with no tables specified is not valid"
            ),
            item,
        )),
        SelectItem::TableWildcard(qualifier) => scope
            .qualified_star_columns(qualifier)
            .map(|_| ())
            .map_err(|error| crate::sql::error_position::at_item(error, item)),
        _ => Ok(()),
    }
}

/// Check SELECT types before folding constants or requesting any input rows.
fn check_select_types<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<(), SqlError> {
    let catalog_columns = CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    let schema = ScopeSchema(scope);
    let row = Chained {
        inner: &schema,
        outer,
    };
    let catalog = storage_catalog(storage, arena, txid);
    let runtime_columns = super::eval::RuntimeColumnTypes {
        row: &row,
        catalog: Some(&catalog),
    };
    let columns: &dyn crate::sql::exec::ColTypeResolver = if outer.is_some() {
        &runtime_columns
    } else {
        &catalog_columns
    };
    let check = |e: &Expr| -> Result<(), SqlError> {
        if user_type_expression_description(e, "", storage, txid).is_some() {
            Ok(())
        } else {
            super::exec::infer_type_res(e, columns).map(|_| ())
        }
    };
    // SELECT-list items first: PostgreSQL analyzes types before it folds
    // constants, so an invalid aggregate/operator (e.g. `min(boolean)`)
    // errors ahead of a constant division elsewhere in the query.
    for item in statement.items {
        validate_projection_source(item, scope)?;
        if let SelectItem::Expr { expression, .. } = item {
            check(expression)?;
        }
    }
    if let Some(w) = statement.where_clause {
        check(w)?;
        check_condition_type("WHERE", w, columns, storage, txid, arena)?;
    }
    if let Some(h) = statement.having {
        check(h)?;
        check_condition_type("HAVING", h, columns, storage, txid, arena)?;
    }
    for ob in statement.order_by {
        check(resolve_order_target(
            ob.expression,
            statement.items,
            scope,
            arena,
            storage,
            txid,
            outer,
        )?)?;
    }
    // `GROUP BY 1` and `GROUP BY name` name output columns.
    let grouped = resolve_group_ordinals(statement, Some(scope), arena, storage, txid, outer)?;
    for g in grouped.group_by {
        check(g)?;
    }
    for key in statement.distinct_on {
        check(resolve_position_target(
            key,
            statement.items,
            Some(scope),
            arena,
            storage,
            txid,
            "DISTINCT ON",
            outer,
        )?)?;
    }
    // PostgreSQL analyses window definitions last: the WINDOW clause's, then
    // each inline OVER (...) as the select list and ORDER BY reach it.
    for spec in statement.windows {
        check_window_spec(spec, &check)?;
    }
    for expression in select_window_owners(statement) {
        for_each_inline_window(expression, &mut |spec| check_window_spec(spec, &check))?;
    }
    for expression in statement
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } => Some(*expression),
            _ => None,
        })
        .chain(statement.where_clause)
        .chain(statement.having)
    {
        subquery::check_subquery_literals(expression, Some(scope), storage, txid, arena)?;
    }
    Ok(())
}

/// The expressions of a query that may hold window function calls.
fn select_window_owners<'s, 'a>(
    statement: &'s Select<'a>,
) -> impl Iterator<Item = &'a Expr<'a>> + 's {
    statement
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } => Some(*expression),
            _ => None,
        })
        .chain(statement.order_by.iter().map(|key| key.expression))
}

fn check_window_spec<'a>(
    spec: &'a crate::sql::ast::WindowSpec<'a>,
    check: &dyn Fn(&'a Expr<'a>) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    for key in spec.partition_by {
        check(key)?;
    }
    for key in spec.order_by {
        check(key.expression)?;
    }
    Ok(())
}

/// Visits every `OVER (...)` written in `expression`, outside subqueries.
fn for_each_inline_window<'a>(
    expression: &'a Expr<'a>,
    visit: &mut dyn FnMut(&'a crate::sql::ast::WindowSpec<'a>) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    if let Expr::Call {
        over: Some(spec), ..
    } = expression
    {
        visit(spec)?;
    }
    walk_children(expression, &mut |child| {
        for_each_inline_window(child, visit)
    })
}

/// Unknown-type literals of a query without columns convert as its
/// operators resolve them.
fn check_fromless_literal_operands<'a>(
    statement: &Select<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<(), SqlError> {
    let columns = super::exec::CatalogCols {
        remote_ctid: false,
        definition: None,
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } = item {
            check_literal_operands_typed(
                expression,
                &|other| {
                    super::exec::infer_type_res(other, &columns)
                        .ok()
                        .and_then(|(oid, _)| ColType::from_oid(oid))
                },
                storage,
                txid,
                arena,
            )?;
        }
    }
    Ok(())
}

/// Surfaces plan-time constant errors (e.g. `1/0`) across every expression
/// of a SELECT, matching PostgreSQL's constant folding.
pub fn check_select_constants<'a>(
    statement: &Select<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<(), SqlError> {
    super::eval::probe_constants(|| check_select_constants_in(statement, arena, storage, txid))
}

fn check_select_constants_in<'a>(
    statement: &Select<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<(), SqlError> {
    if statement.from.is_none() {
        check_fromless_literal_operands(statement, arena, storage, txid)?;
    }
    let catalog = storage_catalog(storage, arena, txid);

    for item in statement.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
            super::eval::check_constant_errors(expression, arena, Some(&catalog))?;
        }
    }
    if let Some(w) = statement.where_clause {
        super::eval::check_constant_errors(w, arena, Some(&catalog))?;
    }
    for g in statement.group_by {
        super::eval::check_constant_errors(g, arena, Some(&catalog))?;
    }
    if let Some(h) = statement.having {
        super::eval::check_constant_errors(h, arena, Some(&catalog))?;
    }
    for ob in statement.order_by {
        super::eval::check_constant_errors(ob.expression, arena, Some(&catalog))?;
    }
    for key in statement.distinct_on {
        super::eval::check_constant_errors(key, arena, Some(&catalog))?;
    }
    for bound in [statement.limit, statement.offset].into_iter().flatten() {
        super::eval::check_constant_errors(bound, arena, Some(&catalog))?;
    }
    let mut window_constants = |spec: &crate::sql::ast::WindowSpec<'a>| {
        for key in spec
            .partition_by
            .iter()
            .copied()
            .chain(spec.order_by.iter().map(|key| key.expression))
        {
            super::eval::check_constant_errors(key, arena, Some(&catalog))?;
        }
        Ok(())
    };
    for spec in statement.windows {
        window_constants(spec)?;
    }
    for expression in select_window_owners(statement) {
        for_each_inline_window(expression, &mut window_constants)?;
    }
    Ok(())
}

/// Runs `run` with the column types of a query level whose sources `scope`
/// resolved (none for a level without sources, or a catalog without SQL
/// functions to inline).
fn with_level_columns<'a, R>(
    scope: Option<&QueryScope<'a>>,
    catalog: &dyn super::eval::CatalogAccess,
    run: impl FnOnce(&dyn super::exec::ColTypeResolver) -> R,
) -> R {
    with_nested_level_columns(scope, None, catalog, run)
}

/// [`with_level_columns`] for a query nested in another, whose expressions
/// may also read the enclosing queries' columns.
fn with_nested_level_columns<'a, R>(
    scope: Option<&QueryScope<'a>>,
    outer: Option<&dyn ColumnLookup<'_>>,
    catalog: &dyn super::eval::CatalogAccess,
    run: impl FnOnce(&dyn super::exec::ColTypeResolver) -> R,
) -> R {
    let empty = super::eval::NoColumns;
    let schema = scope.map(materialize::ScopeSchema);
    let inner: &dyn ColumnLookup<'_> = match &schema {
        Some(schema) => schema,
        None => &empty,
    };
    let chained = Chained { inner, outer };
    let row: &dyn ColumnLookup<'_> = if outer.is_some() { &chained } else { inner };
    let columns = super::eval::RuntimeColumnTypes {
        row,
        catalog: Some(catalog),
    };
    run(&columns)
}

/// PostgreSQL's planner folding of a SELECT about to run: the analysis checks
/// [`check_select_constants`] makes, then each clause's constant
/// subexpressions replaced with their values (see
/// [`super::eval::fold_constants`]), in the order PostgreSQL's planner
/// preprocesses them: the target list with its `ORDER BY`, `GROUP BY` and
/// `DISTINCT ON` entries, then `WHERE`, `HAVING`, `OFFSET` and `LIMIT`. A key
/// written like a select item is that item's target entry and folds with it.
/// Aggregate arguments and window specifications fold too.
pub fn fold_select_constants<'a>(
    statement: &'a Select<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<&'a Select<'a>, SqlError> {
    super::eval::finish_folding(fold_select_constants_in(
        statement, arena, storage, txid, None,
    ))
}

/// [`fold_select_constants`] for a query nested in an expression, which reads
/// the enclosing queries' columns through `outer`.
pub fn fold_select_constants_nested<'a>(
    statement: &'a Select<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
    outer: &dyn ColumnLookup<'_>,
) -> Result<&'a Select<'a>, SqlError> {
    super::eval::finish_folding(fold_select_constants_in(
        statement,
        arena,
        storage,
        txid,
        Some(outer),
    ))
}

/// The queries nested in `select`'s expressions (`WHERE`, select list, `HAVING`,
/// `GROUP BY`, `ORDER BY` and join conditions), each folded with the
/// enclosing levels' columns in reach, as the planner preprocesses a
/// subquery's expressions (`inline_function` inside a sublink), then their
/// own nested queries in turn.
pub fn fold_sublinks<'a>(
    select: &'a Select<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<&'a Select<'a>, SqlError> {
    let level_expressions = || {
        returning_expressions(select.items)
            .chain(select.where_clause)
            .chain(select.having)
            .chain(select.group_by.iter().copied())
            .chain(select.order_by.iter().map(|key| key.expression))
            .chain(
                select
                    .from
                    .iter()
                    .flat_map(|from| from.joins.iter().filter_map(|join| join.on)),
            )
    };
    if !level_expressions().any(has_sublink) {
        return Ok(select);
    }
    let mark = arena.mark();
    let scope = match select
        .from
        .as_ref()
        .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, outer))
        .transpose()
    {
        Ok(scope) => scope,
        Err(error) if error.sqlstate == sqlstate::PROGRAM_LIMIT_EXCEEDED => return Err(error),
        Err(_) => {
            // SAFETY: the failed resolution's scratch is not referenced.
            unsafe { arena.rewind_to(mark) };
            return Ok(select);
        }
    };
    let schema = scope.as_ref().map(materialize::ScopeSchema);
    let empty = super::eval::NoColumns;
    let inner: &dyn ColumnLookup<'_> = match &schema {
        Some(schema) => schema,
        None => &empty,
    };
    let row = Chained { inner, outer };
    let rewrite =
        |expression: &'a Expr<'a>| rewrite_sublinks(expression, &row, arena, storage, txid);
    let mut copy = *select;
    let items = arena
        .alloc_slice_copy(select.items)
        .map_err(|_| arena_full())?;
    for item in items.iter_mut() {
        match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                *expression = rewrite(expression)?;
            }
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => {}
        }
    }
    copy.items = items;
    copy.where_clause = select.where_clause.map(rewrite).transpose()?;
    copy.having = select.having.map(rewrite).transpose()?;
    let group_by = arena
        .alloc_slice_copy(select.group_by)
        .map_err(|_| arena_full())?;
    for key in group_by.iter_mut() {
        *key = rewrite(key)?;
    }
    copy.group_by = group_by;
    let order_by = arena
        .alloc_slice_copy(select.order_by)
        .map_err(|_| arena_full())?;
    for key in order_by.iter_mut() {
        key.expression = rewrite(key.expression)?;
    }
    copy.order_by = order_by;
    if let Some(from) = &select.from {
        let joins = arena
            .alloc_slice_copy(from.joins)
            .map_err(|_| arena_full())?;
        for join in joins.iter_mut() {
            join.on = join.on.map(rewrite).transpose()?;
        }
        copy.from = Some(FromClause {
            base: from.base,
            joins,
        });
    }
    arena
        .alloc(copy)
        .map(|copy| &*copy)
        .map_err(|_| arena_full())
}

/// Whether `expression` holds a nested query outside of any other.
fn has_sublink(expression: &Expr<'_>) -> bool {
    if matches!(
        expression,
        Expr::Subquery(_)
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
        found |= has_sublink(child);
        Ok(())
    });
    found
}

/// `expression` with each nested query folded in the columns of `row`.
fn rewrite_sublinks<'a>(
    expression: &'a Expr<'a>,
    row: &dyn ColumnLookup<'_>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<&'a Expr<'a>, SqlError> {
    let nested = |select: &'a Select<'a>| -> Result<&'a Select<'a>, SqlError> {
        let folded = fold_select_constants_nested(select, arena, storage, txid, row)?;
        fold_sublinks(folded, arena, storage, txid, Some(row))
    };
    /// The rewrite's failure: an exhausted arena, or the error held aside.
    struct Failed;
    impl From<crate::mem::arena::ArenaFull> for Failed {
        fn from(_: crate::mem::arena::ArenaFull) -> Self {
            Self
        }
    }
    let failure = core::cell::Cell::new(None);
    let set_aside = |error: SqlError| {
        failure.set(Some(error));
        Failed
    };
    crate::sql::ast::rewrite_expression(expression, arena, &mut |node: &'a Expr<'a>| -> Result<
        Option<&'a Expr<'a>>,
        Failed,
    > {
        let replaced = match node {
            Expr::Subquery(select) => Expr::Subquery(nested(select).map_err(set_aside)?),
            Expr::Exists(select) => Expr::Exists(nested(select).map_err(set_aside)?),
            Expr::ArraySubquery(select) => Expr::ArraySubquery(nested(select).map_err(set_aside)?),
            Expr::RowSubquery { select, arity } => Expr::RowSubquery {
                select: nested(select).map_err(set_aside)?,
                arity: *arity,
            },
            Expr::InSubquery {
                operand,
                select,
                negated,
            } => Expr::InSubquery {
                operand: rewrite_sublinks(operand, row, arena, storage, txid).map_err(set_aside)?,
                select: nested(select).map_err(set_aside)?,
                negated: *negated,
            },
            Expr::QuantifiedSubquery {
                operand,
                operator,
                select,
                all,
            } => Expr::QuantifiedSubquery {
                operand: rewrite_sublinks(operand, row, arena, storage, txid).map_err(set_aside)?,
                operator: *operator,
                select: nested(select).map_err(set_aside)?,
                all: *all,
            },
            _ => return Ok(None),
        };
        arena
            .alloc(replaced)
            .map(|node| Some(&*node))
            .map_err(|_| Failed)
    })
    .map_err(|Failed| failure.take().unwrap_or_else(arena_full))
}

fn fold_select_constants_in<'a>(
    statement: &'a Select<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<&'a Select<'a>, SqlError> {
    if statement.from.is_none() {
        super::eval::probe_constants(|| {
            check_fromless_literal_operands(statement, arena, storage, txid)
        })?;
    }
    check_select_analysis(statement, storage, txid, arena)?;
    check_written_column_grants(statement, storage, txid, arena, outer)?;

    let catalog = storage_catalog(storage, arena, txid);
    let Some(from) = &statement.from else {
        return with_nested_level_columns(None, outer, &catalog, |columns| {
            fold_select_level(statement, arena, storage, txid, &catalog, Some(columns))
        });
    };
    if !level_calls_sql_function(statement, storage, txid) && !level_negates_null_test(statement) {
        return fold_select_level(statement, arena, storage, txid, &catalog, None);
    }
    // A level whose sources this folding cannot type (a view or a `WITH`
    // query not yet expanded, a routine's variables) has no column types
    // here: its calls of inlinable functions stay calls, which `EXPLAIN`
    // refuses.
    let mark = arena.mark();
    match QueryScope::resolve_schema(storage, from, txid, arena, outer) {
        Ok(scope) => with_nested_level_columns(Some(&scope), outer, &catalog, |columns| {
            fold_select_level(statement, arena, storage, txid, &catalog, Some(columns))
        }),
        Err(error) if error.sqlstate == sqlstate::PROGRAM_LIMIT_EXCEEDED => Err(error),
        Err(_) => {
            // SAFETY: the failed resolution's scratch is not referenced.
            unsafe { arena.rewind_to(mark) };
            fold_select_level(statement, arena, storage, txid, &catalog, None)
        }
    }
}

/// Check column grants before folding can remove a written reference. A
/// table-level grant needs no column proof here, so most plans already have
/// enough information and do not resolve a second scope.
fn check_written_column_grants(
    statement: &Select<'_>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<(), SqlError> {
    // The expanded query resolves references shadowed by a WITH name.
    if !statement.with.is_empty() {
        return Ok(());
    }
    let (Some(from), Some(role)) = (statement.from.as_ref(), storage.current_role_slot(txid))
    else {
        return Ok(());
    };
    let restricted =
        from_items(from).any(|table| source_requires_column_grants(table, storage, txid, role));
    if restricted {
        let mark = arena.mark();
        let checked = (|| {
            let scope =
                QueryScope::resolve_schema_with_join_conditions(storage, from, txid, arena, outer)?;
            let demand = written_select_demand(statement, &scope, from);
            scan::check_source_grants(storage, &scope, txid, demand, false)?;
            Ok::<_, SqlError>(())
        })();
        // SAFETY: the authorization check returns no scratch data.
        unsafe { arena.rewind_to(mark) };
        checked?;
    }
    Ok(())
}

fn from_items<'a>(from: &'a FromClause<'a>) -> impl Iterator<Item = &'a TableRef<'a>> {
    core::iter::once(&from.base).chain(from.joins.iter().map(|join| &join.table))
}

fn source_requires_column_grants(
    table: &TableRef<'_>,
    storage: &Storage,
    txid: u32,
    role: usize,
) -> bool {
    use crate::storage::{AccessClass, AccessObject, PrivilegeSet, ResolvedRelation};
    if let Some(view) = table.view_access {
        return !storage.has_object_privilege(
            AccessObject {
                class: AccessClass::View,
                slot: view,
            },
            role,
            PrivilegeSet::SELECT,
            txid,
        );
    }
    if table.subquery.is_some() || table.cte.is_some() || table.is_function_source() {
        return false;
    }
    let role = table.authorization_role.map_or(role, usize::from);
    if storage.role(role).attributes_to(txid).superuser {
        return false;
    }
    let slot = if let Some(slot) = table.bound_table {
        usize::from(slot)
    } else if let Some(ResolvedRelation::Table(slot)) =
        storage.resolve_relation(table.schema, table.table, txid)
    {
        slot
    } else {
        return false;
    };
    !storage.has_object_privilege(
        storage.table_access_object(slot, txid),
        role,
        PrivilegeSet::SELECT,
        txid,
    )
}

/// A FROM subquery can lose its output expressions when it is pulled up or
/// pruned. Check the original references with the types visible at its FROM
/// position, even when execution would never open that subquery.
fn check_derived_column_grants(
    statement: &Select<'_>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<(), SqlError> {
    fn set_requires_grants(tree: &SetTree<'_>, storage: &Storage, txid: u32, role: usize) -> bool {
        match tree {
            SetTree::Select(select) => body_requires_grants(select, storage, txid, role),
            SetTree::Op { left, right, .. } => {
                set_requires_grants(left, storage, txid, role)
                    || set_requires_grants(right, storage, txid, role)
            }
        }
    }

    fn body_requires_grants(
        select: &Select<'_>,
        storage: &Storage,
        txid: u32,
        role: usize,
    ) -> bool {
        if !select.with.is_empty() {
            return false;
        }
        if let Some(tree) = select.set_body {
            return set_requires_grants(tree, storage, txid, role);
        }
        select.from.as_ref().is_some_and(|from| {
            from_items(from).any(|table| {
                source_requires_column_grants(table, storage, txid, role)
                    || table
                        .subquery
                        .is_some_and(|body| body_requires_grants(body, storage, txid, role))
            })
        })
    }

    fn check_body(
        body: &Select<'_>,
        storage: &Storage,
        txid: u32,
        arena: &Arena,
        outer: Option<&dyn ColumnLookup<'_>>,
    ) -> Result<(), SqlError> {
        fn check_set(
            tree: &SetTree<'_>,
            storage: &Storage,
            txid: u32,
            arena: &Arena,
            outer: Option<&dyn ColumnLookup<'_>>,
        ) -> Result<(), SqlError> {
            match tree {
                SetTree::Select(select) => check_body(select, storage, txid, arena, outer),
                SetTree::Op { left, right, .. } => {
                    check_set(left, storage, txid, arena, outer)?;
                    check_set(right, storage, txid, arena, outer)
                }
            }
        }
        if !body.with.is_empty() {
            return Ok(());
        }
        if let Some(tree) = body.set_body {
            return check_set(tree, storage, txid, arena, outer);
        }
        check_written_column_grants(body, storage, txid, arena, outer)?;
        check_derived_column_grants(body, storage, txid, arena, outer)
    }

    let (Some(from), Some(role)) = (statement.from.as_ref(), storage.current_role_slot(txid))
    else {
        return Ok(());
    };
    if !statement.with.is_empty() {
        return Ok(());
    }
    let bodies = from_items(from)
        .enumerate()
        .filter_map(|(position, table)| {
            let body = table.subquery?;
            body_requires_grants(body, storage, txid, role).then_some((position, table, body))
        });
    let mut bodies = bodies.peekable();
    if bodies.peek().is_none() {
        return Ok(());
    }
    let mark = arena.mark();
    let checked = (|| {
        let siblings = QueryScope::resolve_schema(storage, from, txid, arena, outer)?;
        let enclosing = outer.map(scope::OuterColumnTypes);
        for (position, table, body) in bodies {
            let can_read_left = table.lateral
                && (position == 0 || !from.joins[position - 1].kind.is_right_or_full());
            let context = scope::DerivedTableOuter {
                siblings: &siblings,
                preceding: position,
                visible_from: if can_read_left { 0 } else { position },
                lateral: table.lateral,
                enclosing: enclosing
                    .as_ref()
                    .map(|columns| columns as &dyn ColumnLookup<'_>),
            };
            check_body(body, storage, txid, arena, Some(&context))?;
        }
        Ok(())
    })();
    // SAFETY: the authorization check returns no scratch data.
    unsafe { arena.rewind_to(mark) };
    checked
}

/// PostgreSQL names the domain `type_name`, not its base type, when no cast
/// reaches it.
fn domain_cast_error(error: SqlError, type_name: &str) -> SqlError {
    let message = error.message.as_str();
    match message.rfind(" to ") {
        Some(at)
            if error.sqlstate.as_str() == sqlstate::CANNOT_COERCE
                && message.starts_with("cannot cast type ") =>
        {
            sql_err!(
                sqlstate::CANNOT_COERCE,
                "{} to {}",
                &message[..at],
                crate::sql::type_name_miss::split_type_name(type_name).1
            )
        }
        _ => error,
    }
}

/// `process_equivalence`: a top-level condition `X = X` of a strict
/// equality whose operand calls nothing volatile is the condition
/// `X IS NOT NULL` (a false and a null result are the same there), which the
/// planner prints and estimates instead. Conditions under `OR` or `NOT`, and
/// any `=` while a user-defined `=` operator exists, keep their form.
fn self_equalities_as_null_tests<'a>(
    condition: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    match condition {
        Expr::Binary {
            source_position,
            operator: crate::sql::ast::BinaryOp::And,
            left,
            right,
        } => {
            let new_left = self_equalities_as_null_tests(left, storage, txid, arena)?;
            let new_right = self_equalities_as_null_tests(right, storage, txid, arena)?;
            if core::ptr::eq(new_left, *left) && core::ptr::eq(new_right, *right) {
                return Ok(condition);
            }
            arena
                .alloc(Expr::Binary {
                    source_position: *source_position,
                    operator: crate::sql::ast::BinaryOp::And,
                    left: new_left,
                    right: new_right,
                })
                .map(|expression| &*expression)
                .map_err(|_| arena_full())
        }
        Expr::Binary {
            operator: crate::sql::ast::BinaryOp::Eq,
            left,
            right,
            ..
        } if left == right
            && !left.is_row_constructor()
            && !left.is_constant(true)
            && !left.contains_subquery()
            && !expression_contains_volatile(left, storage, txid, false)
            && !storage.has_visible_operator_named("=", txid) =>
        {
            arena
                .alloc(Expr::IsNull {
                    operand: left,
                    negated: true,
                })
                .map(|expression| &*expression)
                .map_err(|_| arena_full())
        }
        _ => Ok(condition),
    }
}

/// The checks PostgreSQL's parse analysis makes of a query level before the
/// planner folds anything: the untyped literals of built-in functions in
/// `FROM` convert to their parameters' types, and explicit collations meet
/// (`assign_collations`). A declared cursor makes them even when its query
/// runs only at its first read.
pub(crate) fn check_select_analysis(
    statement: &Select<'_>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    if let Some(from) = statement.from {
        for table in core::iter::once(&from.base).chain(from.joins.iter().map(|join| &join.table)) {
            srf::validate_builtin_literal_arguments(table, storage, txid, arena)?;
        }
    }
    collation_check::check_level(statement, storage, txid, arena)
}

/// Whether `expression`, outside its subqueries, calls a SQL function
/// PostgreSQL's planner may inline.
fn expression_calls_sql_function(expression: &Expr<'_>, storage: &Storage, txid: u32) -> bool {
    if let Expr::Call {
        kind: crate::sql::ast::CallKind::Routine,
        name,
        ..
    } = expression
        && super::planner_inputs::inline::storage_names_sql_function(storage, txid, name)
    {
        return true;
    }
    let mut found = false;
    let _ = walk_children(expression, &mut |child| {
        found |= expression_calls_sql_function(child, storage, txid);
        Ok(())
    });
    found
}

/// Whether a condition of this query level negates a null test, which the
/// folding rewrites by its operand's type.
fn level_negates_null_test(statement: &Select<'_>) -> bool {
    fn negates(expression: &Expr<'_>) -> bool {
        if let Expr::Unary {
            operator: crate::sql::ast::UnaryOp::Not,
            operand,
            ..
        } = expression
            && matches!(operand, Expr::IsNull { .. })
        {
            return true;
        }
        let mut found = false;
        let _ = walk_children(expression, &mut |child| {
            found |= negates(child);
            Ok(())
        });
        found
    }
    let joins = statement
        .from
        .iter()
        .flat_map(|from| from.joins.iter().filter_map(|join| join.on));
    joins
        .chain(statement.where_clause)
        .chain(statement.having)
        .any(negates)
}

/// Whether a select-list, join or condition expression of this query level
/// calls a SQL function PostgreSQL's planner may inline.
fn level_calls_sql_function(statement: &Select<'_>, storage: &Storage, txid: u32) -> bool {
    let items = returning_expressions(statement.items);
    let joins = statement
        .from
        .iter()
        .flat_map(|from| from.joins.iter().filter_map(|join| join.on));
    items
        .chain(joins)
        .chain(statement.where_clause)
        .chain(statement.having)
        .chain(statement.order_by.iter().map(|key| key.expression))
        .chain(statement.group_by.iter().copied())
        .chain(statement.distinct_on.iter().copied())
        .any(|expression| expression_calls_sql_function(expression, storage, txid))
}

fn fold_select_level<'a>(
    statement: &'a Select<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
    catalog: &dyn super::eval::CatalogAccess,
    columns: Option<&dyn super::exec::ColTypeResolver>,
) -> Result<&'a Select<'a>, SqlError> {
    // The `WINDOW` clause folds first, with the target entries its keys
    // are; a call naming one of its windows reads the folded window.
    let windows = arena
        .alloc_slice_copy(statement.windows)
        .map_err(|_| arena_full())?;
    let mut changed = false;
    for spec in windows.iter_mut() {
        let folded = super::eval::fold_window_constants(spec, arena, catalog, columns)?;
        changed |= !core::ptr::eq(folded, *spec);
        *spec = folded;
    }
    let windows = &*windows;
    let fold = |expression: &'a Expr<'a>| {
        let expression = with_folded_windows(expression, statement.windows, windows, arena)?;
        match columns {
            Some(columns) => {
                super::eval::fold_constants_in_scope(expression, arena, catalog, columns)
            }
            None => super::eval::fold_constants(expression, arena, Some(catalog)),
        }
    };
    let mut rebuilt = *statement;
    let items = arena
        .alloc_slice_copy(statement.items)
        .map_err(|_| arena_full())?;
    for item in items.iter_mut() {
        match item {
            SelectItem::Expr { expression, alias } => fold_named(expression, alias, &fold)?,
            SelectItem::RecordStar(expression) => *expression = fold(expression)?,
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => {}
        }
    }
    // The folded select item a key repeats, which PostgreSQL's analysis made
    // the key's target entry. A key whose item folding left as written stays
    // the written key, which errors about the key point at.
    let item_entry = |key: &'a Expr<'a>| {
        statement
            .items
            .iter()
            .zip(items.iter())
            .find_map(|(written, folded)| match (written, folded) {
                (
                    SelectItem::Expr { expression, .. },
                    SelectItem::Expr {
                        expression: folded, ..
                    },
                ) if *expression == key => Some((*expression, *folded)),
                _ => None,
            })
    };
    let fold_key = |key: &'a Expr<'a>| match item_entry(key) {
        Some((written, folded)) if core::ptr::eq(written, folded) => Ok(key),
        Some((_, folded)) => Ok(folded),
        None => fold(key),
    };
    let order_by = arena
        .alloc_slice_copy(statement.order_by)
        .map_err(|_| arena_full())?;
    for key in order_by.iter_mut() {
        key.expression = fold_key(key.expression)?;
    }
    let fold_list = |list: &'a [&'a Expr<'a>]| -> Result<&'a [&'a Expr<'a>], SqlError> {
        let copy = arena.alloc_slice_copy(list).map_err(|_| arena_full())?;
        for key in copy.iter_mut() {
            *key = fold_key(key)?;
        }
        Ok(copy)
    };
    let group_by = fold_list(statement.group_by)?;
    let distinct_on = fold_list(statement.distinct_on)?;
    let fold_optional = |expression: Option<&'a Expr<'a>>| expression.map(fold).transpose();
    // The join tree's conditions, each join's after those of the joins it
    // contains, fold before WHERE (`preprocess_qual_conditions`). A function
    // the scan calls for each row to its left (any but the first FROM item,
    // outside the right of a RIGHT or FULL join) folds its arguments here
    // too; the others ran when the scope materialized them.
    // `JSON_TABLE` and `XMLTABLE` carry their clauses as arguments, which
    // their scans read as written.
    let lateral_call = |join: &crate::sql::ast::Join<'a>| {
        !join.kind.is_right_or_full()
            && (join.table.func_args.is_some() || join.table.rows_from.is_some())
            && !(join.table.schema.is_none()
                && matches!(join.table.table, "json_table" | "xmltable"))
    };
    if let Some(from) = statement.from
        && from
            .joins
            .iter()
            .any(|join| join.on.is_some() || lateral_call(join))
    {
        let joins = arena
            .alloc_slice_copy(from.joins)
            .map_err(|_| arena_full())?;
        let folded_arguments = core::cell::Cell::new(false);
        let fold_arguments =
            |arguments: &'a [&'a Expr<'a>]| -> Result<&'a [&'a Expr<'a>], SqlError> {
                let copy = arena
                    .alloc_slice_copy(arguments)
                    .map_err(|_| arena_full())?;
                let mut folded_here = false;
                for argument in copy.iter_mut() {
                    let folded = fold(argument)?;
                    folded_here |= !core::ptr::eq(folded, *argument);
                    *argument = folded;
                }
                folded_arguments.set(folded_arguments.get() | folded_here);
                Ok(if folded_here { copy } else { arguments })
            };
        let mut folded_any = false;
        for join in joins.iter_mut() {
            if lateral_call(join) {
                if let Some(arguments) = join.table.func_args {
                    join.table.func_args = Some(fold_arguments(arguments)?);
                }
                if let Some(members) = join.table.rows_from {
                    let members = arena.alloc_slice_copy(members).map_err(|_| arena_full())?;
                    for member in members.iter_mut() {
                        if let Some(arguments) = member.func_args {
                            member.func_args = Some(fold_arguments(arguments)?);
                        }
                    }
                    join.table.rows_from = Some(members);
                }
            }
            if let Some(on) = join.on {
                let mut folded = fold(on)?;
                if join.kind == crate::sql::ast::JoinKind::Inner {
                    folded = self_equalities_as_null_tests(folded, storage, txid, arena)?;
                }
                folded_any |= !core::ptr::eq(folded, on);
                join.on = Some(folded);
            }
        }
        if folded_any || folded_arguments.get() {
            rebuilt.from = Some(crate::sql::ast::FromClause { joins, ..from });
            changed = true;
        }
    }
    rebuilt.where_clause = fold_optional(statement.where_clause)?
        .map(|clause| self_equalities_as_null_tests(clause, storage, txid, arena))
        .transpose()?;
    rebuilt.having = fold_optional(statement.having)?;
    rebuilt.offset = fold_optional(statement.offset)?;
    rebuilt.limit = fold_optional(statement.limit)?;
    let same = |new: &[&Expr<'_>], old: &[&Expr<'_>]| {
        new.iter()
            .zip(old)
            .all(|(new, old)| core::ptr::eq(*new, *old))
    };
    changed |= !statement
        .items
        .iter()
        .zip(items.iter())
        .all(|(old, new)| match (old, new) {
            (
                SelectItem::Expr {
                    expression: old, ..
                },
                SelectItem::Expr {
                    expression: new, ..
                },
            )
            | (SelectItem::RecordStar(old), SelectItem::RecordStar(new)) => {
                core::ptr::eq(*old, *new)
            }
            _ => true,
        });
    changed |= !statement
        .order_by
        .iter()
        .zip(order_by.iter())
        .all(|(old, new)| core::ptr::eq(old.expression, new.expression));
    changed |= !same(group_by, statement.group_by) || !same(distinct_on, statement.distinct_on);
    for (new, old) in [
        (rebuilt.where_clause, statement.where_clause),
        (rebuilt.having, statement.having),
        (rebuilt.offset, statement.offset),
        (rebuilt.limit, statement.limit),
    ] {
        changed |= !new
            .zip(old)
            .is_none_or(|(new, old)| core::ptr::eq(new, old));
    }
    if !changed {
        return Ok(statement);
    }
    rebuilt.windows = windows;
    rebuilt.items = items;
    rebuilt.order_by = order_by;
    rebuilt.group_by = group_by;
    rebuilt.distinct_on = distinct_on;
    arena
        .alloc(rebuilt)
        .map(|select| &*select)
        .map_err(|_| arena_full())
}

/// `expression` with each window call whose specification is one of the
/// `WINDOW` clause's `written` windows reading its `folded` form instead.
fn with_folded_windows<'a>(
    expression: &'a Expr<'a>,
    written: &[&'a crate::sql::ast::WindowSpec<'a>],
    folded: &[&'a crate::sql::ast::WindowSpec<'a>],
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    if written
        .iter()
        .zip(folded)
        .all(|(written, folded)| core::ptr::eq(*written, *folded))
    {
        return Ok(expression);
    }
    struct Full;
    impl From<crate::mem::arena::ArenaFull> for Full {
        fn from(_: crate::mem::arena::ArenaFull) -> Self {
            Self
        }
    }
    crate::sql::ast::rewrite_expression(expression, arena, &mut |node: &'a Expr<'a>| {
        let Expr::Call {
            over: Some(spec), ..
        } = node
        else {
            return Ok(None);
        };
        let Some(index) = written.iter().position(|window| *window == *spec) else {
            return Ok(None);
        };
        let mut copy = *node;
        if let Expr::Call { over, .. } = &mut copy {
            *over = Some(folded[index]);
        }
        Ok(Some(&*arena.alloc(copy).map_err(|_| Full)?))
    })
    .map_err(|Full| arena_full())
}

/// [`fold_select_constants`] for an `UPDATE` about to change rows: its
/// assignments, then `RETURNING`, then `WHERE`, the order PostgreSQL's
/// planner preprocesses them.
pub(crate) fn fold_update_constants<'a>(
    statement: &crate::sql::ast::Update<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<crate::sql::ast::Update<'a>, SqlError> {
    super::eval::finish_folding(fold_update_constants_in(statement, arena, storage, txid))
}

fn fold_update_constants_in<'a>(
    statement: &crate::sql::ast::Update<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<crate::sql::ast::Update<'a>, SqlError> {
    let catalog = storage_catalog(storage, arena, txid);
    collation_check::check_expressions(
        statement
            .assignments
            .iter()
            .map(|(_, expression)| *expression)
            .chain(returning_expressions(statement.returning.items))
            .chain(statement.where_clause),
        storage,
        txid,
        arena,
        || {
            dml_join_scope(
                storage,
                statement.table,
                statement.alias,
                statement.from,
                txid,
                arena,
                None,
            )
            .map(|(scope, _)| Some(scope))
        },
    )?;
    let written = statement
        .assignments
        .iter()
        .map(|(_, expression)| *expression)
        .chain(statement.where_clause)
        .chain(returning_expressions(statement.returning.items));
    let scope = dml_level_scope(
        written,
        storage,
        txid,
        || {
            dml_join_scope(
                storage,
                statement.table,
                statement.alias,
                statement.from,
                txid,
                arena,
                None,
            )
            .map(|(scope, _)| scope)
        },
        arena,
    )?;
    let folded = match &scope {
        Some(scope) => with_level_columns(Some(scope), &catalog, |columns| {
            fold_update_level(statement, arena, &catalog, Some(columns))
        }),
        None => fold_update_level(statement, arena, &catalog, None),
    }?;
    if let Some(crate::storage::ResolvedRelation::Table(slot)) =
        storage.resolve_relation(statement.table.schema, statement.table.name, txid)
    {
        check_constant_assignments(folded.assignments, slot, storage, txid, arena)?;
    }
    Ok(folded)
}

/// PostgreSQL's planner folds the conversion of a constant assigned to a
/// column (`expand_targetlist`'s coercion): the base type's length coercion
/// fails while the statement is planned, whether or not a row is changed,
/// while a domain's own rules wait for a row.
fn check_constant_assignments<'a>(
    assignments: &[(&'a str, &'a Expr<'a>)],
    table: usize,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let definition = storage.table_def(table, txid);
    for (name, expression) in assignments {
        let Some(column) = definition
            .column_index(name)
            .map(|index| definition.columns()[index])
        else {
            continue;
        };
        check_constant_assignment(expression, &column, storage, txid, arena)?;
    }
    Ok(())
}

/// [`check_constant_assignments`] for one value assigned to `column`.
fn check_constant_assignment<'a>(
    expression: &'a Expr<'a>,
    column: &crate::storage::ColumnMeta,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    if !expression.is_literal_constant() {
        return Ok(());
    }
    {
        let catalog = storage_catalog(storage, arena, txid);
        let hooks = EvalHooks {
            catalog: Some(&catalog),
            ..super::eval::NO_HOOKS
        };
        let value = super::eval::eval_full(
            expression,
            arena,
            super::eval::NO_PARAMS,
            &super::eval::NoColumns,
            &hooks,
        )?;
        if value.is_null() {
            return Ok(());
        }
        // Only the length coercion's failure is the planner's: a value the
        // type's input or cast rejects fails at analysis, as before.
        let coerced = match super::exec::constraints::column_domain_target(storage, column, txid)? {
            Some(domain) => super::exec::constraints::coerce_domain_base_value(
                storage,
                domain,
                value,
                super::eval::DomainCoercion::Assignment,
                txid,
                arena,
            ),
            None if column.type_mod != -1 => super::eval::cast_to(value, column.ctype, arena)
                .and_then(|value| {
                    super::exec::apply_coercion_typmod(
                        value,
                        column.ctype,
                        column.type_mod,
                        super::eval::DomainCoercion::Assignment,
                        arena,
                    )
                }),
            None => return Ok(()),
        };
        if let Err(error) = coerced
            && error.is_type_modifier_coercion()
        {
            return Err(error);
        }
    }
    Ok(())
}

/// The expressions of a `RETURNING` list.
fn returning_expressions<'s, 'a>(
    items: &'s [SelectItem<'a>],
) -> impl Iterator<Item = &'a Expr<'a>> + Clone + 's {
    items.iter().filter_map(|item| match item {
        SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
            Some(*expression)
        }
        SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => None,
    })
}

/// The scope a data change's folding types its calls of inlinable SQL
/// functions with: `None` when no expression of `written` calls one, or the
/// sources cannot be typed here (a routine's variables), when its calls stay
/// calls, which `EXPLAIN` refuses.
fn dml_level_scope<'a, 'e>(
    mut written: impl Iterator<Item = &'e Expr<'e>>,
    storage: &Storage,
    txid: u32,
    resolve: impl FnOnce() -> Result<QueryScope<'a>, SqlError>,
    arena: &Arena,
) -> Result<Option<QueryScope<'a>>, SqlError> {
    if !written.any(|expression| expression_calls_sql_function(expression, storage, txid)) {
        return Ok(None);
    }
    let mark = arena.mark();
    match resolve() {
        Ok(scope) => Ok(Some(scope)),
        Err(error) if error.sqlstate == sqlstate::PROGRAM_LIMIT_EXCEEDED => Err(error),
        Err(_) => {
            // SAFETY: the failed resolution's scratch is not referenced.
            unsafe { arena.rewind_to(mark) };
            Ok(None)
        }
    }
}

fn fold_update_level<'a>(
    statement: &crate::sql::ast::Update<'a>,
    arena: &'a Arena,
    catalog: &dyn super::eval::CatalogAccess,
    columns: Option<&dyn super::exec::ColTypeResolver>,
) -> Result<crate::sql::ast::Update<'a>, SqlError> {
    let fold = |expression: &'a Expr<'a>| match columns {
        Some(columns) => super::eval::fold_constants_in_scope(expression, arena, catalog, columns),
        None => super::eval::fold_constants(expression, arena, Some(catalog)),
    };
    let mut folded = *statement;
    if statement
        .assignments
        .iter()
        .any(|(_, expression)| !matches!(expression, Expr::DefaultMarker))
    {
        let assignments = arena
            .alloc_slice_copy(statement.assignments)
            .map_err(|_| arena_full())?;
        for (_, expression) in assignments.iter_mut() {
            *expression = fold(expression)?;
        }
        folded.assignments = assignments;
    }
    folded.returning.items = fold_returning_items(statement.returning.items, &fold, arena)?;
    folded.where_clause = statement.where_clause.map(fold).transpose()?;
    Ok(folded)
}

/// Whether an `INSERT` value assigns through a field or subscript target
/// (`p.x`, `j['x']`): the parser's assignment calls (`__jsonb_subscript_set`
/// and its kin) resolve against the target column when the row is written,
/// so the value keeps its written form.
fn assigns_through_indirection(expression: &Expr<'_>) -> bool {
    if matches!(expression, Expr::Call { name, .. } if name.starts_with("__")) {
        return true;
    }
    let mut found = false;
    walk_children(expression, &mut |child| {
        found |= assigns_through_indirection(child);
        Ok(())
    })
    .expect("expression visitor cannot fail");
    found
}

/// [`fold_select_constants`] for an `INSERT ... VALUES` about to write rows.
/// One `VALUES` row is the target list, which folds before `RETURNING`;
/// several rows form a `VALUES` list, which PostgreSQL's planner folds with
/// the range table after `RETURNING`. An `INSERT ... SELECT` source folds
/// when it runs.
pub(crate) fn fold_insert_constants<'a>(
    statement: &crate::sql::ast::Insert<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<crate::sql::ast::Insert<'a>, SqlError> {
    super::eval::finish_folding(fold_insert_constants_in(statement, arena, storage, txid))
}

fn fold_insert_constants_in<'a>(
    statement: &crate::sql::ast::Insert<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<crate::sql::ast::Insert<'a>, SqlError> {
    let catalog = storage_catalog(storage, arena, txid);
    // A `RETURNING` call of an inlinable SQL function reads the target's
    // columns, which the folding types through the target's schema.
    let scope = dml_level_scope(
        returning_expressions(statement.returning.items),
        storage,
        txid,
        || {
            dependencies::dml_join_scope(
                storage,
                statement.table,
                statement.alias,
                None,
                txid,
                arena,
                None,
            )
            .map(|(scope, _)| scope)
        },
        arena,
    )?;
    let folded = with_level_columns(scope.as_ref(), &catalog, |columns| {
        fold_insert_level(statement, arena, &catalog, columns)
    })?;
    if let Some(crate::storage::ResolvedRelation::Table(slot)) =
        storage.resolve_relation(statement.table.schema, statement.table.name, txid)
    {
        check_insert_constants(&folded, slot, storage, txid, arena)?;
    }
    Ok(folded)
}

/// The constants an `INSERT ... SELECT` source or `ON CONFLICT DO UPDATE`
/// assigns, whose length coercion PostgreSQL's planner folds while planning
/// (see [`check_constant_assignments`]). A source query is a subquery the
/// planner pulls up, so its constants reach the target list only when
/// `is_simple_subquery` accepts it.
fn check_insert_constants<'a>(
    statement: &crate::sql::ast::Insert<'a>,
    table: usize,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let definition = storage.table_def(table, txid);
    if let Some(select) = statement.select
        && source_is_simple_subquery(select, storage, txid)
    {
        for (position, item) in select.items.iter().enumerate() {
            let SelectItem::Expr { expression, .. } = item else {
                break;
            };
            let column = match statement.columns.get(position) {
                Some(name) => definition
                    .column_index(name)
                    .map(|index| definition.columns()[index]),
                None if statement.columns.is_empty() => definition.columns().get(position).copied(),
                None => None,
            };
            if let Some(column) = column {
                check_constant_assignment(expression, &column, storage, txid, arena)?;
            }
        }
    }
    if let Some(update) = statement.on_conflict.and_then(|conflict| conflict.update) {
        check_constant_assignments(update, table, storage, txid, arena)?;
    }
    Ok(())
}

/// PostgreSQL's `is_simple_subquery` for an `INSERT ... SELECT` source.
fn source_is_simple_subquery(select: &Select<'_>, storage: &Storage, txid: u32) -> bool {
    select.set_body.is_none()
        && select.with.is_empty()
        && select.locking.is_empty()
        && !select.distinct
        && select.distinct_on.is_empty()
        && select.group_by.is_empty()
        && select.grouping_sets.is_empty()
        && select.having.is_none()
        && select.order_by.is_empty()
        && select.limit.is_none()
        && select.offset.is_none()
        && select.windows.is_empty()
        && select.items.iter().all(|item| match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                !cte::calls_grouping_or_set_routine(expression, storage, txid)
            }
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => true,
        })
}

fn fold_insert_level<'a>(
    statement: &crate::sql::ast::Insert<'a>,
    arena: &'a Arena,
    catalog: &dyn super::eval::CatalogAccess,
    columns: &dyn super::exec::ColTypeResolver,
) -> Result<crate::sql::ast::Insert<'a>, SqlError> {
    let fold = |expression: &'a Expr<'a>| {
        super::eval::fold_constants_in_scope(expression, arena, catalog, columns)
    };
    let mut folded = *statement;
    let fold_rows = || -> Result<&'a [&'a [&'a Expr<'a>]], SqlError> {
        if statement.select.is_some() || statement.rows.is_empty() {
            return Ok(statement.rows);
        }
        let rows = arena
            .alloc_slice_copy(statement.rows)
            .map_err(|_| arena_full())?;
        let mut changed = false;
        for row in rows.iter_mut() {
            let values = arena.alloc_slice_copy(row).map_err(|_| arena_full())?;
            for value in values.iter_mut() {
                if !assigns_through_indirection(value) {
                    let folded = fold(value)?;
                    changed |= !core::ptr::eq(folded, *value);
                    *value = folded;
                }
            }
            *row = values;
        }
        Ok(if changed { rows } else { statement.rows })
    };
    let fold_returning = || -> Result<&'a [SelectItem<'a>], SqlError> {
        let items = fold_returning_items(statement.returning.items, &fold, arena)?;
        let same = items
            .iter()
            .zip(statement.returning.items)
            .all(|(new, old)| match (new, old) {
                (
                    SelectItem::Expr {
                        expression: new, ..
                    },
                    SelectItem::Expr {
                        expression: old, ..
                    },
                )
                | (SelectItem::RecordStar(new), SelectItem::RecordStar(old)) => {
                    core::ptr::eq(*new, *old)
                }
                _ => true,
            });
        Ok(if same {
            statement.returning.items
        } else {
            items
        })
    };
    // `ON CONFLICT DO UPDATE`'s assignments and condition fold after
    // `RETURNING`, before a `VALUES` list of several rows.
    let fold_conflict = || -> Result<Option<crate::sql::ast::OnConflict<'a>>, SqlError> {
        let Some(conflict) = statement.on_conflict else {
            return Ok(None);
        };
        let Some(update) = conflict.update else {
            return Ok(Some(conflict));
        };
        let assignments = arena.alloc_slice_copy(update).map_err(|_| arena_full())?;
        let mut changed = false;
        for (_, expression) in assignments.iter_mut() {
            if !matches!(expression, Expr::DefaultMarker)
                && !assigns_through_indirection(expression)
            {
                let folded = fold(expression)?;
                changed |= !core::ptr::eq(folded, *expression);
                *expression = folded;
            }
        }
        Ok(Some(crate::sql::ast::OnConflict {
            update: Some(if changed { assignments } else { update }),
            update_where: conflict.update_where.map(fold).transpose()?,
            ..conflict
        }))
    };
    if statement.rows.len() <= 1 {
        folded.rows = fold_rows()?;
        folded.returning.items = fold_returning()?;
        folded.on_conflict = fold_conflict()?;
    } else {
        folded.returning.items = fold_returning()?;
        folded.on_conflict = fold_conflict()?;
        folded.rows = fold_rows()?;
    }
    Ok(folded)
}

/// [`fold_update_constants`] for a `MERGE`: `RETURNING`, then each action's
/// assignments or values and its condition, then the join condition, the
/// order PostgreSQL's planner preprocesses them.
pub(crate) fn fold_merge_constants<'a>(
    statement: &'a crate::sql::ast::Merge<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<&'a crate::sql::ast::Merge<'a>, SqlError> {
    use crate::sql::ast::{MergeSourceAction, MergeTargetAction, MergeWhen};
    let catalog = storage_catalog(storage, arena, txid);
    // The target and the source give the actions' calls their columns.
    let source_from = arena
        .alloc(FromClause {
            base: statement.source,
            joins: &[],
        })
        .map_err(|_| arena_full())?;
    let written = statement
        .whens
        .iter()
        .flat_map(|when| {
            let (cond, action): (Option<&'a Expr<'a>>, &[(&str, &Expr<'a>)]) = match when {
                MergeWhen::Matched { cond, action }
                | MergeWhen::NotMatchedBySource { cond, action } => (
                    *cond,
                    match action {
                        MergeTargetAction::Update(assignments) => assignments,
                        _ => &[],
                    },
                ),
                MergeWhen::NotMatchedByTarget { cond, .. } => (*cond, &[]),
            };
            cond.into_iter()
                .chain(action.iter().map(|(_, expression)| *expression))
        })
        .chain(core::iter::once(statement.on))
        .chain(returning_expressions(statement.returning.items));
    let scope = dml_level_scope(
        written,
        storage,
        txid,
        || {
            dependencies::dml_join_scope(
                storage,
                statement.target,
                statement.target_alias,
                Some(source_from),
                txid,
                arena,
                None,
            )
            .map(|(scope, _)| scope)
        },
        arena,
    )?;
    let fold = |expression: &'a Expr<'a>| match &scope {
        Some(scope) => with_level_columns(Some(scope), &catalog, |columns| {
            super::eval::fold_constants_in_scope(expression, arena, &catalog, columns)
        }),
        None => super::eval::fold_constants(expression, arena, Some(&catalog)),
    };
    let mut folded = *statement;
    folded.returning.items = fold_returning_items(statement.returning.items, &fold, arena)?;
    let fold_assignments = |assignments: &'a [(&'a str, &'a Expr<'a>)]| {
        let copy = arena
            .alloc_slice_copy(assignments)
            .map_err(|_| arena_full())?;
        for (_, expression) in copy.iter_mut() {
            if !matches!(expression, Expr::DefaultMarker)
                && !assigns_through_indirection(expression)
            {
                *expression = fold(expression)?;
            }
        }
        Ok::<_, SqlError>(&*copy)
    };
    let fold_target_action = |action: MergeTargetAction<'a>| match action {
        MergeTargetAction::Update(assignments) => {
            fold_assignments(assignments).map(MergeTargetAction::Update)
        }
        other => Ok(other),
    };
    let whens = arena
        .alloc_slice_copy(statement.whens)
        .map_err(|_| arena_full())?;
    // Analysis converts each action's condition before its values.
    for when in whens.iter_mut() {
        *when = match *when {
            MergeWhen::Matched { cond, action } => {
                let cond = cond.map(fold).transpose()?;
                let action = fold_target_action(action)?;
                MergeWhen::Matched { cond, action }
            }
            MergeWhen::NotMatchedBySource { cond, action } => {
                let cond = cond.map(fold).transpose()?;
                let action = fold_target_action(action)?;
                MergeWhen::NotMatchedBySource { cond, action }
            }
            MergeWhen::NotMatchedByTarget { cond, action } => {
                let cond = cond.map(fold).transpose()?;
                let action = match action {
                    MergeSourceAction::Insert {
                        columns,
                        values,
                        default_values,
                        overriding,
                    } => {
                        let copy = arena.alloc_slice_copy(values).map_err(|_| arena_full())?;
                        for value in copy.iter_mut() {
                            if !matches!(value, Expr::DefaultMarker)
                                && !assigns_through_indirection(value)
                            {
                                *value = fold(value)?;
                            }
                        }
                        MergeSourceAction::Insert {
                            columns,
                            values: copy,
                            default_values,
                            overriding,
                        }
                    }
                    MergeSourceAction::DoNothing => MergeSourceAction::DoNothing,
                };
                MergeWhen::NotMatchedByTarget { cond, action }
            }
        };
    }
    folded.whens = whens;
    folded.on = fold(statement.on)?;
    if let Some(crate::storage::ResolvedRelation::Table(slot)) =
        storage.resolve_relation(statement.target.schema, statement.target.name, txid)
    {
        let definition = storage.table_def(slot, txid);
        for when in whens.iter() {
            match *when {
                MergeWhen::Matched {
                    action: MergeTargetAction::Update(assignments),
                    ..
                }
                | MergeWhen::NotMatchedBySource {
                    action: MergeTargetAction::Update(assignments),
                    ..
                } => check_constant_assignments(assignments, slot, storage, txid, arena)?,
                MergeWhen::NotMatchedByTarget {
                    action:
                        MergeSourceAction::Insert {
                            columns, values, ..
                        },
                    ..
                } => {
                    for (position, value) in values.iter().enumerate() {
                        let column = match columns.get(position) {
                            Some(name) => definition
                                .column_index(name)
                                .map(|index| definition.columns()[index]),
                            None if columns.is_empty() => {
                                definition.columns().get(position).copied()
                            }
                            None => None,
                        };
                        if let Some(column) = column {
                            check_constant_assignment(value, &column, storage, txid, arena)?;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    arena
        .alloc(folded)
        .map(|merge| &*merge)
        .map_err(|_| arena_full())
}

/// [`fold_update_constants`] for a `DELETE`: `RETURNING`, then `WHERE`.
pub(crate) fn fold_delete_constants<'a>(
    statement: &crate::sql::ast::Delete<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<crate::sql::ast::Delete<'a>, SqlError> {
    super::eval::finish_folding(fold_delete_constants_in(statement, arena, storage, txid))
}

fn fold_delete_constants_in<'a>(
    statement: &crate::sql::ast::Delete<'a>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<crate::sql::ast::Delete<'a>, SqlError> {
    let catalog = storage_catalog(storage, arena, txid);
    collation_check::check_expressions(
        returning_expressions(statement.returning.items).chain(statement.where_clause),
        storage,
        txid,
        arena,
        || {
            dml_join_scope(
                storage,
                statement.table,
                statement.alias,
                statement.using,
                txid,
                arena,
                None,
            )
            .map(|(scope, _)| Some(scope))
        },
    )?;
    let written = statement
        .where_clause
        .into_iter()
        .chain(returning_expressions(statement.returning.items));
    let scope = dml_level_scope(
        written,
        storage,
        txid,
        || {
            dml_join_scope(
                storage,
                statement.table,
                statement.alias,
                statement.using,
                txid,
                arena,
                None,
            )
            .map(|(scope, _)| scope)
        },
        arena,
    )?;
    with_level_columns(scope.as_ref(), &catalog, |columns| {
        let in_scope = scope.is_some();
        let fold = |expression: &'a Expr<'a>| {
            if in_scope {
                super::eval::fold_constants_in_scope(expression, arena, &catalog, columns)
            } else {
                super::eval::fold_constants(expression, arena, Some(&catalog))
            }
        };
        let mut folded = *statement;
        folded.returning.items = fold_returning_items(statement.returning.items, &fold, arena)?;
        folded.where_clause = statement.where_clause.map(fold).transpose()?;
        Ok(folded)
    })
}

/// Folds a select or `RETURNING` item's expression; an inlined call keeps
/// the name its analysis gave the column.
fn fold_named<'a>(
    expression: &mut &'a Expr<'a>,
    alias: &mut Option<&'a str>,
    fold: &dyn Fn(&'a Expr<'a>) -> Result<&'a Expr<'a>, SqlError>,
) -> Result<(), SqlError> {
    let written = *expression;
    *expression = fold(written)?;
    if alias.is_none() && !core::ptr::eq(*expression, written) {
        let name = super::exec::derived_name(written);
        if name != super::exec::derived_name(expression) {
            *alias = Some(name);
        }
    }
    Ok(())
}

fn fold_returning_items<'a>(
    items: &'a [SelectItem<'a>],
    fold: &dyn Fn(&'a Expr<'a>) -> Result<&'a Expr<'a>, SqlError>,
    arena: &'a Arena,
) -> Result<&'a [SelectItem<'a>], SqlError> {
    if items.is_empty() {
        return Ok(items);
    }
    let folded = arena.alloc_slice_copy(items).map_err(|_| arena_full())?;
    for item in folded.iter_mut() {
        match item {
            SelectItem::Expr { expression, alias } => fold_named(expression, alias, fold)?,
            SelectItem::RecordStar(expression) => *expression = fold(expression)?,
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => {}
        }
    }
    Ok(folded)
}

/// The SELECT entry point (FROM present; FROM-less selects stay in the
/// engine).
/// True if the expression tree contains an aggregate *use* (a bare aggregate
/// call, not a window aggregate).
pub(super) fn expr_has_aggregate(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
    columns: &dyn super::exec::ColTypeResolver,
) -> Result<bool, SqlError> {
    if matches!(expression, Expr::Call { over: None, .. })
        && selected_aggregate_call(expression, storage, txid, columns)?
    {
        return Ok(true);
    }
    let mut found = false;
    if is_sublink(expression) {
        aggregate_levels::visit_owned_outer_aggregates(expression, &mut |_| {
            found = true;
            Ok(())
        })?;
    }
    subquery::walk_children(expression, &mut |child| {
        if expr_has_aggregate(child, storage, txid, columns)? {
            found = true;
        }
        Ok(())
    })?;
    Ok(found)
}

/// True if the expression tree contains a window-function call (`OVER ...`).
pub(super) fn expr_has_window(expression: &Expr) -> bool {
    if matches!(expression, Expr::Call { over: Some(_), .. }) {
        return true;
    }
    let mut found = false;
    let _ = subquery::walk_children(expression, &mut |child| {
        if expr_has_window(child) {
            found = true;
        }
        Ok(())
    });
    found
}

/// True if `name` names a base table in `from` by the identifier a FOR-UPDATE
/// `OF` clause would use — the alias when one is given, else the table name.
fn from_binds_relation(from: Option<&FromClause>, name: &str) -> bool {
    let Some(from) = from else {
        return false;
    };
    core::iter::once(&from.base)
        .chain(from.joins.iter().map(|j| &j.table))
        .any(|r| r.alias.unwrap_or(r.table).eq_ignore_ascii_case(name))
}

/// Validates the analysis-time semantics of a query's `FOR UPDATE`/`FOR SHARE`/…
/// row-locking clauses, raising PostgreSQL's exact errors: `0A000` when the
/// clause combines with a construct it cannot lock (aggregates, GROUP BY,
/// HAVING, DISTINCT, window functions, or a set operation), and `42P01` when an
/// `OF` target names no relation in the FROM clause. Returns `Ok(())` when there
/// is no clause or every clause is well-formed.
///
pub fn validate_locking(
    statement: &Select<'_>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    if statement.locking.is_empty() {
        return Ok(());
    }
    let scope = statement
        .from
        .as_ref()
        .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, None))
        .transpose()?;
    let scoped = scope.as_ref().map(|scope| CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    });
    let fromless = super::exec::CatalogCols {
        remote_ctid: false,
        definition: None,
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    let columns: &dyn super::exec::ColTypeResolver = match scoped.as_ref() {
        Some(columns) => columns,
        None => &fromless,
    };
    for clause in statement.locking {
        let keyword = clause.strength.keyword();
        if statement.set_body.is_some() {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "{} is not allowed with UNION/INTERSECT/EXCEPT",
                keyword
            ));
        }
        if statement.distinct {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "{} is not allowed with DISTINCT clause",
                keyword
            ));
        }
        if !statement.group_by.is_empty() || !statement.grouping_sets.is_empty() {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "{} is not allowed with GROUP BY clause",
                keyword
            ));
        }
        if statement.having.is_some() {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "{} is not allowed with HAVING clause",
                keyword
            ));
        }
        for item in statement.items {
            if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
                if expr_has_window(expression) {
                    return Err(sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "{} is not allowed with window functions",
                        keyword
                    ));
                }
                if expr_has_aggregate(expression, storage, txid, columns)? {
                    return Err(sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "{} is not allowed with aggregate functions",
                        keyword
                    ));
                }
            }
        }
        if has_project_set(statement.items, storage, txid) {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "{} is not allowed with set-returning functions in the target list",
                keyword
            ));
        }
        for of in clause.of {
            if !from_binds_relation(statement.from.as_ref(), of) {
                return Err(sql_err!(
                    sqlstate::UNDEFINED_TABLE,
                    "relation \"{}\" in {} clause not found in FROM clause",
                    of,
                    keyword
                ));
            }
        }
    }
    // The planner rejects a lock on a relation an outer join can null.
    if let Some(from) = statement.from.as_ref() {
        for clause in statement.locking {
            let relations = core::iter::once(&from.base).chain(from.joins.iter().map(|j| &j.table));
            for (index, relation) in relations.enumerate() {
                let locked = if clause.of.is_empty() {
                    relation.subquery.is_none() && relation.func_args.is_none()
                } else {
                    let name = relation.alias.unwrap_or(relation.table);
                    clause.of.iter().any(|of| of.eq_ignore_ascii_case(name))
                };
                if locked && outer_join_nulls(from, index) {
                    return Err(sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "{} cannot be applied to the nullable side of an outer join",
                        clause.strength.keyword()
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Whether an outer join can null FROM item `index` (the base is item 0,
/// each join adds the next).
fn outer_join_nulls(from: &FromClause<'_>, index: usize) -> bool {
    from.joins.iter().enumerate().any(|(join_index, join)| {
        let right = join_index + 1;
        match join.kind {
            crate::sql::ast::JoinKind::Left => index == right,
            crate::sql::ast::JoinKind::Right => index < right,
            crate::sql::ast::JoinKind::Full => index <= right,
            crate::sql::ast::JoinKind::Inner
            | crate::sql::ast::JoinKind::Cross
            | crate::sql::ast::JoinKind::Comma
            | crate::sql::ast::JoinKind::Semi
            | crate::sql::ast::JoinKind::Anti => false,
        }
    })
}

/// What locking one result row found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ResultRowLock {
    /// `SKIP LOCKED` passed the row over, or under read committed another
    /// transaction deleted a locked row.
    Skip,
    /// Every locked row is still the version the statement read.
    Current,
    /// Under read committed another transaction replaced a locked row; the
    /// row must be evaluated again over the latest versions (PostgreSQL's
    /// EvalPlanQual). `changed` names each replaced source's physical slot.
    Changed,
}

/// Acquires every row lock contributed by one result row. A default-wait
/// conflict becomes a private control-flow error which the engine turns into
/// a parked execution; it is never serialized to the client.
pub(crate) fn lock_result_row(
    storage: &Storage,
    txid: u32,
    statement: &Select<'_>,
    scope: &QueryScope<'_>,
    rowids: &[Option<u64>],
    changed: &mut [Option<usize>],
) -> Result<ResultRowLock, SqlError> {
    lock_clauses_row(storage, txid, statement.locking, scope, rowids, changed)
}

/// The physical slot holding `rowid` of a locked source. A partitioned
/// source's rows live in its leaves, and an inheritance parent's scan also
/// returns its children's rows; row identifiers are cluster-wide.
fn locked_source_slot(
    storage: &Storage,
    txid: u32,
    scope: &QueryScope<'_>,
    table: usize,
    rowid: u64,
) -> Result<usize, SqlError> {
    let root = scope.slots[table];
    let owner = if storage.table_def(root, txid).partition.is_partitioned() {
        storage.partition_row_owner(root, rowid, txid)?
    } else if storage.row_state(root, rowid)?.is_some() {
        Some(root)
    } else {
        let mut owner = None;
        for candidate in 0..storage.table_count() {
            if storage.relation_descends_from(candidate, root, txid)
                && storage.row_state(candidate, rowid)?.is_some()
            {
                owner = Some(candidate);
                break;
            }
        }
        owner
    };
    // A row pruned since the statement read it has no owner left; the
    // root then reports it as gone.
    Ok(owner.unwrap_or(root))
}

/// Locks the rows `clauses` target in one result row. `changed` (one entry
/// per source) receives the slot of each source whose latest version
/// replaced the one read.
pub(crate) fn lock_clauses_row(
    storage: &Storage,
    txid: u32,
    clauses: &[crate::sql::ast::LockClause<'_>],
    scope: &QueryScope<'_>,
    rowids: &[Option<u64>],
    changed: &mut [Option<usize>],
) -> Result<ResultRowLock, SqlError> {
    changed.fill(None);
    let repeatable = storage.keeps_transaction_snapshot(txid);
    for clause in clauses {
        for (table, rowid) in rowids.iter().copied().enumerate().take(scope.n) {
            let targeted = if clause.of.is_empty() {
                scope.derived[table].is_none()
            } else {
                clause
                    .of
                    .iter()
                    .any(|name| scope.source(name).ok().map(|source| source.table) == Some(table))
            };
            if !targeted {
                continue;
            }
            let Some(rowid) = rowid else {
                continue;
            };
            let slot = locked_source_slot(storage, txid, scope, table, rowid)?;
            // The version this statement read, compared with the latest
            // once the lock is held.
            let seen = match storage.row_state(slot, rowid)? {
                Some(state) => storage
                    .visible_row_home_at(
                        slot,
                        rowid,
                        state,
                        txid,
                        crate::storage::SNAPSHOT_ALL,
                        storage.commit_snapshot(),
                    )?
                    .map(|home| home.snapshot()),
                None => None,
            };
            // A cursor fetching under a newer statement snapshot can meet a
            // row deleted since it was read.
            let Some(seen) = seen else {
                return if repeatable {
                    Err(crate::sql::exec::concurrent_change(false))
                } else {
                    Ok(ResultRowLock::Skip)
                };
            };
            let Some(locked) = crate::sql::exec::lock_selected_row(
                storage,
                txid,
                slot,
                rowid,
                seen,
                clause.strength,
                clause.wait,
            )?
            else {
                return Ok(ResultRowLock::Skip);
            };
            let updated = matches!(locked, crate::sql::exec::LockedVersion::Updated(_));
            if !crate::sql::exec::locked_result_row_current(
                storage,
                txid,
                slot,
                rowid,
                seen,
                locked,
                clause.strength,
            )? {
                return Ok(ResultRowLock::Skip);
            }
            if updated && !repeatable {
                changed[table] = Some(slot);
            }
        }
    }
    Ok(if changed.iter().any(Option::is_some) {
        ResultRowLock::Changed
    } else {
        ResultRowLock::Current
    })
}

fn expand_select_record_calls<'a>(
    statement: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<&'a Select<'a>, SqlError> {
    if !statement.items.iter().any(|item| {
        matches!(item, SelectItem::RecordStar(Expr::Call { name, .. })
            if !name.eq_ignore_ascii_case("row"))
    }) {
        return Ok(statement);
    }
    let scope = statement
        .from
        .as_ref()
        .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, outer))
        .transpose()?;
    let schema = scope.as_ref().map(ScopeSchema);
    let empty = super::eval::NoColumns;
    let inner: &dyn ColumnLookup<'a> = match schema.as_ref() {
        Some(schema) => schema,
        None => &empty,
    };
    let row = Chained { inner, outer };
    let catalog = storage_catalog(storage, arena, txid);
    let columns = super::eval::RuntimeColumnTypes {
        row: &row,
        catalog: Some(&catalog),
    };
    let items =
        super::exec::expand_record_call_items(statement.items, &columns, storage, txid, arena)?;
    let mut expanded = *statement;
    expanded.items = items;
    arena
        .alloc(expanded)
        .map(|value| &*value)
        .map_err(|_| arena_full())
}

pub fn select_query<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    seq: Option<&dyn SequenceAccess>,
    responder: &mut Responder,
) -> Outcome {
    select_query_resumable(
        storage, txid, statement, arena, params, seq, None, None, responder,
    )
}

/// Enters the scan context of a query of one relation: its scan follows
/// the path PostgreSQL chooses for the query's ordering and row limit, and
/// stops when an ordered path has the rows its limit needs.
#[allow(clippy::too_many_arguments)]
fn enter_scan_context<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    params: &[Datum<'a>],
    resolved_columns: &dyn super::exec::ColTypeResolver,
    arena: &'a Arena,
) -> Result<Option<index_paths::ScanContextScope>, SqlError> {
    // A grouping of one table's columns, or a `DISTINCT` of them (planned
    // as that grouping), scans by the path its plan reads.
    let grouping = if statement.group_by.is_empty() {
        crate::sql::explain::distinct_as_grouping(statement, scope, arena)?
    } else {
        Some(statement)
    };
    if scope.n == 1
        && let Some(grouping) = grouping
        && statement
            .where_clause
            .is_none_or(|condition| !condition.contains_subquery())
        && let Some((shape, needed)) = crate::sql::explain::grouped_scan_context(
            storage,
            txid,
            grouping,
            statement.group_by.is_empty(),
            scope,
            from,
            resolved_columns,
            arena,
        )?
    {
        return Ok(Some(index_paths::enter_query(
            scope.slots[0],
            statement.where_clause,
            needed,
            Some(shape),
        )));
    }
    Ok(
        if scope.n == 1
            && statement
                .where_clause
                .is_none_or(|condition| !condition.contains_subquery())
            && from.joins.is_empty()
            && from.base.sample.is_none()
            && statement.group_by.is_empty()
            && !statement.distinct
            && statement.distinct_on.is_empty()
            && !statement
                .order_by
                .iter()
                .any(|order| expr_has_window(order.expression))
            && !has_set_returning_items(statement.items, storage, txid)
        {
            let aggregated = statement.having.is_some()
                || statement.items.iter().any(|item| match item {
                    SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
                        expr_has_aggregate(expression, storage, txid, resolved_columns)
                            .unwrap_or(true)
                    }
                    _ => false,
                });
            let windowed = statement.items.iter().any(|item| {
            matches!(item, SelectItem::Expr { expression, .. } if expr_has_window(expression))
        });
            let shape = if windowed {
                None
            } else if aggregated {
                Some(index_paths::QueryShape {
                    only: from.base.inheritance == crate::sql::ast::RelationInheritance::Only,
                    ..index_paths::QueryShape::default()
                })
            } else {
                Some(ordered_scan_shape(
                    storage, txid, statement, scope, from, params, arena,
                )?)
            };
            Some(index_paths::enter_query(
                scope.slots[0],
                statement.where_clause,
                streaming_pax_columns_ordered(
                    scope,
                    from,
                    statement.items,
                    statement.where_clause,
                    statement.order_by,
                )
                .selected_columns(0),
                shape,
            ))
        } else {
            None
        },
    )
}

fn ordered_scan_shape<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    params: &[Datum<'a>],
    arena: &'a Arena,
) -> Result<index_paths::QueryShape<'a>, SqlError> {
    let shape = index_paths::query_shape(
        storage,
        txid,
        scope,
        None,
        statement.items,
        statement.order_by,
        (statement.limit, statement.offset),
        statement.cursor_fraction,
        params,
        arena,
    )?;
    Ok(index_paths::QueryShape {
        stop_at_limit: statement.locking.is_empty(),
        only: from.base.inheritance == crate::sql::ast::RelationInheritance::Only,
        output: streaming_pax_columns_ordered(
            scope,
            from,
            statement.items,
            None,
            statement.order_by,
        )
        .selected_columns(0),
        ..shape
    })
}

fn select_scan_bounds<'a>(
    statement: &Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(u64, u64), SqlError> {
    Ok((
        super::exec::eval_offset_pub(statement.offset, arena, params, hooks, None)?,
        super::exec::eval_limit_pub(statement.limit, arena, params, hooks, None)?,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn select_query_resumable<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    seq: Option<&dyn SequenceAccess>,
    invocations: Option<&RoutineInvocationState>,
    statement_arena: Option<&Arena>,
    responder: &mut Responder,
) -> Outcome {
    let statement = match expand_select_record_calls(statement, storage, txid, arena, None)
        .and_then(|statement| pullup::pull_up_subqueries(statement, storage, txid, arena, None))
    {
        Ok(statement) => statement,
        Err(error) => return sql_fail(error),
    };
    let bound_catalog = storage_catalog(storage, arena, txid);
    let bound_queries = ProceduralSubqueries { storage, txid };
    let bound_hooks = crate::sql::eval::EvalHooks {
        catalog: Some(&bound_catalog),
        subquery_executor: Some(&bound_queries),
        sequences: seq,
        ..crate::sql::eval::NO_HOOKS
    };
    let from = statement
        .from
        .as_ref()
        .expect("FROM-less handled by caller");
    // Windows over a grouped query evaluate after GROUP BY / HAVING: rewrite
    // to the two-level form up front (before the result is described) and run
    // the rewritten statement instead.
    let has_window = statement.items.iter().any(|item| matches!(item,
        SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) if expr_has_window(expression)))
        || statement.order_by.iter().any(|key| expr_has_window(key.expression));
    let has_srf = has_project_set(statement.items, storage, txid);
    if has_window || has_srf {
        let analysis_scope = match QueryScope::resolve_schema(storage, from, txid, arena, None) {
            Ok(scope) => scope,
            Err(error) => return sql_fail(error),
        };
        let analysis_columns = CatalogScopeCols {
            scope: &analysis_scope,
            outer: None,
            storage,
            txid,
            arena,
        };
        let mut grouped_aggs = ArenaList::new(arena);
        for item in statement.items {
            if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item
                && let Err(e) = collect_grouped_aggs(
                    expression,
                    &mut grouped_aggs,
                    storage,
                    txid,
                    &analysis_columns,
                )
            {
                return sql_fail(e);
            }
        }
        for key in statement.order_by {
            if let Err(error) = collect_grouped_aggs(
                key.expression,
                &mut grouped_aggs,
                storage,
                txid,
                &analysis_columns,
            ) {
                return sql_fail(error);
            }
        }
        if statement.groups_rows() || !grouped_aggs.is_empty() {
            let rewritten = match rewrite_grouped_windows(
                statement,
                storage,
                txid,
                arena,
                Some(&analysis_scope),
                &analysis_columns,
            ) {
                Ok(r) => r,
                Err(e) => return sql_fail(e),
            };
            return select_query_resumable(
                storage,
                txid,
                rewritten,
                arena,
                params,
                seq,
                invocations,
                statement_arena,
                responder,
            );
        }
    }
    // A lone `min` or `max` of a foreign table reads the first row of an
    // ordered remote scan, as PostgreSQL's plan does.
    match crate::sql::foreign::deparse::minmax_subquery(storage, txid, statement, arena) {
        Ok(Some(rewritten)) => {
            return constant_select_resumable(
                storage,
                txid,
                rewritten,
                arena,
                params,
                seq,
                invocations,
                statement_arena,
                responder,
            );
        }
        Ok(None) => {}
        Err(error) => return sql_fail(error),
    }
    // `min` and `max` of a local table read the first row of each ordered
    // index scan when the planner prefers those InitPlans.
    match local_minmax_subquery(storage, txid, statement, arena) {
        Ok(Some(rewritten)) => {
            return constant_select_resumable(
                storage,
                txid,
                rewritten,
                arena,
                params,
                seq,
                invocations,
                statement_arena,
                responder,
            );
        }
        Ok(None) => {}
        Err(error) => return sql_fail(error),
    }
    // A query of one foreign table sends its shippable conditions, order and
    // limit to the server; the rest runs here over the rows it returns.
    let pushed = match crate::sql::foreign::deparse::plan_select(storage, txid, statement, arena) {
        Ok(pushed) => pushed,
        Err(error) => return sql_fail(error),
    };
    let statement = match &pushed {
        Some(plan) => match plan.local_statement(statement, arena) {
            Ok(local) => local,
            Err(error) => return sql_fail(error),
        },
        None => statement,
    };
    let from = statement
        .from
        .as_ref()
        .expect("FROM-less handled by caller");
    let folded_before_gate =
        QueryScope::has_top_level_gate(from, statement.where_clause, storage, txid);
    let statement = if folded_before_gate {
        let planned =
            QueryScope::resolve_schema(storage, from, txid, arena, None).and_then(|scope| {
                let statement =
                    resolve_group_ordinals(statement, Some(&scope), arena, storage, txid, None)?;
                check_key_types(statement, &scope, arena, storage, txid)?;
                check_select_types(statement, &scope, storage, txid, arena, None)?;
                fold_select_constants(statement, arena, storage, txid)
            });
        match planned {
            Ok(statement) => statement,
            Err(error) => return sql_fail(error),
        }
    } else {
        statement
    };
    let from = statement
        .from
        .as_ref()
        .expect("FROM-less handled by caller");
    // Limit evaluates its bounds before asking its child for the first row.
    // A zero limit starts neither the one-time filter nor its scan.
    let gated_bounds =
        if folded_before_gate && (statement.limit.is_some() || statement.offset.is_some()) {
            match select_scan_bounds(statement, arena, params, &bound_hooks) {
                Ok(bounds) => Some(bounds),
                Err(error) => return sql_fail(error),
            }
        } else {
            None
        };
    // Catalog relations (pg_catalog / information_schema) are synthesized and
    // registered as derived tables by resolve_exec, so they flow through the
    // general executor — joins, subqueries, aggregates, and ORDER BY included.
    let scope = if matches!(gated_bounds, Some((_, 0))) {
        QueryScope::resolve_schema(storage, from, txid, arena, None)
    } else {
        QueryScope::resolve_exec_pushed(
            storage,
            from,
            statement.where_clause,
            txid,
            arena,
            params,
            seq,
            None,
            pushed.as_ref(),
            true,
            Some(statement),
            true,
        )
    };
    let mut scope = match scope {
        Ok(s) => s,
        Err(e) => return sql_fail(e),
    };
    // A parenthesized join's query runs only when the join search does not
    // run the query's relations itself.
    let mut planned_join = index_paths::join_query::PlannedJoin::new();
    if scope.has_deferred_joins() {
        let planned = planned_join.get(storage, txid, statement, &scope, params, arena);
        match planned {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(error) = scope.run_deferred_joins(storage, txid, arena, params, seq) {
                    return sql_fail(error);
                }
                // The scope now reads the joins' rows: plan it anew.
                planned_join = index_paths::join_query::PlannedJoin::new();
            }
            Err(error) => return sql_fail(error),
        }
    }
    let scope = scope;
    let statement = match scope.select_after_gate(statement, arena) {
        Ok(statement) => statement,
        Err(error) => return sql_fail(error),
    };
    // Relation locks are part of planning, before RowDescription. The scan
    // path repeats this idempotently for nested/correlated execution, but a
    // top-level wait must not leak a partial wire response.
    let resolved_columns = CatalogScopeCols {
        scope: &scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    // The scan of one relation follows the path PostgreSQL chooses for the
    // query's ordering and row limit.
    let _scan_context = match enter_scan_context(
        storage,
        txid,
        statement,
        &scope,
        from,
        params,
        &resolved_columns,
        arena,
    ) {
        Ok(context) => context,
        Err(error) => return sql_fail(error),
    };
    let relation_mode = if statement.locking.is_empty() {
        crate::sql::ast::TableLockMode::AccessShare
    } else {
        crate::sql::ast::TableLockMode::RowShare
    };
    for table in 0..scope.n {
        if scope.derived[table].is_none()
            && let Err(error) = storage.lock_table(txid, scope.slots[table], relation_mode, false)
        {
            return sql_fail(error);
        }
    }
    // A GROUP BY position names a select-list column; resolve it before
    // anything reads the grouping keys.
    let statement =
        match resolve_group_ordinals(statement, Some(&scope), arena, storage, txid, None) {
            Ok(s) => s,
            Err(e) => return sql_fail(e),
        };
    if let Err(e) = check_key_types(statement, &scope, arena, storage, txid) {
        return sql_fail(e);
    }

    // Subqueries first (uncorrelated, evaluated once).
    let n_items = statement.items.len();
    let n_order = statement.order_by.len();
    let n_group = statement.group_by.len();
    let sub_exprs = match arena
        .alloc_slice_with(4 + n_items + n_order + n_group + 2 * scope.n, |_| {
            Option::<&Expr>::None
        }) {
        Ok(s) => s,
        Err(_) => return sql_fail(arena_full()),
    };
    sub_exprs[0] = statement.where_clause;
    sub_exprs[1] = statement.having;
    for (i, item) in statement.items.iter().enumerate() {
        if let SelectItem::Expr { expression, .. } = item {
            sub_exprs[4 + i] = Some(expression);
        }
    }
    // ORDER BY expressions may carry (correlated) subqueries too; a bare
    // ordinal resolves to a select item already covered above.
    for (i, ob) in statement.order_by.iter().enumerate() {
        if !matches!(ob.expression, Expr::Int(_)) {
            sub_exprs[4 + n_items + i] = Some(ob.expression);
        }
    }
    // Grouping keys may carry subqueries too, as may a bare ordinal's item.
    for (i, key) in statement.group_by.iter().enumerate() {
        if !matches!(key, Expr::Int(_)) {
            sub_exprs[4 + n_items + n_order + i] = Some(key);
        }
    }
    let sample_start = 4 + n_items + n_order + n_group;
    collect_table_sample_expressions(from, &mut sub_exprs[sample_start..]);
    // Uncorrelated subqueries are evaluated once; correlated ones are deferred
    // and re-evaluated per outer row during the scan.
    // A join condition's correlated subquery runs for each pair of rows.
    let join_subqueries = ProceduralSubqueries { storage, txid };
    let row_types = ScopeSchema(&scope);
    let outer_subs = match prepare_outer_subqueries(
        sub_exprs,
        statement.from.as_ref(),
        storage,
        txid,
        arena,
        params,
        None,
        &row_types,
        seq,
    ) {
        Ok(s) => s,
        Err(e) => return sql_fail(e),
    };
    let correlated = outer_subs.correlated;
    let where_correlated = match correlated_in_expression(statement.where_clause, correlated, arena)
    {
        Ok(selected) => selected,
        Err(error) => return sql_fail(error),
    };
    let catalog = StorageCatalog {
        storage,
        routine_workspace: arena,
        txid,
        invocations,
        statement_arena,
    };
    let hooks = EvalHooks {
        group: None,
        aggs: None,
        subs: Some(&outer_subs.base),
        subquery_executor: Some(&join_subqueries),
        windows: None,
        catalog: Some(&catalog),
        srf_index: None,
        project_sets: None,
        sequences: seq,
        merge_action: None,
    };

    if !folded_before_gate
        && let Err(error) = check_select_types(statement, &scope, storage, txid, arena, None)
    {
        return sql_fail(error);
    }

    // Constant folding runs after type analysis, matching PostgreSQL's
    // analyze-then-plan order: `min(boolean)` errors before `1/0` folds.
    let statement = if folded_before_gate {
        statement
    } else {
        match fold_select_constants(statement, arena, storage, txid) {
            Ok(statement) => statement,
            Err(e) => return sql_fail(e),
        }
    };
    // The scans read the folded join conditions.
    let from = statement
        .from
        .as_ref()
        .expect("FROM-less handled by caller");

    // Result description.
    let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
    let n_cols = match describe_scope_items(
        statement.items,
        &scope,
        None,
        storage,
        txid,
        arena,
        &mut columns,
        crate::sql::exec::DescriptionTarget::Sql,
    ) {
        Ok(n) => n,
        Err(e) => return sql_fail(e),
    };
    if let Err(e) = patch_array_subquery_field_types(
        statement.items,
        Some(&scope),
        storage,
        txid,
        arena,
        &mut columns[..n_cols],
    ) {
        return sql_fail(e);
    }
    if let Err(error) = patch_param_column_types(
        statement.items,
        Some(&scope),
        params,
        storage,
        txid,
        arena,
        &mut columns[..n_cols],
    ) {
        return sql_fail(error);
    }
    if let Err(error) = crate::sql::exec::DescriptionTarget::Wire.finish(
        &mut columns[..n_cols],
        Some(storage),
        txid,
    ) {
        return sql_fail(error);
    }
    responder.row_description(&columns[..n_cols])?;

    let (offset, limit) = match gated_bounds {
        Some(bounds) => bounds,
        None => match select_scan_bounds(statement, arena, params, &bound_hooks) {
            Ok(bounds) => bounds,
            Err(error) => return sql_fail(error),
        },
    };

    // LIMIT 0 returns no rows without scanning or projecting anything, as
    // PostgreSQL does — so a per-row error in an unreturned row does not
    // surface (constant errors already surfaced via the plan-time check).
    if limit == 0 {
        // The limit runs and reads nothing.
        let _limit = instrument::node(instrument::Role::Limit).start();
        if let Err(error) = scan::validate_materialized_view_reads(
            storage,
            &scope,
            statement.where_clause,
            arena,
            txid,
        ) {
            return sql_fail(error);
        }
        responder.command_complete("SELECT 0")?;
        return sql_ok();
    }

    // Window functions? They run over materialized rows before ORDER BY/LIMIT.
    // An ORDER BY key may be a window function without the select list holding
    // one (`ORDER BY rank() OVER (...)`), so it counts toward the decision.
    let mut win_nodes = ArenaList::new(arena);
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item
            && let Err(e) =
                collect_windows(expression, &mut win_nodes, storage, txid, &resolved_columns)
        {
            return sql_fail(e);
        }
    }
    for ob in statement.order_by {
        if let Err(e) = collect_windows(
            ob.expression,
            &mut win_nodes,
            storage,
            txid,
            &resolved_columns,
        ) {
            return sql_fail(e);
        }
    }
    if !win_nodes.is_empty() {
        return window_select(
            storage,
            txid,
            statement,
            from,
            &scope,
            win_nodes.as_slice(),
            &hooks,
            correlated,
            &outer_subs.base,
            arena,
            params,
            limit,
            offset,
            responder,
        );
    }

    // Aggregates / GROUP BY?
    let mut agg_nodes = ArenaList::new(arena);
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item
            && let Err(e) =
                collect_aggs(expression, &mut agg_nodes, storage, txid, &resolved_columns)
        {
            return sql_fail(e);
        }
    }
    if let Some(h) = statement.having
        && let Err(e) = collect_aggs(h, &mut agg_nodes, storage, txid, &resolved_columns)
    {
        return sql_fail(e);
    }
    for ob in statement.order_by {
        if let Err(e) = collect_aggs(
            ob.expression,
            &mut agg_nodes,
            storage,
            txid,
            &resolved_columns,
        ) {
            return sql_fail(e);
        }
    }
    if !agg_nodes.is_empty() || statement.groups_rows() {
        return grouped_select(
            storage,
            &scope,
            from,
            txid,
            statement,
            agg_nodes.as_slice(),
            arena,
            params,
            &hooks,
            correlated,
            limit,
            offset,
            responder,
        );
    }

    // Locking queries make a complete lock-acquisition pass before emitting
    // any wire output. Materialization gives that pass a rewindable row set,
    // including for queries that would otherwise stream.
    let needs_materialize =
        statement.distinct || !statement.order_by.is_empty() || !statement.locking.is_empty();
    if !needs_materialize {
        // Stream.
        let mut emitted = 0u64;
        let mut skipped = 0u64;
        let mut wire_full = false;
        let mut wire_result: Result<(), WireFull> = Ok(());
        // The scan applies only error-safe WHERE conjuncts independent of
        // correlated subqueries. The complete predicate still runs per row
        // against merged hooks after those subqueries have been evaluated.
        let where_in_scan =
            match correlated_scan_conjuncts(statement.where_clause, where_correlated, arena) {
                Ok(predicate) => predicate,
                Err(error) => return sql_fail(error),
            };
        // A set-returning `_pg_expandarray(array)` expands each row into one output
        // row per array element.
        let srf_call = find_srf(statement.items);
        let projection_has_project_set = has_project_set(statement.items, storage, txid);
        // This stream is the only path whose projection is consumed directly
        // from the scan callback. Its complete row demand is therefore known
        // here: projection expressions plus the complete WHERE. Every other
        // scan path retains full rows until it proves an equivalent contract.
        let pax_columns =
            streaming_pax_columns(&scope, from, statement.items, statement.where_clause);
        let stages = instrument::Stages::current();
        let _stages = stages.start();
        let scan_output = instrument::ScanOutput::current(scope.n);
        let scan = join_exec::scan_statement_source(
            statement,
            true,
            storage,
            &scope,
            from,
            txid,
            where_in_scan,
            arena,
            params,
            &hooks,
            None,
            pax_columns,
            &planned_join,
            &mut |row| {
                if emitted >= limit {
                    return Ok(false);
                }
                if !where_correlated.is_empty()
                    && !correlated_where_passes(
                        &outer_subs.base,
                        statement.where_clause,
                        row,
                        None,
                        arena,
                        params,
                        &hooks,
                    )?
                {
                    scan_output.refiltered();
                    return Ok(true);
                }
                // The row's correlated subqueries run as its expressions
                // reach them.
                let _row_binding = subquery::bind_correlated_row(&outer_subs.base, row, None);
                let row_hooks = &hooks;
                // Number of output rows this source row yields (1, unless an
                // `_pg_expandarray` expands it per array element).
                let project_set = if projection_has_project_set {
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
                    srf::ProjectSet::single()
                };
                // The rows `OFFSET` skips are projected too, as PostgreSQL's
                // `Limit` discards them only after its input formed them.
                for k in 1..=project_set.calls() {
                    if emitted >= limit {
                        break;
                    }
                    let srf_hooks;
                    let use_hooks: &EvalHooks = if srf_call.is_some() || project_set.any {
                        srf_hooks = EvalHooks {
                            srf_index: Some(k),
                            project_sets: Some(project_set.values),
                            ..*row_hooks
                        };
                        &srf_hooks
                    } else {
                        row_hooks
                    };
                    let mut projected = [Datum::Null; MAX_PROJ];
                    let n = project_row(
                        statement.items,
                        &scope,
                        row,
                        arena,
                        params,
                        use_hooks,
                        &mut projected,
                        None,
                    )?;
                    if !project_set.returns_row(k) {
                        break;
                    }
                    if skipped < offset {
                        skipped += 1;
                        continue;
                    }
                    match emit_data_row(storage, txid, arena, responder, &projected[..n]) {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => return Err(error),
                        Err(wire) => {
                            wire_full = true;
                            wire_result = Err(wire);
                            return Ok(false);
                        }
                    }
                    emitted += 1;
                    stages.limit.row();
                }
                // A limit stops reading once it has its rows.
                Ok(emitted < limit)
            },
        );
        if wire_full {
            return Err(WireFull);
        }
        if let Err(e) = scan {
            return sql_fail(e);
        }
        let tag = stack_format!(48, "SELECT {}", emitted);
        responder.command_complete(tag.as_str())?;
        return sql_ok();
    }

    // Materialize: visible columns + hidden ORDER BY keys (set-returning
    // functions expand inside the materializer).
    materialized_select(
        storage,
        &scope,
        from,
        txid,
        statement,
        arena,
        params,
        &hooks,
        correlated,
        &outer_subs.base,
        limit,
        offset,
        responder,
    )
}

/// Rewrites a FROM-less SELECT to read from a one-row derived table, so the
/// scanning path can run it. The virtual row a FROM-less SELECT already has is
/// spelled out as `(SELECT 1)`; nothing in the select list refers to it.
fn over_one_row<'a>(
    statement: &'a Select<'a>,
    arena: &'a Arena,
) -> Result<&'a Select<'a>, SqlError> {
    let one = arena.alloc(Expr::Int(1)).map_err(|_| arena_full())?;
    let items = arena
        .alloc_slice_copy(&[SelectItem::Expr {
            expression: one,
            alias: None,
        }])
        .map_err(|_| arena_full())?;
    let inner = Select {
        items,
        from: None,
        ..*statement
    };
    // The inner select carries only the row; every clause stays outside.
    let inner = Select {
        distinct: false,
        distinct_on: &[],
        windows: &[],
        where_clause: None,
        group_by: &[],
        grouping_sets: &[],
        having: None,
        order_by: &[],
        limit: None,
        offset: None,
        with_ties: false,
        with: &[],
        set_body: None,
        ..inner
    };
    let inner = &*arena.alloc(inner).map_err(|_| arena_full())?;
    let from = FromClause {
        base: TableRef {
            schema: None,
            table: "",
            alias: Some("?onerow"),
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
    Ok(&*arena
        .alloc(Select {
            from: Some(from),
            ..*statement
        })
        .map_err(|_| arena_full())?)
}

/// PostgreSQL's analysis requires a boolean `WHERE` or `HAVING` condition.
fn check_condition_type<'a>(
    clause: &str,
    w: &'a Expr<'a>,
    columns: &dyn super::exec::ColTypeResolver,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let (oid, _) = super::exec::infer_type_res(w, columns)?;
    let catalog = storage_catalog(storage, arena, txid);
    let boolean = oid == super::types::oid::BOOL
        || oid == super::types::oid::UNKNOWN
        || catalog.domain_base_type(oid) == Some(ColType::Bool);
    if !boolean {
        let type_name = match ColType::from_oid(oid) {
            Some(ctype) => ctype.name(),
            None => catalog.type_name(oid, arena)?.unwrap_or("unknown"),
        };
        return Err(crate::sql::error_position::at_expression(
            sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "argument of {} must be type boolean, not type {}",
                clause,
                type_name
            ),
            w,
        ));
    }
    if let Expr::Str(text) = w {
        super::eval::parse_bool(text)
            .map_err(|error| crate::sql::error_position::at_subject(error, text))?;
    }
    Ok(())
}

/// A rewrite rule's WHERE condition is checked as a query's WHERE clause:
/// its constant operands convert and its type is boolean.
pub(crate) fn check_rule_condition_type<'a>(
    condition: &'a Expr<'a>,
    columns: &dyn super::exec::ColTypeResolver,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    check_literal_operands_typed(
        condition,
        &|other| {
            super::exec::infer_type_res(other, columns)
                .ok()
                .and_then(|(oid, _)| ColType::from_oid(oid))
        },
        storage,
        txid,
        arena,
    )?;
    check_condition_type("WHERE", condition, columns, storage, txid, arena)
}

/// The first aggregate call in `expression`, outside its subqueries.
pub(crate) fn first_aggregate<'a>(
    expression: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    columns: &dyn super::exec::ColTypeResolver,
    arena: &'a Arena,
) -> Result<Option<&'a Expr<'a>>, SqlError> {
    let mut nodes = ArenaList::new(arena);
    collect_aggs(expression, &mut nodes, storage, txid, columns)?;
    Ok(nodes.as_slice().first().map(|(_, aggregate)| *aggregate))
}

/// Parse analysis of a FROM-less `SELECT` without running it: its literal
/// operands and subqueries, its `WHERE` type and its keys, as `PREPARE`
/// checks them. Constant folding errors
/// (`1/0`) wait for the planning of each execution.
fn analyse_fromless_select<'a>(
    statement: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    if statement.from.is_some() || statement.set_body.is_some() {
        return Ok(());
    }
    let columns = super::exec::CatalogCols {
        remote_ctid: false,
        definition: None,
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    // Analysis converts the literal operands of each output, then of the
    // condition, analysing each one's subqueries as it reaches them.
    let infer = |other: &'a Expr<'a>| {
        super::exec::infer_type_res(other, &columns)
            .ok()
            .and_then(|(oid, _)| ColType::from_oid(oid))
    };
    let row = super::eval::NoColumns;
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
            check_literal_operands_typed(expression, &infer, storage, txid, arena)?;
            analyse_sublinks(expression, storage, txid, arena, &row)?;
        }
    }
    if let Some(condition) = statement.where_clause {
        check_literal_operands_typed(condition, &infer, storage, txid, arena)?;
        check_condition_type("WHERE", condition, &columns, storage, txid, arena)?;
        analyse_sublinks(condition, storage, txid, arena, &row)?;
    }
    for expression in statement
        .group_by
        .iter()
        .copied()
        .chain(statement.having)
        .chain(statement.order_by.iter().map(|key| key.expression))
    {
        analyse_sublinks(expression, storage, txid, arena, &row)?;
    }
    check_fromless_keys(statement, &columns, storage, txid, arena)
}

/// The ORDER BY and DISTINCT ON keys of a query without FROM: output
/// positions or expressions over no columns, checked as PostgreSQL's
/// analysis checks them.
fn check_fromless_keys<'a>(
    statement: &'a Select<'a>,
    columns: &dyn super::exec::ColTypeResolver,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let mut order = [&Expr::Null; MAX_PROJ];
    let mut on = [&Expr::Null; MAX_PROJ];
    if statement.order_by.len() > MAX_PROJ || statement.distinct_on.len() > MAX_PROJ {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "a query without FROM can have at most {} ORDER BY or DISTINCT ON keys",
            MAX_PROJ
        ));
    }
    for (slot, key) in order.iter_mut().zip(statement.order_by) {
        *slot = resolve_position_target(
            key.expression,
            statement.items,
            None,
            arena,
            storage,
            txid,
            "ORDER BY",
            None,
        )?;
        super::exec::infer_type_res(slot, columns)?;
    }
    for (slot, key) in on.iter_mut().zip(statement.distinct_on) {
        *slot = resolve_position_target(
            key,
            statement.items,
            None,
            arena,
            storage,
            txid,
            "DISTINCT ON",
            None,
        )?;
        super::exec::infer_type_res(slot, columns)?;
    }
    if !statement.order_by.is_empty() && !statement.distinct_on.is_empty() {
        materialize::check_distinct_on_order(
            &order[..statement.order_by.len()],
            &on[..statement.distinct_on.len()],
            statement.distinct_on,
        )?;
    }
    Ok(())
}

/// Admit the virtual input row once before scalar projection or set expansion.
/// Both wire results and INSERT/function row sources use this boundary.
fn prepare_fromless_projection<'a, R: ColumnLookup<'a>>(
    statement: &'a Select<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &R,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<srf::ProjectSet<'a>, SqlError> {
    // PostgreSQL checks the plan's functions before its filter runs.
    let items = statement.items.iter().filter_map(|item| match item {
        SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
            Some(*expression)
        }
        _ => None,
    });
    for expression in items.chain(statement.where_clause) {
        super::eval::require_expression_builtin_execute(expression, row, hooks)?;
    }
    if let Some(predicate) = statement.where_clause
        && (!scan::rowless_one_time_filter_passes(Some(predicate), arena, params, hooks)?
            || !where_passes(predicate, arena, params, row, hooks)?)
    {
        return Ok(srf::ProjectSet::empty());
    }
    instrument::node(instrument::Role::Result).row();
    prepare_project_set(statement.items, storage, txid, arena, params, row, hooks)
}

/// FROM-less `SELECT` (one virtual row, no columns). Item and WHERE
/// expressions may still contain subqueries — always uncorrelated here, since
/// there is no outer row to reference — so they are prepared once and injected
/// by node identity, exactly as the table path does.
pub fn constant_select<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    seq: Option<&dyn SequenceAccess>,
    responder: &mut Responder,
) -> Outcome {
    constant_select_resumable(
        storage, txid, statement, arena, params, seq, None, None, responder,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn constant_select_resumable<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    seq: Option<&dyn SequenceAccess>,
    invocations: Option<&RoutineInvocationState>,
    statement_arena: Option<&Arena>,
    responder: &mut Responder,
) -> Outcome {
    let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
    let n = match describe_catalog_items(
        statement.items,
        None,
        storage,
        txid,
        arena,
        &mut columns,
        crate::sql::exec::DescriptionTarget::Sql,
    ) {
        Ok(count) => count,
        Err(error) => return sql_fail(error),
    };
    // Analysis errors point into the statement as written, before its
    // record calls expand and its constants fold.
    let written = statement;
    let statement = match expand_select_record_calls(statement, storage, txid, arena, None) {
        Ok(statement) => statement,
        Err(error) => return sql_fail(error),
    };
    let bound_catalog = storage_catalog(storage, arena, txid);
    let bound_queries = ProceduralSubqueries { storage, txid };
    let bound_hooks = crate::sql::eval::EvalHooks {
        catalog: Some(&bound_catalog),
        subquery_executor: Some(&bound_queries),
        sequences: seq,
        ..crate::sql::eval::NO_HOOKS
    };

    let resolved_columns = super::exec::CatalogCols {
        remote_ctid: false,
        definition: None,
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    if let Some(w) = statement.where_clause
        && let Err(error) =
            check_condition_type("WHERE", w, &resolved_columns, storage, txid, arena)
    {
        return sql_fail(error);
    }
    if let Err(error) = check_fromless_keys(statement, &resolved_columns, storage, txid, arena) {
        return sql_fail(error);
    }
    // Analysis checks an aggregate's keys at the arguments as written, before
    // the planner folds them.
    let constant_type = |e: &Expr| {
        super::exec::infer_type_res(e, &resolved_columns)
            .ok()
            .and_then(|(oid, _)| ColType::from_oid(oid))
    };
    for expression in aggregate_bearing_expressions(statement) {
        if let Err(e) = check_aggregate_key_types(expression, &constant_type) {
            return sql_fail(e);
        }
    }
    let statement = match fold_select_constants(statement, arena, storage, txid) {
        Ok(statement) => statement,
        Err(e) => return sql_fail(e),
    };
    for expression in statement
        .items
        .iter()
        .filter_map(|item| match item {
            SelectItem::Expr { expression, .. } => Some(*expression),
            _ => None,
        })
        .chain(statement.where_clause)
    {
        if let Err(error) =
            subquery::check_subquery_literals(expression, None, storage, txid, arena)
        {
            return sql_fail(error);
        }
    }
    // DISTINCT compares whole rows with each type's default equality.
    if statement.distinct
        && statement.distinct_on.is_empty()
        && let Some((index, ctype)) = columns[..n]
            .iter()
            .enumerate()
            .filter_map(|(index, column)| Some((index, ColType::from_oid(column.type_oid)?)))
            .find(|(_, ctype)| !ctype.has_default_equality())
    {
        let error = sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "could not identify an equality operator for type {}",
            ctype.name()
        );
        return sql_fail(match written.items.get(index) {
            Some(SelectItem::Expr { expression, .. }) => {
                crate::sql::error_position::at_expression(error, expression)
            }
            _ => error,
        });
    }
    // A window function needs rows to compute over, and this path has no scan
    // to give it. A FROM-less SELECT is exactly one row, though, so it can be
    // written as a one-row derived table and handed to the ordinary path —
    // which already knows about partitions, frames and every window function
    // there is. Teaching this path any of that would be a second copy.
    let mut win_probe = ArenaList::new(arena);
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item
            && let Err(e) =
                collect_windows(expression, &mut win_probe, storage, txid, &resolved_columns)
        {
            return sql_fail(e);
        }
    }
    if !win_probe.is_empty() {
        return match over_one_row(statement, arena) {
            Ok(wrapped) => select_query_resumable(
                storage,
                txid,
                wrapped,
                arena,
                params,
                seq,
                invocations,
                statement_arena,
                responder,
            ),
            Err(e) => sql_fail(e),
        };
    }
    // A GROUP BY position names a select-list column here too — a FROM-less
    // select has no scope, but its positions resolve against the items alone.
    let statement = match resolve_group_ordinals(statement, None, arena, storage, txid, None) {
        Ok(s) => s,
        Err(e) => return sql_fail(e),
    };
    let mut sub_exprs: [Option<&Expr>; 1 + MAX_PROJ] = [None; 1 + MAX_PROJ];
    sub_exprs[0] = statement.where_clause;
    for (i, item) in statement.items.iter().enumerate() {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
            sub_exprs[1 + i] = Some(expression);
        }
    }
    let subs = match prepare_subqueries(
        &sub_exprs,
        storage,
        txid,
        arena,
        params,
        SUBQUERY_DEPTH,
        None,
        seq,
    ) {
        Ok(s) => s,
        Err(e) => return sql_fail(e),
    };
    if let Err(e) = patch_array_subquery_field_types(
        statement.items,
        None,
        storage,
        txid,
        arena,
        &mut columns[..n],
    ) {
        return sql_fail(e);
    }
    if let Err(error) = patch_param_column_types(
        statement.items,
        None,
        params,
        storage,
        txid,
        arena,
        &mut columns[..n],
    ) {
        return sql_fail(error);
    }
    if let Err(error) =
        crate::sql::exec::DescriptionTarget::Wire.finish(&mut columns[..n], Some(storage), txid)
    {
        return sql_fail(error);
    }
    let catalog = StorageCatalog {
        storage,
        routine_workspace: arena,
        txid,
        invocations,
        statement_arena,
    };
    let hooks = EvalHooks {
        group: None,
        aggs: None,
        subs: Some(&subs),
        subquery_executor: None,
        windows: None,
        catalog: Some(&catalog),
        srf_index: None,
        project_sets: None,
        sequences: seq,
        merge_action: None,
    };

    // EXPLAIN ANALYZE's nodes: the one-row `Result`, the stages above it
    // and a `ProjectSet` expanding set-returning calls.
    let mut stages = instrument::Stages::current();
    // A `LIMIT 0` never runs the projection below it.
    let projected = core::mem::replace(&mut stages.project_set, instrument::Node::NONE);
    let _stages = stages.start();
    let result_node = instrument::node(instrument::Role::Result);
    // Aggregates (or GROUP BY / HAVING) without FROM: PostgreSQL aggregates
    // over one virtual input row (zero when WHERE is false) and emits at most
    // one output row.
    let mut agg_nodes = ArenaList::new(arena);
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item
            && let Err(e) =
                collect_aggs(expression, &mut agg_nodes, storage, txid, &resolved_columns)
        {
            return sql_fail(e);
        }
    }
    if let Some(h) = statement.having
        && let Err(e) = collect_aggs(h, &mut agg_nodes, storage, txid, &resolved_columns)
    {
        return sql_fail(e);
    }
    for ob in statement.order_by {
        if let Err(e) = collect_aggs(
            ob.expression,
            &mut agg_nodes,
            storage,
            txid,
            &resolved_columns,
        ) {
            return sql_fail(e);
        }
    }
    if !agg_nodes.is_empty() || statement.groups_rows() {
        if has_project_set(statement.items, storage, txid) {
            // The set-returning function expands after aggregation: rewrite
            // to the two-level form (aggregates in a derived table) and run
            // through the FROM executor.
            let rewritten = match rewrite_grouped_windows(
                statement,
                storage,
                txid,
                arena,
                None,
                &resolved_columns,
            ) {
                Ok(r) => r,
                Err(e) => return sql_fail(e),
            };
            return select_query_resumable(
                storage,
                txid,
                rewritten,
                arena,
                params,
                seq,
                invocations,
                statement_arena,
                responder,
            );
        }
        responder.row_description(&columns[..n])?;
        let _result = result_node.start();
        let _projected = projected.start();
        let hook_data = match fromless_aggregate_hooks(
            statement,
            agg_nodes.as_slice(),
            storage,
            txid,
            arena,
            params,
            &super::eval::NoColumns,
            &hooks,
        ) {
            Ok(d) => d,
            Err(e) => return sql_fail(e),
        };
        let mut rows = 0u64;
        if let Some((ptrs, values)) = hook_data {
            let agg_hooks = EvalHooks {
                aggs: Some((ptrs, values)),
                ..hooks
            };
            let mut vals = [Datum::Null; MAX_PROJ];
            for (i, item) in statement.items.iter().enumerate() {
                let SelectItem::Expr { expression, .. } = item else {
                    unreachable!("wildcard rejected by describe_items");
                };
                match eval_full(
                    expression,
                    arena,
                    params,
                    &super::eval::NoColumns,
                    &agg_hooks,
                ) {
                    Ok(v) => vals[i] = v,
                    Err(e) => return sql_fail(e),
                }
            }
            match emit_data_row(
                storage,
                txid,
                arena,
                responder,
                &vals[..statement.items.len()],
            ) {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return sql_fail(error),
                Err(wire) => return Err(wire),
            }
            stages.limit.row();
            rows = 1;
        }
        let tag = stack_format!(48, "SELECT {}", rows);
        responder.command_complete(tag.as_str())?;
        return sql_ok();
    }

    // A set-returning function in the select list expands the single virtual
    // row into one output row per element/value.
    let srf_call = find_srf(statement.items);
    responder.row_description(&columns[..n])?;
    // Resolve ORDER BY targets against the select list: ordinals and output
    // names/expressions bind to an item (whose computed value is the key —
    // a set-returning item cannot re-evaluate outside its hook); anything
    // else evaluates per output row.
    // Each item occupies `col_start[i]..col_start[i+1]` output columns; a
    // `(record).*` item expands to several, everything else to one. `width` is
    // the true visible column count (matching the row description).
    let mut col_start = [0usize; MAX_PROJ + 1];
    {
        let mut col = 0usize;
        for (i, item) in statement.items.iter().enumerate() {
            col_start[i] = col;
            col += match item {
                SelectItem::RecordStar(_) => {
                    let mut described = [ColDesc::new("", 0, 0); MAX_PROJ];
                    match super::exec::describe_items(
                        core::slice::from_ref(item),
                        None,
                        None,
                        Some(storage),
                        txid,
                        arena,
                        &mut described,
                        crate::sql::exec::DescriptionTarget::Wire,
                    ) {
                        Ok(width) => width,
                        Err(error) => return sql_fail(error),
                    }
                }
                _ => 1,
            };
        }
        col_start[statement.items.len()] = col;
    }
    let width = col_start[statement.items.len()];
    let n_order = statement.order_by.len();
    let mut order_item: [Option<usize>; MAX_PROJ] = [None; MAX_PROJ];
    for (j, ob) in statement.order_by.iter().enumerate() {
        if let Expr::Int(pos) = ob.expression {
            if *pos < 1 || *pos as usize > width {
                return sql_fail(sql_err!(
                    sqlstate::INVALID_COLUMN_REFERENCE,
                    "ORDER BY position {} is not in select list",
                    pos
                ));
            }
            order_item[j] = Some(*pos as usize - 1);
            continue;
        }
        // A non-ordinal key binds to the (single-column) item whose expression
        // or output name it matches; record-star items never match by name.
        order_item[j] = statement
            .items
            .iter()
            .position(|item| {
                matches!(item, SelectItem::Expr { expression, alias }
                if **expression == *ob.expression
                    || matches!(ob.expression, Expr::Column { qualifier: None, name }
                        if *name == alias.unwrap_or(super::exec::derived_name(expression))))
            })
            .map(|i| col_start[i]);
        if statement.distinct && order_item[j].is_none() {
            return sql_fail(distinct_order_key_missing(
                written
                    .order_by
                    .get(j)
                    .map_or(ob.expression, |key| key.expression),
            ));
        }
    }
    // Sorting one row still needs each key type's ordering operator.
    for (j, ob) in statement.order_by.iter().enumerate() {
        let key_type = match order_item[j] {
            Some(column) => columns.get(column).map(|column| column.type_oid),
            None => super::exec::infer_type_res(ob.expression, &resolved_columns)
                .ok()
                .map(|(type_oid, _)| type_oid),
        };
        if let Some(ctype) = key_type.and_then(ColType::from_oid)
            && !ctype.has_builtin_ordering()
        {
            return sql_fail(crate::sql::error_position::at_expression(
                crate::sql::error_position::missing_ordering_operator(&ctype.name()),
                written
                    .order_by
                    .get(j)
                    .map_or(ob.expression, |key| key.expression),
            ));
        }
    }

    let offset =
        match super::exec::eval_offset_pub(statement.offset, arena, params, &bound_hooks, None) {
            Ok(o) => o,
            Err(e) => return sql_fail(e),
        };
    let limit =
        match super::exec::eval_limit_pub(statement.limit, arena, params, &bound_hooks, None) {
            Ok(l) => l,
            Err(e) => return sql_fail(e),
        };
    let _result = (limit != 0).then(|| result_node.start());
    let _projected = (limit != 0).then(|| projected.start());
    let project_set = if limit == 0 {
        srf::ProjectSet::empty()
    } else {
        match prepare_fromless_projection(
            statement,
            storage,
            txid,
            arena,
            params,
            &super::eval::NoColumns,
            &hooks,
        ) {
            Ok(project_set) => project_set,
            Err(error) => return sql_fail(error),
        }
    };

    // Materialize every output row (visible values + hidden sort keys).
    let mut n_rows = 0usize;
    let max_rows = project_set.count;
    let empty: &[u8] = &[];
    let encoded = match arena.alloc_slice_with(max_rows, |_| empty) {
        Ok(e) => e,
        Err(_) => return sql_fail(arena_full()),
    };
    for k in 1..=project_set.calls() {
        let khooks = if srf_call.is_some() || project_set.any {
            EvalHooks {
                srf_index: Some(k),
                project_sets: Some(project_set.values),
                ..hooks
            }
        } else {
            hooks
        };
        let mut values = [Datum::Null; MAX_PROJ + MAX_PROJ];
        for (i, item) in statement.items.iter().enumerate() {
            match item {
                SelectItem::Expr { expression, .. } => {
                    match eval_full(expression, arena, params, &super::eval::NoColumns, &khooks) {
                        Ok(v) => values[col_start[i]] = v,
                        Err(e) => return sql_fail(e),
                    }
                }
                SelectItem::RecordStar(base) => {
                    match super::eval::record_star_expand(
                        base,
                        arena,
                        params,
                        &super::eval::NoColumns,
                        &khooks,
                    ) {
                        Ok(fields) => {
                            for (k, f) in fields.iter().enumerate() {
                                values[col_start[i] + k] = f.value;
                            }
                        }
                        Err(e) => return sql_fail(e),
                    }
                }
                _ => unreachable!("wildcard rejected by describe_items in a FROM-less select"),
            }
        }
        for (j, ob) in statement.order_by.iter().enumerate() {
            values[width + j] = match order_item[j] {
                Some(i) => values[i],
                None => {
                    match eval_full(
                        ob.expression,
                        arena,
                        params,
                        &super::eval::NoColumns,
                        &khooks,
                    ) {
                        Ok(v) => v,
                        Err(e) => return sql_fail(e),
                    }
                }
            };
        }
        if !project_set.returns_row(k) {
            break;
        }
        encoded[n_rows] = match super::exec::encode_projected_pub(&values[..width + n_order], arena)
        {
            Ok(b) => b,
            Err(e) => return sql_fail(e),
        };
        n_rows += 1;
    }
    let out_rows = &mut encoded[..n_rows];

    let mut live = out_rows.len();
    if statement.distinct {
        if let Err(error) = group::record_distinct_hash_memory(
            stages.unique,
            &[out_rows],
            width,
            storage,
            txid,
            arena,
        ) {
            return sql_fail(error);
        }
        live = match super::exec::sort_dedup_projected(storage, txid, out_rows, width) {
            Ok(live) => live,
            Err(error) => return sql_fail(error),
        };
        stages.unique.rows(live as u64);
    }
    let out_rows = &mut out_rows[..live];
    let mut order_collations = [super::ast::Collation::None; MAX_PROJ];
    for (index, order) in statement.order_by.iter().enumerate() {
        let expression = order_item[index]
            .and_then(|item| match statement.items[item] {
                SelectItem::Expr { expression, .. } => Some(expression),
                _ => None,
            })
            .unwrap_or(order.expression);
        let catalog = storage_catalog(storage, arena, txid);
        order_collations[index] = match resolved_expression_collation(
            expression,
            &super::eval::NoColumns,
            Some(&catalog),
        ) {
            Ok(collation) => collation,
            Err(error) => return sql_fail(error),
        };
    }
    if n_order > 0 {
        for row in out_rows.iter() {
            for (index, &collation) in order_collations.iter().enumerate().take(n_order) {
                if let Err(error) = storage.validate_text_collation(
                    collation,
                    &super::exec::decode_projected_pub(row, width + index),
                ) {
                    return sql_fail(error);
                }
            }
        }
        let compare = |a: &&[u8], b: &&[u8]| {
            for (j, ob) in statement.order_by.iter().enumerate() {
                let ordering = materialize::compare_ordered_key(
                    storage,
                    txid,
                    order_collations[j],
                    (ob.descending, ob.nulls_first),
                    super::exec::ProjectedValue::column(a, width + j),
                    super::exec::ProjectedValue::column(b, width + j),
                )?;
                if !ordering.is_eq() {
                    return Ok(ordering);
                }
            }
            Ok(core::cmp::Ordering::Equal)
        };
        // The sort holds the output columns and the keys that are not.
        let mut columns = [0usize; MAX_PROJ];
        let mut count = 0;
        for column in (0..width)
            .chain((0..n_order).filter_map(|key| order_item[key].is_none().then_some(width + key)))
        {
            columns[count] = column;
            count += 1;
        }
        // Past twice its limit's bound the sort keeps only a heap of the
        // rows the limit returns, as PostgreSQL's does.
        let bounded = group::sort_bound(statement, limit, offset).filter(|_| !statement.distinct);
        let tuples =
            match instrument::SortTuples::new(Some(&columns[..count]), 0, bounded.is_some()) {
                Ok(tuples) => tuples.computed(sole_item_computed(statement.items)),
                Err(error) => return sql_fail(error),
            };
        let space = match tuples.sort_rows(
            postgres_memory::SizeSource { storage, txid },
            arena,
            out_rows,
            bounded,
            &mut |a, b| compare(&a, &b),
        ) {
            Ok((_, space)) => space,
            Err(error) => return sql_fail(error),
        };
        stages.sort.rows(out_rows.len() as u64);
        stages.sort.sorted(space);
    }

    let start = (offset as usize).min(out_rows.len());
    let mut end = offset.saturating_add(limit).min(out_rows.len() as u64) as usize;
    // FETCH FIRST ... WITH TIES over a FROM-less SRF result: keep rows tying
    // with the last on the ORDER BY keys (hidden columns after `width`).
    if statement.with_ties && limit > 0 {
        end = match materialize::extend_ties(
            storage,
            txid,
            &order_collations[..statement.order_by.len()],
            out_rows,
            width,
            statement.order_by.len(),
            end,
        ) {
            Ok(end) => end,
            Err(error) => return sql_fail(error),
        };
    }
    let mut rows = 0u64;
    for row in &out_rows[start..end] {
        let mut values = [Datum::Null; MAX_PROJ];
        for (i, slot) in values.iter_mut().take(width).enumerate() {
            *slot = match super::exec::decode_projected_col_record(row, i, arena) {
                Ok(value) => value,
                Err(error) => return sql_fail(error),
            };
        }
        match emit_data_row(storage, txid, arena, responder, &values[..width]) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return sql_fail(error),
            Err(wire) => return Err(wire),
        }
        stages.limit.row();
        rows += 1;
    }
    let tag = stack_format!(32, "SELECT {}", rows);
    responder.command_complete(tag.as_str())?;
    sql_ok()
}

/// A consumer of result rows: each row's values.
pub(crate) type RowSink<'s> = dyn for<'row> FnMut(&[Datum<'row>]) -> Result<(), SqlError> + 's;

/// [`RowSink`] that answers whether to keep reading rows.
pub(crate) type RowEmitter<'s> = dyn for<'row> FnMut(&[Datum<'row>]) -> Result<bool, SqlError> + 's;

/// Stop the producer immediately after the requested number of completed
/// rows. The local flag identifies this consumer's private completion only.
pub(crate) fn consume_query_rows(
    limit: core::num::NonZeroU64,
    evaluate: impl FnOnce(&mut crate::sql::query::RowSink<'_>) -> Result<(), SqlError>,
    emit: &mut crate::sql::query::RowSink<'_>,
) -> Result<(), SqlError> {
    let mut remaining = limit.get();
    let mut completed = false;
    let result = evaluate(&mut |values| {
        emit(values)?;
        remaining -= 1;
        if remaining == 0 {
            completed = true;
            return Err(sql_err!(
                sqlstate::INTERNAL_QUERY_CONSUMER_COMPLETE,
                "bounded query consumer completed"
            ));
        }
        Ok(())
    });
    match result {
        Err(error) if completed && error.sqlstate == sqlstate::INTERNAL_QUERY_CONSUMER_COMPLETE => {
            Ok(())
        }
        result => result,
    }
}

/// Streams SELECT output to INSERT, subqueries and routine bodies, including
/// grouping, ordering, windows and set-returning projections. The consumer
/// copies each emitted row before returning.
#[allow(clippy::too_many_arguments)]
pub fn select_into_rows<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: Option<&dyn ColumnLookup<'a>>,
    seq: Option<&dyn SequenceAccess>,
    emit: &mut crate::sql::query::RowSink<'_>,
) -> Result<(), SqlError> {
    select_into_rows_mode(
        storage, txid, statement, arena, params, outer, seq, false, emit,
    )
}

pub(super) fn collect_table_sample_expressions<'a>(
    from: &'a FromClause<'a>,
    output: &mut [Option<&'a Expr<'a>>],
) {
    let mut at = 0;
    for table in core::iter::once(&from.base).chain(from.joins.iter().map(|join| &join.table)) {
        if let Some(sample) = table.sample {
            output[at] = Some(sample.percentage);
            output[at + 1] = sample.repeatable;
        }
        at += 2;
    }
}

/// Streaming row-source form for consumers that copy every emitted datum
/// before returning. In particular, external-run producers use it so a cold
/// SST scan recycles fetched row bytes instead of growing the statement arena.
#[allow(clippy::too_many_arguments)]
pub(super) fn select_into_rows_recycling<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: Option<&dyn ColumnLookup<'a>>,
    seq: Option<&dyn SequenceAccess>,
    emit: &mut crate::sql::query::RowSink<'_>,
) -> Result<(), SqlError> {
    select_into_rows_mode(
        storage, txid, statement, arena, params, outer, seq, true, emit,
    )
}

/// This only gates schema work; the typed collector makes the semantic choice.
fn expression_needs_aggregate_resolution(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
) -> bool {
    if call_may_be_aggregate(expression, storage, txid) {
        return true;
    }
    let mut found = false;
    if is_sublink(expression) {
        aggregate_levels::visit_owned_outer_aggregates(expression, &mut |_| {
            found = true;
            Ok(())
        })
        .expect("owned-aggregate visitor cannot fail");
    }
    walk_children(expression, &mut |child| {
        found |= expression_needs_aggregate_resolution(child, storage, txid);
        Ok(())
    })
    .expect("aggregate candidate visitor cannot fail");
    found
}

/// Whether a call without `OVER` could select an aggregate, judged by its
/// spelling and the catalog's names alone, before its argument types are known.
pub(super) fn call_may_be_aggregate(expression: &Expr<'_>, storage: &Storage, txid: u32) -> bool {
    if let Expr::Call {
        name,
        args,
        order_by,
        bound_oid,
        over: None,
        star,
        distinct,
        filter,
        ..
    } = expression
        && (bound_oid.is_some()
            || *star
            || *distinct
            || filter.is_some()
            || !order_by.is_empty()
            || expression.is_aggregate_use()
            || super::catalog::builtin_callable_signatures(name.rsplit('.').next().unwrap_or(name))
                .any(|signature| matches!(signature.kind, b'a' | b'w'))
            || storage.has_aggregate_candidate(name, args.len(), txid)
            || storage.has_aggregate_candidate(name, args.len() + order_by.len(), txid))
    {
        return true;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn select_into_rows_mode<'a>(
    storage: &Storage,
    txid: u32,
    statement: &'a Select<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    outer: Option<&dyn ColumnLookup<'a>>,
    seq: Option<&dyn SequenceAccess>,
    recycle_rows: bool,
    emit: &mut crate::sql::query::RowSink<'_>,
) -> Result<(), SqlError> {
    // A query level run here, such as a `LATERAL` subquery for each row to
    // its left, starts a run its `WITH` queries share.
    let _run = query_runs::enter(statement);
    let statement = expand_select_record_calls(statement, storage, txid, arena, outer)?;
    let statement = pullup::pull_up_subqueries(statement, storage, txid, arena, outer)?;
    // `min` and `max` of a local table read the first row of each ordered
    // index scan when the planner prefers those InitPlans, also in a
    // subquery reading no enclosing query's names.
    if (outer.is_none() || !subquery::select_correlated(statement, storage, txid, arena)?)
        && let Some(rewritten) = local_minmax_subquery(storage, txid, statement, arena)?
    {
        return select_into_rows_mode(
            storage,
            txid,
            rewritten,
            arena,
            params,
            outer,
            seq,
            recycle_rows,
            emit,
        );
    }
    let bound_catalog = storage_catalog(storage, arena, txid);
    let bound_queries = ProceduralSubqueries { storage, txid };
    let bound_hooks = crate::sql::eval::EvalHooks {
        catalog: Some(&bound_catalog),
        subquery_executor: Some(&bound_queries),
        sequences: seq,
        ..crate::sql::eval::NO_HOOKS
    };

    if let Some(tree) = statement.set_body {
        // Without ORDER BY the branches stream, so a consumer or a LIMIT
        // that stops reading leaves later branches unrun, as PostgreSQL's
        // `Append` does.
        if statement.order_by.is_empty() {
            let columns = setops::set_body_columns(storage, txid, tree, arena, outer)?;
            return setops::stream_set_query(
                storage,
                txid,
                tree,
                (statement.limit, statement.offset),
                columns,
                arena,
                params,
                seq,
                outer,
                recycle_rows,
                &mut |values| {
                    emit(values)?;
                    Ok(true)
                },
            );
        }
        if storage.spill_attached() {
            return setops::external_set_body_into(
                storage,
                txid,
                tree,
                statement.order_by,
                statement.limit,
                statement.offset,
                statement.with_ties,
                arena,
                params,
                seq,
                emit,
                outer,
            );
        }
        // The ORDER BY is checked before any branch runs.
        let columns_owned =
            setops::check_set_body_order(storage, txid, tree, arena, outer, statement.order_by)?;
        let stages = instrument::Stages::current();
        let _stages = stages.start();
        let (mut rows, _target, n) =
            setops::materialize_set_body_tied(storage, txid, tree, arena, params, seq, outer)?;
        let offset =
            super::exec::eval_offset_pub(statement.offset, arena, params, &bound_hooks, outer)?;
        let limit =
            super::exec::eval_limit_pub(statement.limit, arena, params, &bound_hooks, outer)?;
        // A trailing ORDER BY needs one final sort over the combined multiset.
        if let Some(ref cols) = columns_owned {
            let rows_mut = arena
                .alloc_slice_with(rows.len(), |i| rows[i])
                .map_err(|_| arena_full())?;
            setops::sort_set_rows(
                storage,
                txid,
                arena,
                rows_mut,
                (tree, outer),
                statement.order_by,
                &cols[..n],
                setops::set_sort_bound(
                    statement.limit.is_some(),
                    statement.with_ties,
                    limit,
                    offset,
                ),
                instrument::node(instrument::Role::Sort),
            )?;
            rows = rows_mut;
        }
        let start = (offset as usize).min(rows.len());
        let mut end = offset.saturating_add(limit).min(rows.len() as u64) as usize;
        if let Some(ref cols) = columns_owned
            && statement.with_ties
            && limit > 0
            && end < rows.len()
            && end > start
        {
            let boundary = rows[end - 1];
            while end < rows.len()
                && setops::set_rows_tie(
                    storage,
                    txid,
                    boundary,
                    rows[end],
                    statement.order_by,
                    &cols[..n],
                )?
            {
                end += 1;
            }
        }
        let mut vals = [Datum::Null; MAX_PROJ];
        let below_limit = stages.below_limit();
        below_limit.rows(start as u64);
        for row in &rows[start..end] {
            below_limit.row();
            stages.limit.row();
            for (c, slot) in vals[..n].iter_mut().enumerate() {
                *slot = super::exec::decode_projected_col_record(row, c, arena)?;
            }
            emit(&vals[..n])?;
        }
        return Ok(());
    }
    let statement = fold_select_constants(statement, arena, storage, txid)?;
    let catalog = StorageCatalog {
        storage,
        routine_workspace: arena,
        txid,
        invocations: None,
        statement_arena: None,
    };
    let aggregate_analysis = statement.items.iter().any(|item| {
        matches!(item,
        SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression)
            if expression_needs_aggregate_resolution(expression, storage, txid))
    }) || statement
        .having
        .is_some_and(|expression| expression_needs_aggregate_resolution(expression, storage, txid))
        || statement
            .order_by
            .iter()
            .any(|key| expression_needs_aggregate_resolution(key.expression, storage, txid));
    let has_srf = has_project_set(statement.items, storage, txid);
    let analysis_scope = if aggregate_analysis || (has_srf && (statement.groups_rows())) {
        statement
            .from
            .as_ref()
            .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, outer))
            .transpose()?
    } else {
        None
    };
    let analysis_columns = subquery::SubqueryColumns {
        scope: analysis_scope.as_ref(),
        outer,
        catalog: super::exec::CatalogCols {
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
    if aggregate_analysis {
        for item in statement.items {
            if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
                collect_aggs(expression, &mut agg_nodes, storage, txid, &analysis_columns)?;
            }
        }
        if let Some(h) = statement.having {
            collect_aggs(h, &mut agg_nodes, storage, txid, &analysis_columns)?;
        }
        for ob in statement.order_by {
            collect_aggs(
                ob.expression,
                &mut agg_nodes,
                storage,
                txid,
                &analysis_columns,
            )?;
        }
    }
    // GROUP BY or aggregates: run the grouped executor (which sorts by any
    // ORDER BY and dedups DISTINCT) and emit each output row, honoring
    // LIMIT/OFFSET. A set-returning function expands after aggregation —
    // rewrite to the two-level form first.
    if (statement.groups_rows() || !agg_nodes.is_empty()) && has_srf {
        let rewritten = rewrite_grouped_windows(
            statement,
            storage,
            txid,
            arena,
            analysis_scope.as_ref(),
            &analysis_columns,
        )?;
        return select_into_rows_mode(
            storage,
            txid,
            rewritten,
            arena,
            params,
            outer,
            seq,
            recycle_rows,
            emit,
        );
    }
    if statement.groups_rows() || !agg_nodes.is_empty() {
        let Some(from) = &statement.from else {
            // FROM-less aggregate: one virtual input row.
            let mut sub_exprs: [Option<&Expr>; 2 + MAX_PROJ] = [None; 2 + MAX_PROJ];
            sub_exprs[0] = statement.where_clause;
            sub_exprs[1] = statement.having;
            for (i, item) in statement.items.iter().enumerate() {
                if let SelectItem::Expr { expression, .. } = item {
                    sub_exprs[2 + i] = Some(expression);
                }
            }
            let subs = prepare_subqueries(
                &sub_exprs,
                storage,
                txid,
                arena,
                params,
                SUBQUERY_DEPTH,
                outer,
                seq,
            )?;
            let hooks = EvalHooks {
                group: None,
                aggs: None,
                sequences: seq,
                subs: Some(&subs),
                subquery_executor: None,
                windows: None,
                catalog: Some(&catalog),
                srf_index: None,
                project_sets: None,
                merge_action: None,
            };
            // PL/pgSQL variables are outer references of the virtual row.
            let row = Chained {
                inner: &super::eval::NoColumns,
                outer,
            };
            let stages = instrument::Stages::current();
            let _stages = stages.start();
            let _result = instrument::node(instrument::Role::Result).start();
            let Some((ptrs, values)) = fromless_aggregate_hooks(
                statement,
                agg_nodes.as_slice(),
                storage,
                txid,
                arena,
                params,
                &row,
                &hooks,
            )?
            else {
                return Ok(());
            };
            let agg_hooks = EvalHooks {
                aggs: Some((ptrs, values)),
                ..hooks
            };
            let offset =
                super::exec::eval_offset_pub(statement.offset, arena, params, &bound_hooks, outer)?;
            let limit =
                super::exec::eval_limit_pub(statement.limit, arena, params, &bound_hooks, outer)?;
            if limit == 0 || offset > 0 {
                return Ok(());
            }
            let mut vals = [Datum::Null; MAX_PROJ];
            let mut n = 0;
            for item in statement.items {
                match item {
                    SelectItem::Expr { expression, .. } => {
                        vals[n] = eval_full(expression, arena, params, &row, &agg_hooks)?;
                        n += 1;
                    }
                    SelectItem::RecordStar(base) => {
                        for field in
                            super::eval::record_star_expand(base, arena, params, &row, &agg_hooks)?
                        {
                            vals[n] = field.value;
                            n += 1;
                        }
                    }
                    _ => {
                        return Err(sql_err!(
                            sqlstate::SYNTAX_ERROR,
                            "SELECT * with no tables specified is not valid"
                        ));
                    }
                }
            }
            stages.limit.row();
            emit(&vals[..n])?;
            return Ok(());
        };
        let scope = QueryScope::resolve_exec_level(
            storage,
            from,
            statement.where_clause,
            txid,
            arena,
            params,
            seq,
            outer,
            None,
        )?;
        let statement = scope.select_after_gate(statement, arena)?;
        let statement =
            resolve_group_ordinals(statement, Some(&scope), arena, storage, txid, outer)?;
        check_key_types(statement, &scope, arena, storage, txid)?;
        let n_items = statement.items.len();
        let n_group = statement.group_by.len();
        let sub_exprs = arena
            .alloc_slice_with(2 + n_items + n_group + 2 * scope.n, |_| None)
            .map_err(|_| arena_full())?;
        sub_exprs[0] = statement.where_clause;
        sub_exprs[1] = statement.having;
        for (i, item) in statement.items.iter().enumerate() {
            if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
                sub_exprs[2 + i] = Some(expression);
            }
        }
        for (i, key) in statement.group_by.iter().enumerate() {
            if !matches!(key, Expr::Int(_)) {
                sub_exprs[2 + n_items + i] = Some(key);
            }
        }
        collect_table_sample_expressions(from, &mut sub_exprs[2 + n_items + n_group..]);
        let join_subqueries = ProceduralSubqueries { storage, txid };
        let row_schema = ScopeSchema(&scope);
        let row_types = Chained {
            inner: &row_schema,
            outer,
        };
        let outer_subs = prepare_outer_subqueries(
            sub_exprs,
            statement.from.as_ref(),
            storage,
            txid,
            arena,
            params,
            outer,
            &row_types,
            seq,
        )?;
        let hooks = EvalHooks {
            group: None,
            aggs: None,
            subs: Some(&outer_subs.base),
            subquery_executor: Some(&join_subqueries),
            windows: None,
            catalog: Some(&catalog),
            srf_index: None,
            project_sets: None,
            sequences: seq,
            merge_action: None,
        };
        let stages = materialize::materialized_stages(statement.limit.is_some());
        let _stages = stages.start();
        // PostgreSQL's Limit computes its bounds before reading its input.
        let offset =
            super::exec::eval_offset_pub(statement.offset, arena, params, &bound_hooks, outer)?;
        let limit =
            super::exec::eval_limit_pub(statement.limit, arena, params, &bound_hooks, outer)?;
        let (rows, width) = grouped_rows(
            storage,
            &scope,
            from,
            txid,
            statement,
            agg_nodes.as_slice(),
            arena,
            params,
            &hooks,
            outer_subs.correlated,
            outer,
            &stages,
            group::sort_bound(statement, limit, offset),
        )?;
        let start = (offset as usize).min(rows.len());
        let n = ((rows.len() - start) as u64).min(limit) as usize;
        let below_limit = stages.below_limit();
        below_limit.rows(start as u64);
        for row in &rows[start..start + n] {
            below_limit.row();
            stages.limit.row();
            let mut out = [Datum::Null; MAX_PROJ];
            for (i, slot) in out.iter_mut().take(width).enumerate() {
                *slot = super::exec::decode_projected_col_record(row, i, arena)?;
            }
            emit(&out[..width])?;
        }
        return Ok(());
    }
    let sample_capacity = statement
        .from
        .as_ref()
        .map_or(0, |from| 2 * (from.joins.len() + 1));
    let sub_exprs = arena
        .alloc_slice_with(1 + statement.items.len() + sample_capacity, |_| None)
        .map_err(|_| arena_full())?;
    sub_exprs[0] = statement.where_clause;
    for (i, item) in statement.items.iter().enumerate() {
        if let SelectItem::Expr { expression, .. } = item {
            sub_exprs[1 + i] = Some(expression);
        }
    }

    let Some(from) = &statement.from else {
        // A window function here has nothing to compute over, so the single
        // virtual row is spelled out as a derived table and the whole query
        // re-enters through the scanning path (as `constant_select` does).
        let mut win_probe = ArenaList::new(arena);
        for item in statement.items {
            if let SelectItem::Expr { expression, .. } = item {
                collect_windows(expression, &mut win_probe, storage, txid, &analysis_columns)?;
            }
        }
        if !win_probe.is_empty() {
            let wrapped = over_one_row(statement, arena)?;
            return select_into_rows_mode(
                storage,
                txid,
                wrapped,
                arena,
                params,
                outer,
                seq,
                recycle_rows,
                emit,
            );
        }
        let offset =
            super::exec::eval_offset_pub(statement.offset, arena, params, &bound_hooks, outer)?;
        let limit =
            super::exec::eval_limit_pub(statement.limit, arena, params, &bound_hooks, outer)?;
        if limit == 0 {
            return Ok(());
        }
        // A FROM-less body may still reference an outer row when it is a LATERAL
        // item (`LATERAL (SELECT t.a * 2)`); resolve against that outer scope.
        let cols: &dyn ColumnLookup = outer.unwrap_or(&super::eval::NoColumns);
        // FROM-less: one row (or zero, when WHERE is false), unless a
        // set-returning function in the list expands it to several.
        let subs = prepare_subqueries(
            sub_exprs,
            storage,
            txid,
            arena,
            params,
            SUBQUERY_DEPTH,
            outer,
            seq,
        )?;
        let hooks = EvalHooks {
            group: None,
            aggs: None,
            subs: Some(&subs),
            subquery_executor: None,
            windows: None,
            catalog: Some(&catalog),
            srf_index: None,
            project_sets: None,
            sequences: seq,
            merge_action: None,
        };
        let srf_call = find_srf(statement.items);
        let stages = instrument::Stages::current();
        let _stages = stages.start();
        let result = instrument::node(instrument::Role::Result);
        let _result = result.start();
        let project_set =
            prepare_fromless_projection(statement, storage, txid, arena, params, &cols, &hooks)?;
        let mut produced = 0u64;
        for k in 1..=project_set.calls() {
            let khooks = if srf_call.is_some() || project_set.any {
                EvalHooks {
                    srf_index: Some(k),
                    project_sets: Some(project_set.values),
                    ..hooks
                }
            } else {
                hooks
            };
            let mut vals = [Datum::Null; MAX_PROJ];
            let mut n = 0;
            for item in statement.items {
                match item {
                    SelectItem::Expr { expression, .. } => {
                        vals[n] = eval_full(expression, arena, params, &cols, &khooks)?;
                        n += 1;
                    }
                    SelectItem::RecordStar(base) => {
                        for field in
                            super::eval::record_star_expand(base, arena, params, &cols, &khooks)?
                        {
                            vals[n] = field.value;
                            n += 1;
                        }
                    }
                    _ => {
                        return Err(sql_err!(
                            sqlstate::SYNTAX_ERROR,
                            "SELECT * with no tables specified is not valid"
                        ));
                    }
                }
            }
            if !project_set.returns_row(k) {
                break;
            }
            if produced >= offset {
                stages.limit.row();
                emit(&vals[..n])?;
            }
            produced = produced.saturating_add(1);
            if produced >= offset.saturating_add(limit) {
                break;
            }
        }
        return Ok(());
    };

    let offset =
        super::exec::eval_offset_pub(statement.offset, arena, params, &bound_hooks, outer)?;
    let limit = super::exec::eval_limit_pub(statement.limit, arena, params, &bound_hooks, outer)?;
    if limit == 0 {
        // Plan the schema without materializing derived inputs or evaluating
        // subqueries/projections that Limit will never request.
        let scope = QueryScope::resolve_schema(storage, from, txid, arena, outer)?;
        check_select_types(statement, &scope, storage, txid, arena, outer)?;
        check_key_types(statement, &scope, arena, storage, txid)?;
        materialize::prepare_materialization(storage, txid, statement, &scope, &[], outer, arena)?;
        scan::validate_materialized_view_reads(
            storage,
            &scope,
            statement.where_clause,
            arena,
            txid,
        )?;
        return Ok(());
    }
    collect_table_sample_expressions(from, &mut sub_exprs[1 + statement.items.len()..]);
    let scope = QueryScope::resolve_exec_level(
        storage,
        from,
        statement.where_clause,
        txid,
        arena,
        params,
        seq,
        outer,
        Some(statement),
    )?;
    require_select_routine_execute(statement, &scope, arena, storage, txid)?;
    let statement = scope.select_after_gate(statement, arena)?;
    sub_exprs[0] = statement.where_clause;
    let resolved_columns = subquery::SubqueryColumns {
        scope: Some(&scope),
        outer,
        catalog: super::exec::CatalogCols {
            remote_ctid: false,
            definition: None,
            alias: None,
            output_aliases: &[],
            storage,
            txid,
            arena,
        },
    };
    // Under a limit, or when EXPLAIN ANALYZE counts it, the scan of one
    // relation follows the path PostgreSQL chooses for the query's ordering
    // and row limit, stopping when an ordered path has the limit's rows. A
    // query reading an enclosing query's or routine's names keeps its own
    // scan.
    let _scan_context = if (!instrument::active()
        && (statement.order_by.is_empty() || statement.limit.is_none()))
        || (outer.is_some() && subquery::select_correlated(statement, storage, txid, arena)?)
    {
        None
    } else {
        enter_scan_context(
            storage,
            txid,
            statement,
            &scope,
            from,
            params,
            &resolved_columns,
            arena,
        )?
    };
    let join_subqueries = ProceduralSubqueries { storage, txid };
    let row_schema = ScopeSchema(&scope);
    let row_types = Chained {
        inner: &row_schema,
        outer,
    };
    let outer_subs = prepare_outer_subqueries(
        sub_exprs,
        statement.from.as_ref(),
        storage,
        txid,
        arena,
        params,
        outer,
        &row_types,
        seq,
    )?;
    let correlated = outer_subs.correlated;
    let where_correlated = correlated_in_expression(statement.where_clause, correlated, arena)?;
    let hooks = EvalHooks {
        group: None,
        aggs: None,
        subs: Some(&outer_subs.base),
        subquery_executor: Some(&join_subqueries),
        windows: None,
        catalog: Some(&catalog),
        srf_index: None,
        project_sets: None,
        sequences: seq,
        merge_action: None,
    };

    // Window functions (`OVER (...)`) in the projection: materialize the rows
    // with each window value computed, then emit. ORDER BY/LIMIT are handled by
    // the outer query, so the derived-table order is left unspecified.
    let mut win_nodes = ArenaList::new(arena);
    for item in statement.items {
        if let SelectItem::Expr { expression, .. } = item {
            collect_windows(expression, &mut win_nodes, storage, txid, &resolved_columns)?;
        }
    }
    for ob in statement.order_by {
        collect_windows(
            ob.expression,
            &mut win_nodes,
            storage,
            txid,
            &resolved_columns,
        )?;
    }
    if !win_nodes.is_empty() {
        // Windows over a grouped query: rewrite to the two-level form.
        let mut grouped_aggs = ArenaList::new(arena);
        for item in statement.items {
            if let SelectItem::Expr { expression, .. } = item {
                collect_grouped_aggs(
                    expression,
                    &mut grouped_aggs,
                    storage,
                    txid,
                    &resolved_columns,
                )?;
            }
        }
        if statement.groups_rows() || !grouped_aggs.is_empty() {
            let rewritten = rewrite_grouped_windows(
                statement,
                storage,
                txid,
                arena,
                Some(&scope),
                &resolved_columns,
            )?;
            return select_into_rows_mode(
                storage,
                txid,
                rewritten,
                arena,
                params,
                outer,
                seq,
                recycle_rows,
                emit,
            );
        }
        // The first window clause's sort outgrowing `work_mem` streams the
        // windows through external runs.
        let (statement, filter) =
            group::InputFilter::split(statement, storage, txid, correlated, arena)?;
        let Some(mut rows) = project_window_rows(
            storage,
            txid,
            statement,
            from,
            &scope,
            win_nodes.as_slice(),
            &hooks,
            &filter,
            &outer_subs.base,
            arena,
            params,
            outer,
        )?
        else {
            external_window_into(
                storage,
                txid,
                statement,
                from,
                &scope,
                win_nodes.as_slice(),
                &hooks,
                &filter,
                &outer_subs.base,
                arena,
                params,
                outer,
                limit,
                offset,
                &mut |values| {
                    emit(values)?;
                    Ok(true)
                },
            )?;
            return Ok(());
        };
        // DISTINCT dedups on the projected values; ORDER BY and LIMIT/OFFSET
        // apply here too (a derived table keeps its inner LIMIT).
        if statement.distinct {
            rows = rows.distinct(storage, txid, arena)?;
        }
        let proj_rows = rows.rows;
        let count = proj_rows.len();
        let order = rows.ordered(
            storage,
            txid,
            statement.order_by,
            group::sort_bound(statement, limit, offset).filter(|_| !statement.distinct),
            window::presorted_order_prefix(statement, win_nodes.as_slice(), arena)?,
            instrument::node(instrument::Role::Sort),
            arena,
        )?;
        let start = (offset as usize).min(count);
        let n = ((count - start) as u64).min(limit) as usize;
        // `Limit` reads the rows `OFFSET` skips too, so they are formed.
        for (at, &i) in order[..start + n].iter().enumerate() {
            let row = rows.returned_row(
                i,
                statement,
                &scope,
                &hooks,
                &outer_subs.base,
                arena,
                params,
                outer,
            )?;
            if at >= start {
                emit(row)?;
            }
        }
        return Ok(());
    }

    // Sorting, deduplication and row locks need a materialized source. Plain
    // LIMIT/OFFSET use the streaming path so later rows are never evaluated.
    if statement.distinct || !statement.order_by.is_empty() || !statement.locking.is_empty() {
        let planned = index_paths::join_query::PlannedJoin::new();
        if materialize::externally_materialized(
            storage, txid, statement, &scope, params, arena, outer, &planned,
        )? {
            external_materialized_into(
                storage,
                &scope,
                from,
                txid,
                statement,
                arena,
                params,
                &hooks,
                correlated,
                &outer_subs.base,
                outer,
                limit,
                offset,
                &mut |values, _rowids| {
                    emit(values)?;
                    Ok(true)
                },
            )?;
            return Ok(());
        }
        let stages = materialize::materialized_stages(limit != u64::MAX);
        let _stages = stages.start();
        let (rows, width, deferred, identities_at) = materialized_rows(
            storage,
            &scope,
            from,
            txid,
            statement,
            arena,
            params,
            &hooks,
            correlated,
            &outer_subs.base,
            outer,
            (statement.limit.is_some()
                && limit != u64::MAX
                && !statement.with_ties
                && statement.locking.is_empty())
            .then_some(offset.saturating_add(limit).min(usize::MAX as u64) as usize),
            materialize::locked_scan_window(statement, limit, offset),
            &stages,
            &planned,
        )?;
        materialize::materialized_rows_into(
            storage,
            &scope,
            txid,
            statement,
            from,
            correlated,
            &outer_subs.base,
            rows,
            width,
            deferred.as_ref(),
            identities_at,
            arena,
            params,
            &hooks,
            outer,
            limit,
            offset,
            &stages,
            &mut |values| {
                emit(values)?;
                Ok(true)
            },
        )?;
        return Ok(());
    }
    let where_in_scan = correlated_scan_conjuncts(statement.where_clause, where_correlated, arena)?;
    let stop_after = offset.saturating_add(limit);
    let stages = instrument::Stages::current();
    let _stages = stages.start();
    if stop_after == 0 {
        return Ok(());
    }
    let mut produced = 0u64;
    let scan_output = instrument::ScanOutput::current(scope.n);

    // A set-returning `_pg_expandarray(array)` in the projection expands each
    // source row into one output row per array element.
    let srf_call = find_srf(statement.items);
    let projection_has_project_set = has_project_set(statement.items, storage, txid);
    let mut visit = |row: &JoinRow<'_, 'a, '_>| {
        if !where_correlated.is_empty()
            && !correlated_where_passes(
                &outer_subs.base,
                statement.where_clause,
                row,
                outer,
                arena,
                params,
                &hooks,
            )?
        {
            scan_output.refiltered();
            return Ok(true);
        }
        // The row's correlated subqueries run as its expressions reach them.
        let _row_binding = subquery::bind_correlated_row(&outer_subs.base, row, outer);
        let row_hooks = &hooks;
        let mut projected = [Datum::Null; MAX_PROJ];
        let project_set = if projection_has_project_set {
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
            srf::ProjectSet::single()
        };
        if !project_set.any && srf_call.is_none() {
            let n = project_row(
                statement.items,
                &scope,
                row,
                arena,
                params,
                row_hooks,
                &mut projected,
                outer,
            )?;
            if produced >= offset {
                stages.limit.row();
                emit(&projected[..n])?;
            }
            produced = produced.saturating_add(1);
        } else {
            for k in 1..=project_set.calls() {
                let srf_hooks = EvalHooks {
                    srf_index: Some(k),
                    project_sets: Some(project_set.values),
                    ..*row_hooks
                };
                let n = project_row(
                    statement.items,
                    &scope,
                    row,
                    arena,
                    params,
                    &srf_hooks,
                    &mut projected,
                    outer,
                )?;
                if !project_set.returns_row(k) {
                    break;
                }
                if produced >= offset {
                    stages.limit.row();
                    emit(&projected[..n])?;
                }
                produced = produced.saturating_add(1);
                if produced >= stop_after {
                    break;
                }
            }
        }
        Ok(produced < stop_after)
    };
    let pax_columns = streaming_pax_columns(&scope, from, statement.items, statement.where_clause);
    join_exec::scan_statement_source(
        statement,
        recycle_rows,
        storage,
        &scope,
        from,
        txid,
        where_in_scan,
        arena,
        params,
        &hooks,
        outer,
        pax_columns,
        &index_paths::join_query::PlannedJoin::new(),
        &mut visit,
    )
}

pub(super) fn streaming_pax_columns<'a>(
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    items: &'a [SelectItem<'a>],
    where_clause: Option<&'a Expr<'a>>,
) -> PaxReadDemand {
    streaming_pax_columns_ordered(scope, from, items, where_clause, &[])
}

/// [`streaming_pax_columns`] plus the columns an `ORDER BY` reads.
pub(super) fn streaming_pax_columns_ordered<'a>(
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    items: &'a [SelectItem<'a>],
    where_clause: Option<&'a Expr<'a>>,
    order_by: &'a [crate::sql::ast::OrderBy<'a>],
) -> PaxReadDemand {
    streaming_pax_columns_with_keys(
        scope,
        from,
        items,
        where_clause,
        order_by.iter().map(|order| order.expression),
    )
}

fn written_select_demand<'a>(
    statement: &'a Select<'a>,
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
) -> PaxReadDemand {
    let keys = statement
        .group_by
        .iter()
        .copied()
        .chain(statement.having)
        .chain(statement.distinct_on.iter().copied())
        .chain(statement.order_by.iter().map(|order| order.expression))
        .chain(statement.windows.iter().flat_map(|window| {
            window
                .partition_by
                .iter()
                .copied()
                .chain(window.order_by.iter().map(|order| order.expression))
        }))
        .chain(statement.limit)
        .chain(statement.offset);
    if !statement.grouping_sets.is_empty() || keys.clone().count() > MAX_PROJ {
        return PaxReadDemand::full_row(scan::PaxFullRowReason::UnprovableExpression);
    }
    streaming_pax_columns_with_keys(scope, from, statement.items, statement.where_clause, keys)
}

pub(super) fn streaming_pax_columns_with_keys<'a>(
    scope: &QueryScope<'a>,
    from: &'a FromClause<'a>,
    items: &'a [SelectItem<'a>],
    where_clause: Option<&'a Expr<'a>>,
    keys: impl Iterator<Item = &'a Expr<'a>>,
) -> PaxReadDemand {
    let mut expressions: [&Expr; 2 * MAX_PROJ + 1] = [&Expr::Null; 2 * MAX_PROJ + 1];
    let mut count = 0usize;
    for item in items {
        let expression = match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => expression,
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => {
                return PaxReadDemand::full_row(scan::PaxFullRowReason::WildcardProjection);
            }
        };
        expressions[count] = expression;
        count += 1;
    }
    if let Some(where_clause) = where_clause {
        expressions[count] = where_clause;
        count += 1;
    }
    for key in keys.take(MAX_PROJ) {
        expressions[count] = key;
        count += 1;
    }
    pax_column_demand(scope, from, &expressions[..count])
}

/// Projects one source row through the select items.
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
fn project_row<'a>(
    items: &[SelectItem<'a>],
    scope: &QueryScope,
    row: &JoinRow<'_, 'a, '_>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    out: &mut [Datum<'a>; MAX_PROJ],
    // Enclosing query's row when this is a correlated subquery's body, so an
    // outer column in the select list resolves after this row's own.
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<usize, SqlError> {
    project_row_skipping(items, None, scope, row, arena, params, hooks, out, outer)
}

/// [`project_row`], with `skip` marking items whose evaluation is deferred
/// until after the sort (their slots stay NULL placeholders).
#[expect(clippy::too_many_arguments, reason = "query pipeline plumbing")]
fn project_row_skipping<'a>(
    items: &[SelectItem<'a>],
    skip: Option<&[bool; MAX_PROJ]>,
    scope: &QueryScope,
    row: &JoinRow<'_, 'a, '_>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    hooks: &EvalHooks<'_, 'a>,
    out: &mut [Datum<'a>; MAX_PROJ],
    outer: Option<&dyn ColumnLookup<'a>>,
) -> Result<usize, SqlError> {
    // Star expansion reads this query's tables directly; only expressions may
    // reach past them to the enclosing row.
    let chained = Chained { inner: row, outer };
    let mut n = 0;
    for (item_index, item) in items.iter().enumerate() {
        if skip.is_some_and(|s| s[item_index]) {
            // A postponed item occupies one slot (wildcards are never skipped).
            if n == MAX_PROJ {
                return Err(sql_err!(
                    sqlstate::TOO_MANY_COLUMNS,
                    "target lists can have at most 1664 entries"
                ));
            }
            out[n] = Datum::Null;
            n += 1;
            continue;
        }
        match item {
            SelectItem::TableWildcard(q) => {
                for index in 0..scope.qualified_star_columns(q)? {
                    if n == MAX_PROJ {
                        return Err(sql_err!(
                            sqlstate::TOO_MANY_COLUMNS,
                            "target lists can have at most 1664 entries"
                        ));
                    }
                    out[n] = star_value(scope, row, scope.qualified_star_entry(q, index)?)?;
                    n += 1;
                }
            }
            SelectItem::Wildcard(_) => {
                if let Some(tables) = scope.star_tables() {
                    for (t, columns) in tables {
                        if n + columns > MAX_PROJ {
                            return Err(sql_err!(
                                sqlstate::TOO_MANY_COLUMNS,
                                "target lists can have at most 1664 entries"
                            ));
                        }
                        let vals = row.table_values(t).expect("bound");
                        if vals.is_empty() {
                            out[n..n + columns].fill(Datum::Null);
                        } else {
                            out[n..n + columns].copy_from_slice(&vals[..columns]);
                        }
                        n += columns;
                    }
                    continue;
                }
                for entry in scope.star_entries() {
                    if n == MAX_PROJ {
                        return Err(sql_err!(
                            sqlstate::TOO_MANY_COLUMNS,
                            "target lists can have at most 1664 entries"
                        ));
                    }
                    out[n] = star_value(scope, row, entry)?;
                    n += 1;
                }
            }
            SelectItem::RecordStar(base) => {
                for field in super::eval::record_star_expand(base, arena, params, &chained, hooks)?
                {
                    if n == MAX_PROJ {
                        return Err(sql_err!(
                            sqlstate::TOO_MANY_COLUMNS,
                            "target lists can have at most 1664 entries"
                        ));
                    }
                    out[n] = field.value;
                    n += 1;
                }
            }
            SelectItem::Expr { expression, .. } => {
                if n == MAX_PROJ {
                    return Err(sql_err!(
                        sqlstate::TOO_MANY_COLUMNS,
                        "target lists can have at most 1664 entries"
                    ));
                }
                out[n] = eval_full(expression, arena, params, &chained, hooks)?;
                n += 1;
            }
        }
    }
    materialize_composite_outputs(&mut out[..n], arena, hooks)?;
    Ok(n)
}

/// A star's column `entry` of `row`. A merged
/// `USING` column is its join alias variable's value; a star never expands
/// to a system column.
fn star_value<'a>(
    scope: &QueryScope,
    row: &JoinRow<'_, 'a, '_>,
    entry: ResolvedColumn,
) -> Result<Datum<'a>, SqlError> {
    let mut value_of = |table: usize, column: usize| -> Result<Datum<'a>, SqlError> {
        let values = row.table_values(table).expect("bound");
        if values.is_empty() {
            return Ok(Datum::Null);
        }
        Ok(values[column])
    };
    match entry {
        ResolvedColumn::Table(table, column) => value_of(table, column),
        ResolvedColumn::Merged(merged) => scope.merged_value(merged, row.arena, &mut value_of),
        ResolvedColumn::TableOid(table) => Ok(row.table_oid(table).unwrap_or(Datum::Null)),
    }
}

/// Result rows must retain the structural composite value through the final
/// protocol encoder. Storage keeps a canonical text representation, but
/// turning that text into an anonymous record here would lose the declared
/// field OIDs required by PostgreSQL binary Result and COPY.
fn materialize_composite_outputs<'a>(
    values: &mut [Datum<'a>],
    arena: &'a Arena,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(), SqlError> {
    let Some(catalog) = hooks.catalog else {
        return Ok(());
    };
    for value in values {
        // Only enums, arrays and stored composites change.
        if !matches!(
            value,
            Datum::Enum { .. } | Datum::Array { .. } | Datum::CompositeText { .. }
        ) {
            continue;
        }
        *value = super::eval::materialize_enum_values(*value, Some(catalog), arena)?;
        *value = match *value {
            Datum::CompositeText {
                slot,
                physical_fields,
                text,
            } => catalog.materialize_composite(slot, physical_fields, text, arena)?,
            other => other,
        };
    }
    Ok(())
}

/// One source column retains its declared SQL type before wire conversion.
fn describe_scope_column<'q>(
    scope: &QueryScope<'_>,
    entry: ResolvedColumn,
    storage: &Storage,
    txid: u32,
    arena: &'q Arena,
) -> Result<ColDesc<'q>, SqlError> {
    let metadata = scope_column_metadata(scope, entry, storage, txid).ok_or_else(|| {
        sql_err!(
            sqlstate::UNDEFINED_OBJECT,
            "output column's declared type is unavailable"
        )
    })?;
    let name = arena
        .alloc_str(scope.output_name(entry))
        .map_err(|_| arena_full())?;
    Ok(
        ColDesc::new(name, metadata.type_oid, metadata.ctype.typlen())
            .with_type_mod(metadata.type_mod)
            .with_collation(metadata.collation),
    )
}

/// Column descriptions across the whole scope (wildcards expand every
/// table).
#[expect(
    clippy::too_many_arguments,
    reason = "description explicitly selects SQL identities or protocol types"
)]
pub fn describe_scope_items<'q>(
    items: &[SelectItem<'_>],
    scope: &QueryScope<'_>,
    outer: Option<&dyn ColumnLookup<'_>>,
    storage: &Storage,
    txid: u32,
    arena: &'q Arena,
    out: &mut [ColDesc<'q>],
    description_target: crate::sql::exec::DescriptionTarget,
) -> Result<usize, SqlError> {
    let mut n = 0;
    for item in items {
        validate_projection_source(item, scope)?;
        match item {
            SelectItem::TableWildcard(q) => {
                for index in 0..scope.qualified_star_columns(q)? {
                    if n == out.len() {
                        return Err(sql_err!(
                            sqlstate::TOO_MANY_COLUMNS,
                            "target lists can have at most 1664 entries"
                        ));
                    }
                    let entry = scope.qualified_star_entry(q, index)?;
                    out[n] = describe_scope_column(scope, entry, storage, txid, arena)?;
                    n += 1;
                }
            }
            SelectItem::Wildcard(_) => {
                for k in 0..scope.star_columns() {
                    if n == out.len() {
                        return Err(sql_err!(
                            sqlstate::TOO_MANY_COLUMNS,
                            "target lists can have at most 1664 entries"
                        ));
                    }
                    let entry = scope.star_entry(k);
                    out[n] = describe_scope_column(scope, entry, storage, txid, arena)?;
                    n += 1;
                }
            }
            SelectItem::RecordStar(base) => {
                n = describe_scope_record_star(base, scope, outer, storage, txid, arena, out, n)?;
            }
            SelectItem::Expr { expression, alias } => {
                if n == out.len() {
                    return Err(sql_err!(
                        sqlstate::TOO_MANY_COLUMNS,
                        "target lists can have at most 1664 entries"
                    ));
                }
                // Multi-table type inference: columns resolve via scope.
                let name = alias.unwrap_or(super::exec::derived_name(expression));
                let resolver = CatalogScopeCols {
                    scope,
                    outer,
                    storage,
                    txid,
                    arena,
                };
                if let Expr::Cast { .. } = expression {
                    super::exec::infer_type_res(expression, &resolver)?;
                }
                let user_type = user_type_expression_description(expression, name, storage, txid);
                let (mut oid, mut typlen) = match user_type {
                    Some(description) => (description.type_oid, description.typlen),
                    None => {
                        let (inferred_oid, typlen) =
                            super::exec::infer_type_res(expression, &resolver)?;
                        // Physical column types describe evaluation storage;
                        // SQL output keeps the declared identity until the
                        // protocol converts it to its wire representation.
                        let oid = match expression {
                            Expr::Column { .. } | Expr::SchemaColumn { .. } => {
                                super::exec::infer_routine_argument_oid(expression, &resolver)?
                            }
                            _ => inferred_oid,
                        };
                        if oid == super::types::oid::UNKNOWN {
                            (super::types::oid::TEXT, -1)
                        } else {
                            (oid, typlen)
                        }
                    }
                };
                // A bare column carries its declared modifier and a cast its
                // target's (also once the planner folded it to a constant),
                // as RowDescription reports them; anything computed is -1 —
                // the rule PostgreSQL follows.
                let field_meta = match expression {
                    Expr::Field { base, field } if user_type.is_none() => {
                        Some(super::exec::record_field_metadata(base, field, &resolver)?)
                    }
                    _ => None,
                };
                if let Some(meta) = field_meta {
                    oid = meta.type_oid;
                    typlen = meta.ctype.typlen();
                } else if let Some(meta) =
                    super::exec::routine_result_metadata(expression, &resolver)
                {
                    oid = meta.type_oid;
                    typlen = meta.ctype.typlen();
                }
                let type_mod = match expression {
                    Expr::Column { qualifier, name } => {
                        scope_column_type_mod(scope, outer, *qualifier, name)
                    }
                    Expr::Cast { type_mod, .. } | Expr::BoundLiteral { type_mod, .. } => *type_mod,
                    _ => field_meta.map_or(-1, |meta| meta.type_mod),
                };
                let name = arena.alloc_str(name).map_err(|_| arena_full())?;
                out[n] = ColDesc::new(name, oid, typlen)
                    .with_type_mod(user_type.map_or(type_mod, |description| description.type_mod));
                if let Some(ctype) = super::exec::coltype_of_oid(oid)
                    .or_else(|| storage.domain_base_type_for_oid(oid, txid))
                    && ctype.is_collatable()
                {
                    (out[n].collation, out[n].collation_derivation) =
                        scope.described_expression_collation(storage, arena, expression)?;
                    if out[n].collation_derivation == super::types::CollationDerivation::None {
                        out[n].collation = super::ast::Collation::Default;
                        out[n].collation_derivation = super::types::CollationDerivation::Implicit;
                    }
                } else if let Some(meta) = field_meta {
                    out[n].collation = meta.collation;
                }
                n += 1;
            }
        }
    }
    description_target.finish(&mut out[..n], Some(storage), txid)?;
    Ok(n)
}

/// Catalog-aware wrapper around the ordinary single-table/FROM-less
/// descriptor. Static inference deliberately has no catalog dependency, so an
/// exact cast to a domain/enum would otherwise be described as text even
/// though evaluation returns its base/enum representation.
pub fn describe_catalog_items<'q>(
    items: &[SelectItem<'q>],
    definition: Option<&'q TableDef>,
    storage: &'q Storage,
    txid: u32,
    arena: &'q Arena,
    out: &mut [ColDesc<'q>],
    description_target: crate::sql::exec::DescriptionTarget,
) -> Result<usize, SqlError> {
    describe_catalog_items_as(
        items,
        definition.map(crate::storage::RelationDefinition::from_definition),
        None,
        storage,
        txid,
        arena,
        out,
        description_target,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "description explicitly selects SQL identities or protocol types"
)]
pub fn describe_catalog_items_as<'q>(
    items: &[SelectItem<'q>],
    definition: Option<crate::storage::RelationDefinition<'q>>,
    alias: Option<&str>,
    storage: &'q Storage,
    txid: u32,
    arena: &'q Arena,
    out: &mut [ColDesc<'q>],
    description_target: crate::sql::exec::DescriptionTarget,
) -> Result<usize, SqlError> {
    // User-defined casts carry identity and, for named composites, field
    // shape through the catalog. Resolve them before the catalog-free
    // descriptor pass: static inference deliberately cannot reconstruct that
    // information from an expression such as `(composite_array[1]).field`.
    let mut count = 0;
    let mut item_width = [0usize; MAX_PROJ];
    for (item_index, item) in items.iter().enumerate() {
        if let SelectItem::Expr {
            expression: expression @ Expr::Cast { .. },
            ..
        } = item
        {
            super::exec::infer_type_res(
                expression,
                &super::exec::CatalogCols {
                    remote_ctid: false,
                    definition,
                    alias,
                    output_aliases: &[],
                    storage,
                    txid,
                    arena,
                },
            )?;
        }
        if let SelectItem::Expr { expression, alias } = item
            && let Some(description) = user_type_expression_description(
                expression,
                alias.unwrap_or(super::exec::derived_name(expression)),
                storage,
                txid,
            )
        {
            if count == out.len() {
                return Err(sql_err!(
                    sqlstate::TOO_MANY_COLUMNS,
                    "target lists can have at most 1664 entries"
                ));
            }
            out[count] = description;
            count += 1;
            item_width[item_index] = 1;
            continue;
        }
        let width = describe_items(
            core::slice::from_ref(item),
            definition,
            alias,
            Some(storage),
            txid,
            arena,
            &mut out[count..],
            crate::sql::exec::DescriptionTarget::Sql,
        )?;
        count += width;
        item_width[item_index] = width;
    }
    let mut column = 0;
    for (item_index, item) in items.iter().enumerate() {
        match item {
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => {
                column += definition.map_or(0, |table| table.n_columns);
            }
            SelectItem::RecordStar(_) => {
                column += item_width[item_index];
            }
            SelectItem::Expr { expression, alias } => {
                if let Some(description) = user_type_expression_description(
                    expression,
                    alias.unwrap_or(super::exec::derived_name(expression)),
                    storage,
                    txid,
                ) {
                    out[column] = description;
                }
                column += 1;
            }
        }
    }
    description_target.finish(&mut out[..count], Some(storage), txid)?;
    Ok(count)
}

/// Describes a SELECT using the catalog and statement arena available to the
/// protocol Describe path.
pub fn describe_select_items<'q>(
    items: &[SelectItem<'q>],
    scope: Option<&QueryScope<'q>>,
    storage: &'q Storage,
    txid: u32,
    arena: &'q Arena,
    out: &mut [ColDesc<'q>],
    description_target: crate::sql::exec::DescriptionTarget,
) -> Result<usize, SqlError> {
    let count = match scope {
        Some(scope) => describe_scope_items(
            items,
            scope,
            None,
            storage,
            txid,
            arena,
            out,
            crate::sql::exec::DescriptionTarget::Sql,
        )?,
        None => describe_catalog_items(
            items,
            None,
            storage,
            txid,
            arena,
            out,
            crate::sql::exec::DescriptionTarget::Sql,
        )?,
    };
    let mut column = 0;
    for item in items {
        match item {
            SelectItem::Wildcard(_) => column += scope.map_or(0, QueryScope::star_columns),
            SelectItem::TableWildcard(table) => {
                if let Some(scope) = scope
                    && let Ok(width) = scope.qualified_star_columns(table)
                {
                    column += width;
                }
            }
            SelectItem::RecordStar(base) => {
                column += record_star_width(base, scope, None, storage, txid, arena)?;
            }
            SelectItem::Expr { expression, .. } => {
                if let Some(description) = subquery_result_type(
                    expression,
                    scope
                        .map(ScopeSchema)
                        .as_ref()
                        .map(|schema| schema as &dyn ColumnLookup<'_>),
                    storage,
                    txid,
                    arena,
                )? {
                    out[column] =
                        ColDesc::new(out[column].name, description.type_oid, description.typlen)
                            .with_type_mod(description.type_mod);
                }
                column += 1;
            }
        }
    }
    patch_array_subquery_field_types(items, scope, storage, txid, arena, out)?;
    description_target.finish(&mut out[..count], Some(storage), txid)?;
    Ok(count)
}

/// Refines a field selected from an `ARRAY(subquery)` named-composite element.
/// Generic expression inference has no catalog for the subquery's inner FROM
/// scope; resolve that scope here, at the catalog-aware description boundary.
fn patch_array_subquery_field_types<'q>(
    items: &[SelectItem<'q>],
    outer_scope: Option<&QueryScope<'q>>,
    storage: &'q Storage,
    txid: u32,
    arena: &'q Arena,
    out: &mut [ColDesc<'q>],
) -> Result<(), SqlError> {
    let mut column = 0;
    for item in items {
        match item {
            SelectItem::Wildcard(_) => column += outer_scope.map_or(0, QueryScope::star_columns),
            SelectItem::TableWildcard(table) => {
                if let Some(scope) = outer_scope
                    && let Ok(width) = scope.qualified_star_columns(table)
                {
                    column += width;
                }
            }
            SelectItem::RecordStar(base) => {
                column += record_star_width(base, outer_scope, None, storage, txid, arena)?;
            }
            SelectItem::Expr { expression, .. } => {
                if let Some(metadata) =
                    array_subquery_field_type(expression, outer_scope, storage, txid, arena)?
                {
                    out[column] =
                        ColDesc::new(out[column].name, metadata.type_oid, metadata.ctype.typlen())
                            .with_type_mod(metadata.type_mod)
                            .with_collation(metadata.collation);
                }
                column += 1;
            }
        }
    }
    Ok(())
}

fn array_subquery_field_type<'q>(
    expression: &Expr<'q>,
    outer_scope: Option<&QueryScope<'q>>,
    storage: &'q Storage,
    txid: u32,
    arena: &'q Arena,
) -> Result<Option<super::exec::StaticTypeMeta>, SqlError> {
    let mark = arena.mark();
    let result = array_subquery_field_type_inner(expression, outer_scope, storage, txid, arena);
    // Type identities are owned values, not references to the temporary scope.
    unsafe {
        arena.rewind_to(mark);
    }
    result
}

fn array_subquery_field_type_inner<'q>(
    expression: &Expr<'q>,
    outer_scope: Option<&QueryScope<'q>>,
    storage: &'q Storage,
    txid: u32,
    arena: &'q Arena,
) -> Result<Option<super::exec::StaticTypeMeta>, SqlError> {
    let Expr::Field { base, field } = expression else {
        return Ok(None);
    };
    let Expr::Subscript { base: array, .. } = &**base else {
        return Ok(None);
    };
    let Expr::ArraySubquery(select) = &**array else {
        return Ok(None);
    };
    let mut element = [ColDesc::new("", 0, 0); 1];
    let count = match &select.from {
        Some(from) => {
            let scope = QueryScope::resolve_schema(
                storage,
                from,
                txid,
                arena,
                outer_scope
                    .map(ScopeSchema)
                    .as_ref()
                    .map(|schema| schema as &dyn ColumnLookup<'_>),
            )?;
            describe_scope_items(
                select.items,
                &scope,
                outer_scope
                    .map(ScopeSchema)
                    .as_ref()
                    .map(|schema| schema as &dyn ColumnLookup<'_>),
                storage,
                txid,
                arena,
                &mut element,
                crate::sql::exec::DescriptionTarget::Sql,
            )?
        }
        None => describe_select_items(
            select.items,
            outer_scope,
            storage,
            txid,
            arena,
            &mut element,
            crate::sql::exec::DescriptionTarget::Sql,
        )?,
    };
    if count != 1 {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "subquery must return only one column"
        ));
    }
    let oid = element[0].type_oid;
    let Some((crate::storage::NamedTypeKind::Composite, creation, false)) =
        crate::storage::NamedTypeKind::from_oid(oid)
    else {
        return Ok(None);
    };

    let composite = storage
        .row_type_definition(creation, txid)?
        .ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "composite type no longer exists"
            )
        })?;
    composite
        .active_fields()
        .find(|candidate| candidate.name.as_str().eq_ignore_ascii_case(field))
        .map(|candidate| {
            Ok(super::exec::StaticTypeMeta {
                type_oid: storage
                    .routine_type_oid(candidate.ctype, candidate.user_type, txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_OBJECT,
                            "record field's declared type is unavailable"
                        )
                    })?,
                ctype: candidate.ctype,
                type_mod: candidate.type_mod,
                collation: candidate.collation,
            })
        })
        .transpose()
}

#[derive(Clone, Copy)]
pub(crate) struct SubqueryResultType {
    pub(crate) type_oid: i32,
    pub(crate) typlen: i16,
    pub(crate) type_mod: i32,
}

/// The result type of a scalar or `ARRAY` subquery whose body may read the
/// enclosing queries through `outer`.
pub(crate) fn subquery_result_type<'a, 'o>(
    expression: &Expr<'a>,
    outer: Option<&dyn ColumnLookup<'o>>,
    storage: &'a Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<SubqueryResultType>, SqlError>
where
    'a: 'o,
{
    let mark = arena.mark();
    let result = subquery_result_type_inner(expression, outer, storage, txid, arena)
        .map_err(|error| subquery::subquery_shape_position(error, expression));
    unsafe {
        arena.rewind_to(mark);
    }
    result
}

fn subquery_result_type_inner<'a, 'o>(
    expression: &Expr<'a>,
    outer: Option<&dyn ColumnLookup<'o>>,
    storage: &'a Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<SubqueryResultType>, SqlError>
where
    'a: 'o,
{
    let (select, array) = match expression {
        Expr::Subquery(select) => (select, false),
        Expr::ArraySubquery(select) => (select, true),
        _ => return Ok(None),
    };
    // Its `WITH` queries name the relations its FROM reads.
    let types = outer.map(scope::OuterColumnTypes);
    let select = if select.with.is_empty() {
        *select
    } else {
        cte::expand_ctes_in(
            select,
            storage,
            txid,
            types.as_ref().map(|types| types as &dyn ColumnLookup<'_>),
            arena,
        )?
    };
    let mut columns = [ColDesc::new("", 0, 0); MAX_PROJ];
    let count = if let Some(body) = select.set_body {
        setops::describe_set_body(
            storage,
            body,
            txid,
            &mut columns,
            arena,
            None,
            crate::sql::exec::DescriptionTarget::Sql,
            outer,
        )?
    } else {
        match &select.from {
            Some(from) => {
                let scope = QueryScope::resolve_schema(storage, from, txid, arena, outer)?;
                describe_scope_items(
                    select.items,
                    &scope,
                    outer,
                    storage,
                    txid,
                    arena,
                    &mut columns,
                    crate::sql::exec::DescriptionTarget::Sql,
                )?
            }
            None if outer.is_some() => describe_scope_items(
                select.items,
                &QueryScope::singleton(storage, txid, arena)?,
                outer,
                storage,
                txid,
                arena,
                &mut columns,
                crate::sql::exec::DescriptionTarget::Sql,
            )?,
            None => describe_select_items(
                select.items,
                None,
                storage,
                txid,
                arena,
                &mut columns,
                crate::sql::exec::DescriptionTarget::Sql,
            )?,
        }
    };
    if count != 1 {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "subquery must return only one column"
        ));
    }
    let element = columns[0];
    let element_oid = element.type_oid;
    if !array {
        return Ok(Some(SubqueryResultType {
            type_oid: element.type_oid,
            typlen: element.typlen,
            type_mod: element.type_mod,
        }));
    }
    let array_oid = match super::exec::coltype_of_oid(element_oid) {
        Some(ColType::Array(_)) => Some(element_oid),
        Some(scalar) => {
            super::types::ArrElem::from_coltype(scalar).map(|element| element.array_oid())
        }
        None => crate::storage::NamedTypeKind::from_oid(element_oid).and_then(
            |(kind, creation, array)| {
                if array {
                    return None;
                }
                Some(match kind {
                    crate::storage::NamedTypeKind::Domain => {
                        super::types::oid::domain_array_oid(creation)
                    }
                    crate::storage::NamedTypeKind::Enum => {
                        super::types::oid::enum_array_oid(creation)
                    }
                    crate::storage::NamedTypeKind::Composite => {
                        super::types::oid::composite_array_oid(creation)
                    }
                })
            },
        ),
    };
    array_oid
        .ok_or_else(|| {
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "ARRAY subquery result type is not supported"
            )
        })
        .map(|type_oid| {
            Some(SubqueryResultType {
                type_oid,
                typlen: -1,
                type_mod: -1,
            })
        })
}

fn user_type_cast_description<'q>(
    expression: &Expr<'q>,
    name: &'q str,
    storage: &Storage,
    txid: u32,
) -> Option<ColDesc<'q>> {
    let Expr::Cast { type_name, .. } = expression else {
        return None;
    };
    let (base_name, array) = match type_name.strip_suffix("[]") {
        Some(base) => (base, true),
        None => (*type_name, false),
    };
    if let Some(slot) = storage.resolve_domain_slot(base_name, txid) {
        let domain = storage.domain_for(slot, txid);
        return Some(if array {
            ColDesc::new(
                name,
                super::types::oid::domain_array_oid(domain.creation()),
                -1,
            )
        } else {
            ColDesc {
                type_oid: super::types::oid::domain_oid(domain.creation()),
                ..ColDesc::of_type(name, domain.base).with_type_mod(domain.base_type_mod)
            }
        });
    }
    if let Some(slot) = storage.resolve_enum_slot(base_name, txid) {
        return Some(if array {
            ColDesc::new(
                name,
                super::types::oid::enum_array_oid(storage.enum_for(slot, txid).creation()),
                -1,
            )
        } else {
            ColDesc::new(
                name,
                super::types::oid::enum_oid(storage.enum_for(slot, txid).creation()),
                4,
            )
        });
    }
    storage.resolve_composite_slot(base_name, txid).map(|slot| {
        if array {
            ColDesc::new(
                name,
                super::types::oid::composite_array_oid(
                    storage.composite_for(slot, txid).creation(),
                ),
                -1,
            )
        } else {
            ColDesc::new(
                name,
                super::types::oid::composite_oid(storage.composite_for(slot, txid).creation()),
                -1,
            )
        }
    })
}

/// Catalog-backed expression description preserves user-type shape while
/// exposing a domain's base representation on the wire.
fn user_type_expression_description<'q>(
    expression: &Expr<'q>,
    name: &'q str,
    storage: &Storage,
    txid: u32,
) -> Option<ColDesc<'q>> {
    if let Some(description) = user_type_cast_description(expression, name, storage, txid) {
        return Some(description);
    }
    let mut selected_builtin = None;
    if let Expr::Call {
        kind: super::ast::CallKind::Routine,
        name: routine_name,
        bound_oid,
        args,
        argument_names,
        variadic,
        star: false,
        ..
    } = expression
    {
        let mut argument_type_oids =
            [super::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
        if args.len() <= argument_type_oids.len() {
            for (index, argument) in args.iter().enumerate() {
                argument_type_oids[index] = match argument {
                    Expr::Cast { type_name, .. } => {
                        crate::sql::catalog::user_type_oid(storage, txid, type_name)
                    }
                    _ => None,
                }
                .or_else(|| {
                    user_type_expression_description(argument, "", storage, txid)
                        .map(|description| description.type_oid)
                })
                .or_else(|| {
                    super::exec::infer_type_res(argument, &super::exec::NoCols)
                        .ok()
                        .map(|(oid, _)| oid)
                })?;
            }
            let selection = if let Some(oid) = bound_oid {
                storage.routine_slot_by_oid(*oid, txid).map_or(
                    crate::storage::RoutineCallSelection::Absent,
                    crate::storage::RoutineCallSelection::Stored,
                )
            } else {
                storage.select_routine_call(
                    routine_name,
                    argument_names,
                    &argument_type_oids[..args.len()],
                    *variadic,
                    txid,
                    crate::storage::RoutineCallKind::Function,
                )
            };
            match selection {
                crate::storage::RoutineCallSelection::Stored(slot) => {
                    let oid = crate::storage::routine_oid(&storage.routine_for(slot, txid));
                    let routine = storage.function_for_captured_call(
                        oid,
                        argument_names,
                        &argument_type_oids[..args.len()],
                        *variadic,
                        txid,
                    )?;
                    let result = routine.function_result_contract()?;
                    return Some(ColDesc::new(
                        name,
                        storage.routine_type_oid(result.ctype, result.user_type, txid)?,
                        result.ctype.typlen(),
                    ));
                }
                crate::storage::RoutineCallSelection::Builtin { oid, .. } => {
                    selected_builtin = Some(oid)
                }
                _ => return None,
            }
        }
    }
    let mut normalized = *expression;
    if let Expr::Call {
        kind: super::ast::CallKind::Routine,
        name,
        ..
    } = &mut normalized
    {
        *name = super::catalog::builtin_callable_by_oid(selected_builtin?)?.name;
    }
    let expression = &normalized;
    match expression {
        Expr::Call {
            kind,
            name: function,
            args,
            ..
        } if (*kind == super::ast::CallKind::SqlSyntax
            && matches!(*function, "coalesce" | "greatest" | "least" | "nullif"))
            || (selected_builtin.is_some() && matches!(*function, "min" | "max")) =>
        {
            return matching_user_type_description(args, name, storage, txid);
        }
        Expr::Call {
            name: function,
            args,
            ..
        } if matches!(
            *function,
            "array_append" | "array_prepend" | "array_replace" | "array_remove" | "trim_array"
        ) =>
        {
            let (array, elements): (&Expr, &[&Expr]) = match *function {
                "array_append" => (args.first()?, &args[1..]),
                "array_prepend" => (args.get(1)?, &args[..1]),
                "array_replace" => (args.first()?, &args[2..]),
                "array_remove" => (args.first()?, &args[1..]),
                "trim_array" => (args.first()?, &[]),
                _ => unreachable!(),
            };
            return catalog_array_operation_description(array, elements, name, storage, txid);
        }
        Expr::Call {
            name: "array_cat",
            args,
            ..
        } => {
            let left = user_type_expression_description(args.first()?, name, storage, txid)?;
            let right = user_type_expression_description(args.get(1)?, name, storage, txid)?;
            return (left.type_oid == right.type_oid).then_some(left);
        }
        Expr::Call {
            name: "unnest",
            args,
            ..
        } => {
            let array = user_type_expression_description(args.first()?, name, storage, txid)?;
            return catalog_array_element_description(array, name, storage, txid);
        }
        Expr::Call {
            name: function,
            args,
            ..
        } if matches!(
            *function,
            "lag" | "lead" | "first_value" | "last_value" | "nth_value"
        ) =>
        {
            return user_type_expression_description(args.first()?, name, storage, txid);
        }
        Expr::Call {
            name: "array_agg",
            args,
            ..
        } => {
            return user_type_array_description(args, name, storage, txid);
        }
        Expr::Call {
            name: "array_fill",
            args,
            ..
        } => {
            return user_type_array_description(args.get(..1)?, name, storage, txid);
        }
        Expr::Case {
            whens, otherwise, ..
        } => {
            let mut result = None;
            for value in whens
                .iter()
                .map(|(_, value)| *value)
                .chain(otherwise.iter().copied())
            {
                if matches!(value, Expr::Null) {
                    continue;
                }
                let next = user_type_expression_description(value, name, storage, txid)?;
                if result.is_some_and(|existing: ColDesc| existing.type_oid != next.type_oid) {
                    return None;
                }
                result = Some(next);
            }
            return result;
        }
        Expr::Array(elements) => {
            return user_type_array_description(elements, name, storage, txid);
        }
        Expr::Subscript { base, .. } => {
            let array = user_type_expression_description(base, name, storage, txid)?;
            return catalog_array_element_description(array, name, storage, txid);
        }
        Expr::Slice { base, .. } => {
            let array = user_type_expression_description(base, name, storage, txid)?;
            let (ctype, _) = super::exec::catalog_column_type(storage, txid, array.type_oid)?;
            return matches!(ctype, super::types::ColType::Array(_)).then_some(array);
        }
        Expr::Field { base, field } => {
            if let Some(base) = user_type_expression_description(base, name, storage, txid)
                && let Some((ColType::Composite(Some(creation)), _)) =
                    super::exec::catalog_column_type(storage, txid, base.type_oid)
            {
                let definition = storage.row_type_definition(creation, txid).ok()??;
                let field = definition
                    .active_fields()
                    .find(|candidate| candidate.name.as_str().eq_ignore_ascii_case(field))?;
                return Some(
                    ColDesc::new(
                        name,
                        storage.routine_type_oid(field.ctype, field.user_type, txid)?,
                        field.ctype.typlen(),
                    )
                    .with_type_mod(field.type_mod)
                    .with_collation(field.collation),
                );
            }
        }
        _ => {}
    }
    None
}

fn catalog_array_element_description<'q>(
    array: ColDesc<'q>,
    name: &'q str,
    storage: &Storage,
    txid: u32,
) -> Option<ColDesc<'q>> {
    let (ctype, _) = super::exec::catalog_column_type(storage, txid, array.type_oid)?;
    match ctype {
        super::types::ColType::Array(super::types::ArrElem::Enum(Some(slot))) => {
            Some(ColDesc::new(name, super::types::oid::enum_oid(slot), 4))
        }
        super::types::ColType::Array(super::types::ArrElem::Composite(Some(slot))) => Some(
            ColDesc::new(name, super::types::oid::composite_oid(slot), -1),
        ),
        super::types::ColType::Array(super::types::ArrElem::Domain { identity: slot, .. }) => {
            let target = crate::storage::TypeDefinitionTarget::by_creation(
                storage,
                crate::storage::NamedTypeKind::Domain,
                slot?,
            )
            .ok()?;
            let domain = storage.read_domain_definition(target, txid).ok()??;
            Some(ColDesc {
                type_oid: super::types::oid::domain_oid(domain.creation()),
                ..ColDesc::of_type(name, domain.base).with_type_mod(domain.base_type_mod)
            })
        }
        _ => None,
    }
}

/// Describes array-polymorphic functions through their catalog-resolved array
/// argument. Static inference cannot recover user element OIDs from casts, so
/// the output array is valid only when each supplied element proves it belongs
/// to that resolved element type.
fn catalog_array_operation_description<'q>(
    array_expression: &'q Expr<'q>,
    element_expressions: &[&'q Expr<'q>],
    name: &'q str,
    storage: &Storage,
    txid: u32,
) -> Option<ColDesc<'q>> {
    let array = user_type_expression_description(array_expression, name, storage, txid)?;
    let (ctype, _) = super::exec::catalog_column_type(storage, txid, array.type_oid)?;
    let super::types::ColType::Array(element) = ctype else {
        return None;
    };
    for expression in element_expressions {
        if matches!(expression, Expr::Null) {
            continue;
        }
        let value = user_type_expression_description(expression, name, storage, txid)?;
        let matches = match element {
            super::types::ArrElem::Enum(Some(slot)) => {
                value.type_oid == super::types::oid::enum_oid(slot)
            }
            super::types::ArrElem::Domain { identity: slot, .. } => storage
                .domain_base_type_for_oid(super::types::oid::domain_oid(slot?), txid)
                .is_some_and(|base| value.type_oid == base.oid()),
            _ => false,
        };
        if !matches {
            return None;
        }
    }
    Some(array)
}

/// Derives an array descriptor from one catalog-resolved element type. Arrays
/// of an explicitly cast domain use PostgreSQL's domain-array OID; expressions
/// that have already coerced a domain to its base type deliberately use that
/// base array instead.
fn user_type_array_description<'q>(
    elements: &[&'q Expr<'q>],
    name: &'q str,
    storage: &Storage,
    txid: u32,
) -> Option<ColDesc<'q>> {
    let first = elements
        .iter()
        .find(|element| !matches!(element, Expr::Null))?;
    if let Expr::Cast { type_name, .. } = first {
        let domain_name = type_name.strip_suffix("[]").unwrap_or(type_name);
        if let Some(slot) = storage.resolve_domain_slot(domain_name, txid)
            && elements.iter().all(|element| match element {
                Expr::Null => false,
                Expr::Cast {
                    type_name: candidate,
                    ..
                } => candidate.eq_ignore_ascii_case(type_name),
                _ => false,
            })
        {
            return Some(ColDesc::new(
                name,
                super::types::oid::domain_array_oid(storage.domain_for(slot, txid).creation()),
                -1,
            ));
        }
    }
    let element = user_type_expression_description(first, name, storage, txid)?;
    for next in elements.iter().filter(|next| !matches!(next, Expr::Null)) {
        let next = user_type_expression_description(next, name, storage, txid)?;
        if next.type_oid != element.type_oid {
            return None;
        }
    }
    let (ctype, _) = super::exec::catalog_column_type(storage, txid, element.type_oid)?;
    let array_element = super::types::ArrElem::from_coltype(ctype)?;
    Some(ColDesc::new(
        name,
        super::types::ColType::Array(array_element).oid(),
        -1,
    ))
}

/// Resolves an expression family whose result type is the common type of its
/// arguments. A catalog cast is useful evidence only when every non-null
/// argument carries that same result type; otherwise normal PostgreSQL
/// coercion inference remains authoritative.
fn matching_user_type_description<'q>(
    arguments: &[&'q Expr<'q>],
    name: &'q str,
    storage: &Storage,
    txid: u32,
) -> Option<ColDesc<'q>> {
    let mut result = None;
    for argument in arguments {
        if matches!(argument, Expr::Null) {
            continue;
        }
        let description = user_type_expression_description(argument, name, storage, txid)?;
        if result.is_some_and(|existing: ColDesc| existing.type_oid != description.type_oid) {
            return None;
        }
        result = Some(description);
    }
    result
}

/// Emits one `ColDesc` per field of a `(record).*` expansion against a join
/// scope, resolving whole-row bases to their table's columns. Returns the new
/// column count.
#[expect(
    clippy::too_many_arguments,
    reason = "description reads the enclosing levels' columns explicitly"
)]
fn describe_scope_record_star<'q>(
    base: &Expr<'_>,
    scope: &QueryScope<'_>,
    outer: Option<&dyn ColumnLookup<'_>>,
    storage: &Storage,
    txid: u32,
    arena: &'q Arena,
    out: &mut [ColDesc<'q>],
    mut n: usize,
) -> Result<usize, SqlError> {
    let mut push = |desc: ColDesc<'_>, n: &mut usize| -> Result<(), SqlError> {
        if *n == out.len() {
            return Err(sql_err!(
                sqlstate::TOO_MANY_COLUMNS,
                "target lists can have at most 1664 entries"
            ));
        }
        out[*n] = ColDesc {
            name: arena.alloc_str(desc.name).map_err(|_| arena_full())?,
            type_oid: desc.type_oid,
            typlen: desc.typlen,
            type_mod: desc.type_mod,
            collation: desc.collation,
            collation_derivation: desc.collation_derivation,
        };
        *n += 1;
        Ok(())
    };
    let resolver = CatalogScopeCols {
        scope,
        outer,
        storage,
        txid,
        arena,
    };
    // A PL/pgSQL `record` variable without a named composite value reaches
    // the query as a parameter of type `record`, whose fields parse analysis
    // cannot expand.
    if let (
        Some(outer),
        Expr::Column {
            qualifier: None,
            name,
        },
    ) = (outer, base)
        && scope.source(name).is_err()
        && scope
            .find_column(None, name)
            .is_err_and(|error| error.sqlstate == sqlstate::UNDEFINED_COLUMN)
        && unregistered_record_variable(outer, name)
    {
        return Err(record_type_not_registered());
    }
    super::exec::reject_scalar_expansion(base, &resolver, storage, txid)?;
    match base {
        Expr::Call {
            kind: super::ast::CallKind::SqlSyntax,
            name,
            ..
        } if name.eq_ignore_ascii_case("row") => {
            super::exec::check_row_field_types(base, &resolver)?;
            let mut error = None;
            let mut index = 0usize;
            super::exec::record_shape_metadata(base, &resolver, |_, meta| {
                if error.is_none() {
                    error = push(
                        ColDesc::new(
                            super::exec::RECORD_FIELD_NAMES[index],
                            meta.type_oid,
                            meta.ctype.typlen(),
                        )
                        .with_type_mod(meta.type_mod)
                        .with_collation(meta.collation),
                        &mut n,
                    )
                    .err();
                }
                index += 1;
            })?
            .ok_or_else(|| super::exec::could_not_identify("*"))?;
            if let Some(error) = error {
                return Err(error);
            }
        }
        Expr::WholeRow(table)
        | Expr::Column {
            qualifier: None,
            name: table,
        } if scope.source(table).is_ok()
            && (matches!(base, Expr::WholeRow(_))
                || scope
                    .find_column(None, table)
                    .is_err_and(|error| error.sqlstate == sqlstate::UNDEFINED_COLUMN)) =>
        {
            let source = scope.source(table)?;
            for column in source.first..source.first + source.n_columns {
                push(
                    describe_scope_column(
                        scope,
                        ResolvedColumn::Table(source.table, column),
                        storage,
                        txid,
                        arena,
                    )?,
                    &mut n,
                )?;
            }
        }
        Expr::Call { name, .. } if super::exec::builtin_record_srf_call(base, &resolver)? => {
            let mut index = 0;
            while let Some((field, ctype)) = super::exec::builtin_record_srf_field_pub(name, index)
            {
                push(ColDesc::of_type(field, ctype), &mut n)?;
                index += 1;
            }
        }
        Expr::Call { name, args, .. }
            if super::exec::builtin_call(base, &resolver)?
                && matches!(
                    *name,
                    "json_populate_record"
                        | "jsonb_populate_record"
                        | "json_populate_recordset"
                        | "jsonb_populate_recordset"
                ) =>
        {
            return describe_scope_record_star(
                args.first().copied().ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "populate_record argument count"
                    )
                })?,
                scope,
                outer,
                storage,
                txid,
                arena,
                out,
                n,
            );
        }
        Expr::Call {
            kind,
            name,
            bound_oid,
            args,
            argument_names,
            variadic,
            ..
        } => {
            if args.len() > crate::storage::MAX_ROUTINE_ARGUMENTS {
                return Err(sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "too many function arguments"
                ));
            }
            let mut argument_oids =
                [super::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
            for (index, argument) in args.iter().enumerate() {
                argument_oids[index] =
                    super::exec::infer_routine_argument_oid(argument, &resolver)?;
            }
            let mut index = 0usize;
            while let Some((field_name, meta)) = super::exec::ColTypeResolver::routine_record_field(
                &resolver,
                name,
                *kind,
                *bound_oid,
                argument_names,
                *variadic,
                &argument_oids[..args.len()],
                index,
            ) {
                push(
                    ColDesc::new(field_name.as_str(), meta.type_oid, meta.ctype.typlen())
                        .with_type_mod(meta.type_mod)
                        .with_collation(meta.collation),
                    &mut n,
                )?;
                index += 1;
            }
            if index == 0 {
                return Err(super::exec::row_expansion_error(base, &resolver));
            }
        }
        // An enclosing level's row named bare (a trigger's `NEW`).
        Expr::Column {
            qualifier: None,
            name,
        } if scope.find_column(None, name).is_err()
            && outer.is_some_and(|outer| {
                outer.col_type(None, name).is_none() && outer.whole_row_type(name).is_some()
            }) =>
        {
            let mut index = 0usize;
            while let Some((field, meta)) =
                super::exec::ColTypeResolver::whole_row_field(&resolver, name, index)
            {
                push(
                    ColDesc::new(field.as_str(), meta.type_oid, meta.ctype.typlen())
                        .with_type_mod(meta.type_mod)
                        .with_collation(meta.collation),
                    &mut n,
                )?;
                index += 1;
            }
        }
        _ => {
            let slot = super::exec::expanded_row_type(base, &resolver, storage, txid)?;
            if let Some(slot) = slot {
                let definition = storage.row_type_definition(slot, txid)?.ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "composite type no longer exists"
                    )
                })?;
                for field in definition.active_fields() {
                    let type_oid = storage
                        .routine_type_oid(field.ctype, field.user_type, txid)
                        .ok_or_else(|| {
                            sql_err!(
                                sqlstate::UNDEFINED_OBJECT,
                                "record field's declared type is unavailable"
                            )
                        })?;
                    push(
                        ColDesc::new(field.name.as_str(), type_oid, field.ctype.typlen())
                            .with_type_mod(field.type_mod)
                            .with_collation(field.collation),
                        &mut n,
                    )?;
                }
                return Ok(n);
            }
            let Some(handle) = super::exec::expr_record_handle_pub(base, &resolver) else {
                return Err(super::exec::row_expansion_error(base, &resolver));
            };
            let mut push_err = None;
            super::exec::visit_record_shape_metadata_pub(handle, |field_name, meta| {
                if push_err.is_some() {
                    return;
                }
                if let Err(error) = push(
                    ColDesc::new(field_name, meta.type_oid, meta.ctype.typlen())
                        .with_type_mod(meta.type_mod)
                        .with_collation(meta.collation),
                    &mut n,
                ) {
                    push_err = Some(error);
                }
            });
            if let Some(error) = push_err {
                return Err(error);
            }
            return Ok(n);
        }
    }
    Ok(n)
}

/// Resolves column types across all tables in a join scope.
/// Aggregate argument types inside a query that has outer references, such
/// as PL/pgSQL variables: the query's own columns first, then the outer ones.
/// Without outer references the query's columns alone resolve them.
fn aggregate_outer_columns<'s, 'd, 'o, 'r, 'c>(
    scope: Option<&'s QueryScope<'d>>,
    outer: Option<&'o dyn ColumnLookup<'r>>,
    storage: &'c Storage,
    txid: u32,
    arena: &'c Arena,
) -> Option<subquery::SubqueryColumns<'s, 'd, 'o, 'r, 'c>> {
    outer.map(|outer| subquery::SubqueryColumns {
        scope,
        outer: Some(outer),
        catalog: super::exec::CatalogCols {
            remote_ctid: false,
            definition: None,
            alias: None,
            output_aliases: &[],
            storage,
            txid,
            arena,
        },
    })
}

pub(super) struct ScopeCols<'s, 'd>(pub(super) &'s QueryScope<'d>);
impl super::exec::ColTypeResolver for ScopeCols<'_, '_> {
    fn is_empty_scope(&self) -> bool {
        self.0.n == 0
    }

    fn resolve(&self, qualifier: Option<&str>, name: &str) -> Result<ColType, SqlError> {
        let entry = self.0.find_column(qualifier, name)?;
        Ok(self.0.output_type(entry))
    }

    fn column_meta(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<super::exec::StaticTypeMeta> {
        let entry = self.0.probe_column(qualifier, name)?;
        let ctype = self.0.output_type(entry);
        let type_mod = match entry {
            scope::ResolvedColumn::Table(table, column) => {
                self.0.defs.get(table)?.columns.get(column)?.type_mod
            }
            scope::ResolvedColumn::Merged(merged) => self.0.merged[merged].type_mod,
            scope::ResolvedColumn::TableOid(_) => -1,
        };
        Some(super::exec::StaticTypeMeta {
            ctype,
            type_oid: ctype.oid(),
            type_mod,
            collation: self.0.output_collation(entry),
        })
    }

    fn is_whole_row(&self, name: &str) -> bool {
        self.0.qualified_star_columns(name).is_ok()
    }

    fn whole_row_scalar_type(&self, name: &str) -> Option<ColType> {
        self.0.func_scalar_type(name)
    }

    fn whole_row_composite_type(&self, name: &str) -> Option<ColType> {
        self.0
            .whole_row_type(name)
            .filter(|ctype| matches!(ctype, ColType::Composite(_)))
    }

    fn table_columns(&self, name: &str) -> Option<&[ColumnMeta]> {
        let source = self.0.source(name).ok()?;
        Some(self.0.source_columns(source))
    }

    fn whole_row_field(
        &self,
        name: &str,
        index: usize,
    ) -> Option<(crate::util::StackStr<64>, super::exec::StaticTypeMeta)> {
        let entry = self.0.qualified_star_entry(name, index).ok()?;
        let field_name = self.0.output_name(entry);
        Some((
            crate::util::StackStr::from_str(field_name),
            self.column_meta(Some(name), field_name)?,
        ))
    }

    fn record_column_handle(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        let entry = self.0.probe_column(qualifier, name)?;
        if self.0.output_type(entry) != ColType::Record {
            return None;
        }
        match entry {
            scope::ResolvedColumn::Table(t, c) => Some(self.0.defs.get(t)?.columns[c].type_mod),
            _ => None,
        }
    }
}

/// Static types over one query level's FROM items, then the chain of
/// enclosing queries (and routine variables) that `outer` resolves.
pub(crate) struct CatalogScopeCols<'scope, 'definition, 'outer_definition, 'storage> {
    pub(crate) scope: &'scope QueryScope<'definition>,
    pub(crate) outer: Option<&'scope dyn ColumnLookup<'outer_definition>>,
    pub(crate) storage: &'storage Storage,
    pub(crate) txid: u32,
    pub(crate) arena: &'storage Arena,
}

impl CatalogScopeCols<'_, '_, '_, '_> {
    /// Answers from the enclosing queries' column types, read through their
    /// lookup, or None at the outermost query.
    fn outer_types<R>(
        &self,
        read: impl FnOnce(&super::eval::RuntimeColumnTypes<'_, '_>) -> R,
    ) -> Option<R> {
        let outer = self.outer?;
        let catalog = storage_catalog(self.storage, self.arena, self.txid);
        Some(read(&super::eval::RuntimeColumnTypes {
            row: outer,
            catalog: Some(&catalog),
        }))
    }
}

impl super::exec::ColTypeResolver for CatalogScopeCols<'_, '_, '_, '_> {
    fn schema_exists(&self, name: &str) -> Option<bool> {
        Some(super::catalog::explicit_namespace_exists(
            self.storage,
            self.txid,
            name,
        ))
    }

    fn validate_enum_input_literal(&self, text: &str, target_oid: i32) -> Result<(), SqlError> {
        super::catalog::validate_enum_input_literal(
            self.storage,
            self.txid,
            text,
            target_oid,
            self.arena,
        )
    }

    fn validate_literal_input(&self, text: &str, target_oid: i32) -> Result<(), SqlError> {
        crate::sql::catalog::validate_literal_input(
            self.storage,
            self.txid,
            text,
            target_oid,
            self.arena,
        )
    }

    fn validate_call_literal_inputs(
        &self,
        selection: crate::sql::eval::RoutineCallSelection,
        args: &[&crate::sql::ast::Expr<'_>],
        argument_names: &[Option<&str>],
        variadic: bool,
    ) -> Result<(), SqlError> {
        crate::sql::catalog::validate_call_literal_inputs(
            self.storage,
            self.txid,
            selection,
            args,
            argument_names,
            variadic,
            self.arena,
        )
    }

    fn is_empty_scope(&self) -> bool {
        self.scope.n == 0 && self.outer.is_none_or(|outer| outer.is_empty_scope())
    }

    fn type_name_fixed(&self, oid: i32) -> Result<Option<crate::util::StackStr<260>>, SqlError> {
        Ok(
            super::catalog::user_type_name_fixed(self.storage, self.txid, oid)?
                .or_else(|| super::exec::builtin_type_name_fixed(oid)),
        )
    }

    fn operator_first_argument_type(
        &self,
        name: &str,
        left: i32,
        right: i32,
    ) -> Result<Option<super::exec::StaticTypeMeta>, SqlError> {
        super::exec::catalog_operator_first_argument_type(
            self.storage,
            self.txid,
            name,
            left,
            right,
        )
    }

    fn subquery_type(&self, expression: &Expr<'_>) -> Result<Option<(i32, i16)>, SqlError> {
        let schema = ScopeSchema(self.scope);
        let outer = Chained {
            inner: &schema,
            outer: self.outer,
        };
        subquery_expression_type(expression, self.storage, self.txid, self.arena, &outer)
            .map(|oid| oid.map(|oid| (oid, ColType::from_oid(oid).map_or(-1, ColType::typlen))))
    }

    fn validate_explicit_cast(
        &self,
        source_oid: i32,
        target_oid: i32,
        target: ColType,
    ) -> Result<(), SqlError> {
        super::catalog::validate_explicit_cast(
            self.storage,
            self.txid,
            source_oid,
            target_oid,
            target,
        )
    }

    fn resolve(&self, qualifier: Option<&str>, name: &str) -> Result<ColType, SqlError> {
        match self.scope.find_column(qualifier, name) {
            Ok(entry) => Ok(self.scope.output_type(entry)),
            Err(error)
                if matches!(
                    error.sqlstate.as_str(),
                    sqlstate::UNDEFINED_COLUMN | sqlstate::UNDEFINED_TABLE
                ) =>
            {
                if qualifier
                    .is_some_and(|qualifier| self.scope.qualified_star_columns(qualifier).is_ok())
                {
                    return Err(error);
                }
                self.outer_types(|outer| {
                    super::exec::ColTypeResolver::resolve(outer, qualifier, name)
                })
                .unwrap_or(Err(error))
                .or_else(|error| {
                    // A bare name of an enclosing row (a trigger's `NEW`) is
                    // its whole row.
                    match (qualifier, self.outer) {
                        (None, Some(outer)) => outer.whole_row_type(name).ok_or(error),
                        _ => Err(error),
                    }
                })
                .map_err(|error| {
                    let mut suggestion =
                        crate::sql::column_suggestion::ColumnSuggestion::new(qualifier, name);
                    self.scope.suggest_columns(&mut suggestion);
                    if let Some(outer) = self.outer {
                        outer.suggest_columns(&mut suggestion);
                    }
                    crate::sql::error_position::with_column_suggestion(error, &suggestion)
                })
            }
            Err(error) => Err(error),
        }
    }

    fn column_meta(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<super::exec::StaticTypeMeta> {
        match self.scope.find_column(qualifier, name) {
            Ok(entry) => scope_column_metadata(self.scope, entry, self.storage, self.txid),
            Err(error)
                if matches!(
                    error.sqlstate.as_str(),
                    sqlstate::UNDEFINED_COLUMN | sqlstate::UNDEFINED_TABLE
                ) =>
            {
                if qualifier
                    .is_some_and(|qualifier| self.scope.qualified_star_columns(qualifier).is_ok())
                {
                    return None;
                }
                self.outer_types(|outer| {
                    super::exec::ColTypeResolver::column_meta(outer, qualifier, name)
                })?
            }
            Err(_) => None,
        }
    }

    fn domain_base_type(&self, type_oid: i32) -> Option<ColType> {
        self.storage.domain_base_type_for_oid(type_oid, self.txid)
    }

    fn select_common_type(&self, inputs: &[i32]) -> Result<i32, crate::storage::CommonTypeFailure> {
        self.storage.select_common_type(inputs, self.txid)
    }

    fn named_type_oid(&self, type_name: &str) -> Option<i32> {
        super::catalog::user_type_oid(self.storage, self.txid, type_name)
            .or_else(|| ColType::from_sql_name(type_name).map(ColType::oid))
    }

    fn operator_result(
        &self,
        name: &str,
        left_oid: i32,
        right_oid: i32,
    ) -> Option<super::exec::StaticTypeMeta> {
        let slot = self
            .storage
            .operator_slot_for_oids(None, name, Some(left_oid), Some(right_oid), self.txid)
            .ok()??;
        let result = self
            .storage
            .operator_for(slot, self.txid)
            .implementation
            .result()?;
        let ctype = result.ctype;
        Some(super::exec::StaticTypeMeta {
            type_oid: self
                .storage
                .routine_type_oid(ctype, result.user_type, self.txid)?,
            ctype,
            type_mod: -1,
            collation: if ctype.is_collatable() {
                super::ast::Collation::Default
            } else {
                super::ast::Collation::None
            },
        })
    }

    fn routine_call_selection(
        &self,
        name: &str,
        kind: super::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
    ) -> Option<crate::storage::RoutineCallSelection> {
        Some(if kind == super::ast::CallKind::SqlSyntax {
            crate::storage::RoutineCallSelection::Absent
        } else if let Some(oid) = bound_oid {
            self.storage.routine_slot_by_oid(oid, self.txid).map_or(
                crate::storage::RoutineCallSelection::Absent,
                crate::storage::RoutineCallSelection::Stored,
            )
        } else {
            self.storage.select_routine_call(
                name,
                argument_names,
                arguments,
                variadic,
                self.txid,
                crate::storage::RoutineCallKind::Function,
            )
        })
    }

    fn routine_result(
        &self,
        name: &str,
        kind: super::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
    ) -> Option<super::exec::StaticTypeMeta> {
        if kind == super::ast::CallKind::SqlSyntax
            && let Some((schema, operator)) = super::ast::catalog_operator_call(name)
        {
            if !(1..=2).contains(&arguments.len()) {
                return None;
            }
            if let Some(ctype) = builtin_operator_call_result(schema, operator, arguments) {
                return Some(super::exec::StaticTypeMeta {
                    type_oid: ctype.oid(),
                    ctype,
                    type_mod: -1,
                    collation: if ctype.is_collatable() {
                        super::ast::Collation::Default
                    } else {
                        super::ast::Collation::None
                    },
                });
            }
            let (left_oid, right_oid) = if arguments.len() == 1 {
                (None, Some(arguments[0]))
            } else {
                (Some(arguments[0]), Some(arguments[1]))
            };
            let slot = self
                .storage
                .operator_slot_for_oids(schema, operator, left_oid, right_oid, self.txid)
                .ok()??;
            let result = self
                .storage
                .operator_for(slot, self.txid)
                .implementation
                .result()?;
            let ctype = result.ctype;
            return Some(super::exec::StaticTypeMeta {
                type_oid: self.storage.routine_type_oid(
                    result.ctype,
                    result.user_type,
                    self.txid,
                )?,
                ctype,
                type_mod: -1,
                collation: if ctype.is_collatable() {
                    super::ast::Collation::Default
                } else {
                    super::ast::Collation::None
                },
            });
        }
        if kind == super::ast::CallKind::SqlSyntax {
            return None;
        }
        if let Some(crate::storage::RoutineCallSelection::Builtin { oid, .. }) =
            self.routine_call_selection(name, kind, bound_oid, argument_names, variadic, arguments)
        {
            return super::exec::catalog_builtin_call_result_metadata(
                self.storage,
                self.txid,
                oid,
                argument_names,
                arguments,
                variadic,
            );
        }
        let result = super::exec::user_routine_call_result(
            self.storage,
            self.txid,
            name,
            bound_oid,
            argument_names,
            arguments,
            variadic,
        )?;
        let ctype = result.ctype;
        Some(super::exec::StaticTypeMeta {
            type_oid: self
                .storage
                .routine_type_oid(result.ctype, result.user_type, self.txid)?,
            ctype,
            type_mod: -1,
            collation: if ctype.is_collatable() {
                super::ast::Collation::Default
            } else {
                super::ast::Collation::None
            },
        })
    }

    fn routine_record_field(
        &self,
        name: &str,
        kind: super::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
        index: usize,
    ) -> Option<(crate::util::StackStr<64>, super::exec::StaticTypeMeta)> {
        if kind == super::ast::CallKind::SqlSyntax {
            return None;
        }
        if matches!(
            self.routine_call_selection(name, kind, bound_oid, argument_names, variadic, arguments),
            Some(crate::storage::RoutineCallSelection::Builtin { .. })
        ) && let Some((field, type_oid, ctype)) =
            super::catalog::intrinsic_record_field(name, arguments, index)
        {
            return Some((
                crate::util::StackStr::from_str(field),
                super::exec::StaticTypeMeta {
                    type_oid,
                    ctype,
                    type_mod: -1,
                    collation: if ctype.is_collatable() {
                        super::ast::Collation::Default
                    } else {
                        super::ast::Collation::None
                    },
                },
            ));
        }
        let slot = if let Some(oid) = bound_oid {
            self.storage.routine_slot_by_oid(oid, self.txid)?
        } else if argument_names.is_empty() {
            if variadic {
                self.storage
                    .routine_slot_for_function_call_syntax_oids(name, arguments, true, self.txid)?
            } else {
                self.storage
                    .routine_slot_for_function_call_oids(name, arguments, self.txid)?
            }
        } else {
            self.storage.routine_slot_for_named_function_call_oids(
                name,
                argument_names,
                arguments,
                variadic,
                self.txid,
            )?
        };
        super::exec::catalog_routine_record_field(
            self.storage,
            self.txid,
            slot,
            argument_names,
            variadic,
            arguments,
            index,
        )
    }

    fn composite_field(
        &self,
        slot: Option<crate::storage::TypeCreation>,
        field: &str,
    ) -> Option<super::exec::StaticTypeMeta> {
        super::exec::catalog_composite_field(self.storage, self.txid, slot, field)
    }

    fn visit_composite_fields(
        &self,
        slot: Option<crate::storage::TypeCreation>,
        visit: &mut dyn FnMut(&str, super::exec::StaticTypeMeta),
    ) -> Option<usize> {
        super::exec::visit_catalog_composite_fields(self.storage, self.txid, slot, visit)
    }

    fn visit_named_composite_fields(
        &self,
        type_name: &str,
        visit: &mut dyn FnMut(&str, crate::sql::exec::StaticTypeMeta),
    ) -> Result<Option<usize>, SqlError> {
        crate::sql::exec::visit_catalog_rowtype_fields(
            self.storage,
            self.txid,
            type_name,
            self.arena,
            visit,
        )
    }

    fn is_whole_row(&self, name: &str) -> bool {
        self.scope.qualified_star_columns(name).is_ok()
            || self
                .outer
                .is_some_and(|outer| outer.whole_row_type(name).is_some())
    }

    fn whole_row_scalar_type(&self, name: &str) -> Option<ColType> {
        self.scope.func_scalar_type(name).or_else(|| {
            self.outer_types(|outer| {
                super::exec::ColTypeResolver::whole_row_scalar_type(outer, name)
            })?
        })
    }

    fn whole_row_composite_type(&self, name: &str) -> Option<ColType> {
        let composite = |scope: &QueryScope<'_>| {
            scope
                .whole_row_type(name)
                .filter(|ctype| matches!(ctype, ColType::Composite(_)))
        };
        if self.scope.qualified_star_columns(name).is_ok() {
            return composite(self.scope);
        }
        self.outer
            .and_then(|outer| outer.whole_row_type(name))
            .filter(|ctype| matches!(ctype, ColType::Composite(_)))
    }

    fn table_columns(&self, name: &str) -> Option<&[ColumnMeta]> {
        let source = self.scope.source(name).ok()?;
        Some(self.scope.source_columns(source))
    }

    fn whole_row_field(
        &self,
        name: &str,
        index: usize,
    ) -> Option<(crate::util::StackStr<64>, super::exec::StaticTypeMeta)> {
        fn field(
            scope: &QueryScope<'_>,
            name: &str,
            index: usize,
            storage: &Storage,
            txid: u32,
        ) -> Option<(crate::util::StackStr<64>, super::exec::StaticTypeMeta)> {
            let entry = scope.qualified_star_entry(name, index).ok()?;
            Some((
                crate::util::StackStr::from_str(scope.output_name(entry)),
                scope_column_metadata(scope, entry, storage, txid)?,
            ))
        }
        if self.scope.qualified_star_columns(name).is_ok() {
            field(self.scope, name, index, self.storage, self.txid)
        } else {
            self.outer_types(|outer| {
                super::exec::ColTypeResolver::whole_row_field(outer, name, index)
            })?
        }
    }

    fn record_column_handle(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        fn handle(scope: &QueryScope<'_>, entry: ResolvedColumn) -> Option<i32> {
            if scope.output_type(entry) != ColType::Record {
                return None;
            }
            match entry {
                ResolvedColumn::Table(table, column) => {
                    Some(scope.defs.get(table)?.columns[column].type_mod)
                }
                ResolvedColumn::Merged(_) | ResolvedColumn::TableOid(_) => None,
            }
        }
        match self.scope.find_column(qualifier, name) {
            Ok(entry) => handle(self.scope, entry),
            Err(error)
                if matches!(
                    error.sqlstate.as_str(),
                    sqlstate::UNDEFINED_COLUMN | sqlstate::UNDEFINED_TABLE
                ) =>
            {
                self.outer_types(|outer| {
                    super::exec::ColTypeResolver::record_column_handle(outer, qualifier, name)
                })?
            }
            Err(_) => None,
        }
    }
}

fn scope_column_metadata(
    scope: &QueryScope<'_>,
    entry: ResolvedColumn,
    storage: &Storage,
    txid: u32,
) -> Option<super::exec::StaticTypeMeta> {
    let ctype = scope.output_type(entry);
    let (type_oid, type_mod) = match entry {
        ResolvedColumn::Table(table, column) => {
            let column = scope.defs.get(table)?.columns.get(column)?;
            (
                storage.routine_type_oid(column.ctype, column.user_type, txid)?,
                column.type_mod,
            )
        }
        ResolvedColumn::Merged(merged) => {
            let merged = &scope.merged[merged];
            // Sides of one type keep it (an enum, composite or domain);
            // `select_common_type` of others reads base types.
            let &(table, column) = merged.parts.last().expect("a merged column has parts");
            let left = scope_column_metadata(scope, merged.left, storage, txid)?.type_oid;
            let right =
                scope_column_metadata(scope, ResolvedColumn::Table(table, column), storage, txid)?
                    .type_oid;
            let type_oid = if left == right { left } else { ctype.oid() };
            (type_oid, merged.type_mod)
        }
        ResolvedColumn::TableOid(_) => (ctype.oid(), -1),
    };
    Some(super::exec::StaticTypeMeta {
        ctype,
        type_oid,
        type_mod,
        collation: scope.output_collation(entry),
    })
}

fn scope_column_type_mod(
    scope: &QueryScope<'_>,
    outer: Option<&dyn ColumnLookup<'_>>,
    qualifier: Option<&str>,
    name: &str,
) -> i32 {
    match scope.find_column(qualifier, name) {
        Ok(ResolvedColumn::Table(table, column)) => {
            scope.defs.get(table).expect("resolved").columns[column].type_mod
        }
        Ok(ResolvedColumn::Merged(merged)) => scope.merged[merged].type_mod,
        Ok(ResolvedColumn::TableOid(_)) => -1,
        Err(error)
            if matches!(
                error.sqlstate.as_str(),
                sqlstate::UNDEFINED_COLUMN | sqlstate::UNDEFINED_TABLE
            ) =>
        {
            outer.map_or(-1, |outer| outer.column_type_mod(qualifier, name))
        }
        Err(_) => -1,
    }
}

/// Projection offsets include catalog-declared fields, including without FROM.
/// An unknown shape cannot silently reserve zero output columns. `outer` is
/// the enclosing levels' columns (a PL/pgSQL routine's variables among them).
pub(super) fn record_star_width(
    base: &Expr<'_>,
    scope: Option<&QueryScope<'_>>,
    outer: Option<&dyn ColumnLookup<'_>>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<usize, SqlError> {
    if let Some(scope) = scope {
        let table = match base {
            Expr::WholeRow(table) => Some(*table),
            Expr::Column {
                qualifier: None,
                name,
            } if scope
                .find_column(None, name)
                .is_err_and(|error| error.sqlstate == sqlstate::UNDEFINED_COLUMN) =>
            {
                Some(*name)
            }
            _ => None,
        };
        if let Some(table) = table
            && scope.qualified_star_columns(table).is_ok()
        {
            return scope.qualified_star_columns(table);
        }
    }
    let scoped;
    let singleton;
    let enclosed;
    let fromless;
    let columns: &dyn super::exec::ColTypeResolver = match (scope, outer) {
        (Some(scope), _) => {
            scoped = CatalogScopeCols {
                scope,
                outer,
                storage,
                txid,
                arena,
            };
            &scoped
        }
        // A FROM-less level still reads the enclosing levels.
        (None, Some(_)) => {
            singleton = QueryScope::singleton(storage, txid, arena)?;
            enclosed = CatalogScopeCols {
                scope: &singleton,
                outer,
                storage,
                txid,
                arena,
            };
            &enclosed
        }
        (None, None) => {
            fromless = super::exec::CatalogCols {
                remote_ctid: false,
                definition: None,
                alias: None,
                output_aliases: &[],
                storage,
                txid,
                arena,
            };
            &fromless
        }
    };
    super::exec::record_shape_metadata(base, columns, |_, _| {})?
        .ok_or_else(|| super::exec::row_expansion_error(base, columns))
}

fn infer_scope_type(
    expression: &Expr,
    scope: &QueryScope,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<(i32, i16), SqlError> {
    let columns = CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    };
    let (oid, typlen) = super::exec::infer_type_res(expression, &columns)?;
    if oid == super::types::oid::UNKNOWN {
        Ok((super::types::oid::TEXT, -1))
    } else {
        Ok((oid, typlen))
    }
}

/// Whether `target` occurs within `e` (pointer identity, expression-level
/// walk — nested subquery bodies evaluate their own subqueries).
fn expr_contains_node<'a>(e: &'a Expr<'a>, target: *const Expr<'a>) -> bool {
    if core::ptr::eq(e, target) {
        return true;
    }
    let mut found = false;
    let _ = walk_children(e, &mut |c| {
        if expr_contains_node(c, target) {
            found = true;
        }
        Ok(())
    });
    found
}

/// A semi-join's recheck in PostgreSQL's EvalPlanQual: the subquery row the
/// version `first` matched first, in scan order, must also satisfy the
/// subquery's `WHERE` with the locked row's `latest` version. The match
/// order follows pos3ql's scan, which PostgreSQL's choice equals for a
/// sequential scan of one relation.
#[allow(clippy::too_many_arguments)]
pub(crate) fn semi_join_first_match_passes<'a>(
    storage: &Storage,
    select: &'a Select<'a>,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    first: &dyn ColumnLookup<'a>,
    latest: &dyn ColumnLookup<'a>,
    sequences: Option<&dyn SequenceAccess>,
) -> Result<bool, SqlError> {
    let from = select.from.as_ref().ok_or_else(|| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a semi-join recheck has no FROM clause"
        )
    })?;
    let where_clause = select.where_clause;
    let scope = QueryScope::resolve_exec_outer(
        storage,
        from,
        where_clause,
        txid,
        arena,
        params,
        sequences,
        Some(first),
    )?;
    let subs = uncorrelated_subquery_hooks(
        &[where_clause],
        storage,
        txid,
        DeferredRuns::Query(storage),
        arena,
        params,
        Some(first),
        sequences,
    )?;
    let correlated_subqueries = ProceduralSubqueries { storage, txid };
    let catalog = storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        subs: Some(&subs),
        subquery_executor: Some(&correlated_subqueries),
        catalog: Some(&catalog),
        sequences,
        ..super::eval::NO_HOOKS
    };
    let expressions: &[&Expr<'a>] = match where_clause {
        Some(predicate) => &[predicate],
        None => &[],
    };
    let pax_columns = pax_column_demand(&scope, from, expressions);
    let retain_match = core::cell::Cell::new(false);
    let mut passes = None;
    scan_source_recycling_retaining_match_with_pax_columns(
        storage,
        &scope,
        from,
        txid,
        where_clause,
        arena,
        params,
        &hooks,
        Some(first),
        pax_columns,
        &retain_match,
        &mut |inner| {
            let again = Chained {
                inner,
                outer: Some(latest),
            };
            passes = Some(match where_clause {
                Some(predicate) => plan::where_passes(predicate, arena, params, &again, &hooks)?,
                None => true,
            });
            Ok(false)
        },
    )?;
    Ok(passes.unwrap_or(false))
}

/// For `UPDATE ... FROM` / `DELETE ... USING`: enumerates the extra tables in
/// `from`, resolving the target row's columns through `target` (as the outer
/// scope), and invokes `on_match` with a combined lookup for the FIRST joined
/// row that satisfies `where_clause`. Returns whether any match was found.
/// `matched_row` receives that row's FROM item values.
#[allow(clippy::too_many_arguments)]
pub fn first_from_match<'a, 'r>(
    storage: &Storage,
    from: &'a FromClause<'a>,
    txid: u32,
    where_clause: Option<&'a Expr<'a>>,
    observed: &[&'a Expr<'a>],
    arena: &'a Arena,
    params: &[Datum<'a>],
    target: &dyn ColumnLookup<'a>,
    on_match: &mut dyn FnMut(&dyn ColumnLookup<'a>) -> Result<(), SqlError>,
    sequences: Option<&dyn SequenceAccess>,
    matched_row: Option<MatchedFromRow<'_, 'r>>,
    hashed: Option<&'a [u64]>,
) -> Result<bool, SqlError> {
    let mut found = false;
    let mut matched_row = matched_row;
    joined_from::scan_from_matches(
        storage,
        from,
        txid,
        where_clause,
        observed,
        false,
        arena,
        params,
        target,
        sequences,
        hashed,
        &mut |row, joined, _| {
            if let Some(matched_row) = matched_row.as_mut() {
                *matched_row.values = detached_join_values(row, arena, matched_row.arena)?;
            }
            on_match(joined)?;
            found = true;
            Ok(false) // stop at the first match (PostgreSQL uses one arbitrary row)
        },
    )?;
    Ok(found)
}

/// Receives the FROM items' values of the row `first_from_match` selects.
pub struct MatchedFromRow<'m, 'r> {
    pub arena: &'r Arena,
    pub values: &'m mut &'r [Datum<'r>],
}

/// Copies every source's visible columns of a joined row, in FROM order and
/// with a null-extended source as NULLs, then each source's `tableoid` (the
/// leaf table its row came from; NULL for a source storing no rows), so
/// they outlive the scan and any storage change made before the row is used.
fn detached_join_values<'a, 'r>(
    row: &JoinRow<'_, 'a, '_>,
    scratch: &'a Arena,
    arena: &'r Arena,
) -> Result<&'r [Datum<'r>], SqlError> {
    let columns = row.scope.stored_columns();
    let values = scratch
        .alloc_slice_with(columns + row.scope.n, |_| Datum::Null)
        .map_err(|_| arena_full())?;
    let mut offset = 0;
    for table in 0..row.scope.n {
        let width = row.scope.stored_width(table);
        if let Some(source) = row.table_values(table).filter(|source| !source.is_empty()) {
            values[offset..offset + width].copy_from_slice(&source[..width]);
        }
        offset += width;
        if row.scope.stores_rows(table) {
            values[columns + table] = row.table_oid(table)?;
        }
    }
    Ok(crate::sql::exec::detached_values(values, arena)?)
}

/// The FROM item for a DML target, which includes inheritance descendants.
/// PostgreSQL's analysis errors for aggregates in an `INSERT`, `UPDATE` or
/// `DELETE`: none of the statement's own level may appear in its `VALUES`,
/// `WHERE`, `RETURNING` or `SET` clauses, checked in PostgreSQL's order.
pub(crate) fn check_data_modification_aggregates<'a>(
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    statement: &Stmt<'a>,
) -> Result<(), SqlError> {
    let mut values: &[&[&Expr<'a>]] = &[];
    let (table, alias, extra, where_clause, returning, assignments) = match statement {
        Stmt::Insert(insert) => {
            values = insert.rows;
            (
                insert.table,
                insert.alias,
                None,
                None,
                insert.returning,
                &[][..],
            )
        }
        Stmt::Update(update) => (
            update.table,
            update.alias,
            update.from,
            update.where_clause,
            update.returning,
            update.assignments,
        ),
        Stmt::Delete(delete) => (
            delete.table,
            delete.alias,
            delete.using,
            delete.where_clause,
            delete.returning,
            &[][..],
        ),
        _ => return Ok(()),
    };
    let mut clauses = ArenaList::new(arena);
    let mut push =
        |clause, expression| clauses.push((clause, expression)).map_err(|_| arena_full());
    for &expression in values.iter().flat_map(|row| row.iter()) {
        push(Some("VALUES"), expression)?;
    }
    if let Some(expression) = where_clause {
        push(None, expression)?;
    }
    for item in returning.items {
        if let SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) = item {
            push(Some("RETURNING"), expression)?;
        }
    }
    for (_, expression) in assignments {
        push(Some("UPDATE"), expression)?;
    }
    if clauses.is_empty() {
        return Ok(());
    }
    let base = dml_target_ref(table, alias);
    let joins = match extra {
        None => &[][..],
        Some(extra) => &*arena
            .alloc_slice_with(extra.joins.len() + 1, |index| match index {
                0 => crate::sql::ast::Join {
                    table: extra.base,
                    kind: crate::sql::ast::JoinKind::Comma,
                    on: None,
                    using: None,
                    natural: false,
                },
                _ => extra.joins[index - 1],
            })
            .map_err(|_| arena_full())?,
    };
    let from = arena
        .alloc(FromClause { base, joins })
        .map_err(|_| arena_full())?;
    aggregate_levels::check_data_modification_aggregates(
        storage,
        txid,
        arena,
        from,
        [returning.old_name(), returning.new_name()],
        clauses.as_slice(),
    )
}

pub(crate) fn dml_target_ref<'a>(target: QualName<'a>, alias: Option<&'a str>) -> TableRef<'a> {
    TableRef {
        schema: target.schema,
        table: target.name,
        alias,
        subquery: None,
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
    }
}

/// The output namespace of `RETURNING` in `UPDATE ... FROM` and
/// `DELETE ... USING`: the target followed by every FROM item, as
/// PostgreSQL's range table orders them for `*`.
pub(crate) struct ReturningJoin<'a> {
    scope: QueryScope<'a>,
    offsets: &'a [usize],
    rowids: &'a [Option<u64>],
}

impl<'a> ReturningJoin<'a> {
    pub(crate) fn resolve(
        storage: &Storage,
        target: QualName<'a>,
        alias: Option<&'a str>,
        from: &'a FromClause<'a>,
        txid: u32,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let scope = dependencies::dml_dependency_scope(
            storage,
            target,
            alias,
            Some(from),
            txid,
            arena,
            None,
        )?;
        let mut offset = 0;
        let offsets = arena
            .alloc_slice_with(scope.n, |table| {
                let start = offset;
                offset += scope.stored_width(table);
                start
            })
            .map_err(|_| arena_full())?;
        let rowids = arena
            .alloc_slice_with(scope.n, |_| None)
            .map_err(|_| arena_full())?;
        Ok(Self {
            scope,
            offsets,
            rowids,
        })
    }

    /// Joins the target's output image with the FROM items' matched values.
    pub(crate) fn row<'s, 'v>(
        &'s self,
        target: &[Datum<'v>],
        from: &[Datum<'v>],
        arena: &'v Arena,
    ) -> Result<JoinRow<'s, 'v, 'a>, SqlError> {
        let total = self.scope.stored_columns();
        // The FROM items' values end with each item's `tableoid`.
        let sources = self.scope.n - 1;
        if target.len() + from.len() != total + sources {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "RETURNING join row has {} of {} columns",
                target.len() + from.len(),
                total + sources
            ));
        }
        let from_columns = from.len() - sources;
        // Columns of every item, then every item's `tableoid`; the target's is
        // read from the changed row instead.
        let values = arena
            .alloc_slice_with(total + self.scope.n, |index| {
                if index < target.len() {
                    target[index]
                } else if index < total {
                    from[index - target.len()]
                } else if index == total {
                    Datum::Null
                } else {
                    from[from_columns + index - total - 1]
                }
            })
            .map_err(|_| arena_full())?;
        Ok(JoinRow {
            scope: &self.scope,
            values: scan::JoinRowValues::Flat {
                values,
                offsets: self.offsets,
                present: &[],
            },
            rowids: self.rowids,
            visible: self.scope.n,
            arena,
        })
    }
}

#[cfg(all(test, not(all(miri, feature = "miri-ownership"))))]
thread_local! {
    static LAST_ARENA_FAILURE: Cell<Option<(&'static str, u32)>> = const { Cell::new(None) };
}

#[cfg(all(test, not(all(miri, feature = "miri-ownership"))))]
pub(super) fn take_arena_full_location() -> Option<(&'static str, u32)> {
    LAST_ARENA_FAILURE.with(|failure| failure.take())
}

#[track_caller]
fn arena_full() -> SqlError {
    #[cfg(all(test, not(all(miri, feature = "miri-ownership"))))]
    {
        let caller = core::panic::Location::caller();
        LAST_ARENA_FAILURE.with(|failure| failure.set(Some((caller.file(), caller.line()))));
    }
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "query result exceeds the statement arena"
    )
}

/// Public view-DML rewriting uses this for arena-exhaustion.
#[track_caller]
pub fn arena_full_pub() -> SqlError {
    arena_full()
}

/// Visits `expression` and every expression below it, subqueries excepted.
pub(crate) fn walk_expression_tree<'a>(
    expression: &'a Expr<'a>,
    visit: &mut dyn FnMut(&'a Expr<'a>),
) -> Result<(), SqlError> {
    visit(expression);
    walk_children(expression, &mut |child| walk_expression_tree(child, visit))
}
