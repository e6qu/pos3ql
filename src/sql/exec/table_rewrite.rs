//! Whether PostgreSQL rewrites a table for an `ALTER TABLE`, and why.
//!
//! PostgreSQL's `AlteredTableInfo.rewrite` is the reason a table's rows are
//! copied: the `table_rewrite` event trigger reports it as
//! `pg_event_trigger_table_rewrite_reason()`, and only a rewritten table has
//! its index keys computed again. pos3ql's own storage rewrite is broader
//! (it re-homes rows for a dropped column too); this module decides
//! PostgreSQL's, from the table's definition before the statement and the
//! subcommands that reach it, and which columns keep their values through
//! pos3ql's, so the index bindings over them keep their keys.

use super::*;

/// `AT_REWRITE_ALTER_PERSISTENCE`: `SET LOGGED` or `SET UNLOGGED` changed it.
pub(crate) const REWRITE_ALTER_PERSISTENCE: i32 = 1;
/// `AT_REWRITE_DEFAULT_VAL`: a new column's value is computed for every row.
pub(crate) const REWRITE_DEFAULT_VAL: i32 = 2;
/// `AT_REWRITE_COLUMN_REWRITE`: a retyped column's values change.
pub(crate) const REWRITE_COLUMN_REWRITE: i32 = 4;
/// `AT_REWRITE_ACCESS_METHOD`: `SET ACCESS METHOD` named another method.
pub(crate) const REWRITE_ACCESS_METHOD: i32 = 8;

/// The reasons PostgreSQL rewrites the table `definition` for `actions`, ORed
/// as `ATPrepCmd` and `ATExecAddColumn` set them; zero for no rewrite. A
/// relation without storage (a partitioned or foreign table) is never rewritten: its
/// partitions are, each with the subcommands that recurse to it.
pub(crate) fn rewrite_reason<D: crate::storage::DefinitionBacking>(
    storage: &Storage,
    txid: u32,
    definition: &crate::storage::TableDefinition<D>,
    actions: &[AlterAction<'_>],
    arena: &Arena,
) -> Result<i32, SqlError> {
    if definition.partition.is_partitioned()
        || definition.kind == crate::storage::TableKind::Foreign
    {
        return Ok(0);
    }
    let mut reason = 0;
    for action in actions {
        reason |= match action {
            AlterAction::AddColumn {
                definition: column,
                if_not_exists,
            } => {
                if *if_not_exists && definition.column_index(column.name).is_some() {
                    0
                } else {
                    added_column_reason(storage, txid, column, arena)?
                }
            }
            AlterAction::AlterColumnType {
                column,
                type_name,
                type_mod,
                using,
                ..
            } => match definition.column_index(column) {
                Some(index) => retyped_column_reason(
                    storage,
                    txid,
                    &definition.columns()[index],
                    type_name,
                    *type_mod,
                    *using,
                ),
                None => 0,
            },
            AlterAction::SetGeneratedExpression { column, .. } => definition
                .column_index(column)
                .map(|index| definition.columns()[index].default)
                .filter(|default| default.generation() == Some(crate::storage::Generation::Stored))
                .map_or(0, |_| REWRITE_DEFAULT_VAL),
            AlterAction::SetPersistence(persistence) => {
                let target = crate::storage::RelationPersistence::from(*persistence);
                if definition.persistence != crate::storage::RelationPersistence::Temporary
                    && definition.persistence != target
                {
                    REWRITE_ALTER_PERSISTENCE
                } else {
                    0
                }
            }
            AlterAction::SetAccessMethod(method) => {
                let target = match method {
                    crate::sql::ast::TableAccessMethod::Heap
                    | crate::sql::ast::TableAccessMethod::Unspecified => {
                        Some(crate::storage::TableAccessMethod::Heap)
                    }
                    crate::sql::ast::TableAccessMethod::Named(name) => {
                        storage.table_access_method(name, txid)
                    }
                };
                if target.is_some_and(|target| target != definition.access_method) {
                    REWRITE_ACCESS_METHOD
                } else {
                    0
                }
            }
            AlterAction::ResetAccessMethod
                if definition.access_method != crate::storage::TableAccessMethod::Heap =>
            {
                REWRITE_ACCESS_METHOD
            }
            _ => 0,
        };
    }
    Ok(reason)
}

/// The columns of `definition` whose values every row keeps through
/// `actions`: all but a retyped column whose values change
/// (`ATColumnChangeRequiresRewrite`) and a stored generated column whose
/// expression `SET EXPRESSION` replaces.
pub(crate) fn kept_columns<D: crate::storage::DefinitionBacking>(
    storage: &Storage,
    txid: u32,
    definition: &crate::storage::TableDefinition<D>,
    actions: &[AlterAction<'_>],
) -> crate::storage::ColumnSet {
    let mut changed = crate::storage::ColumnSet::EMPTY;
    for action in actions {
        match action {
            AlterAction::AlterColumnType {
                column,
                type_name,
                type_mod,
                using,
                ..
            } => {
                if let Some(index) = definition.column_index(column)
                    && retyped_column_reason(
                        storage,
                        txid,
                        &definition.columns()[index],
                        type_name,
                        *type_mod,
                        *using,
                    ) != 0
                {
                    changed.insert(index);
                }
            }
            AlterAction::SetGeneratedExpression { column, .. } => {
                if let Some(index) = definition.column_index(column) {
                    changed.insert(index);
                }
            }
            _ => {}
        }
    }
    crate::storage::ColumnSet::all(definition.n_columns).difference(changed)
}

/// `ATExecAddColumn`: a column whose default cannot be stored once as the
/// missing value fills every row. That is a stored generated column, an
/// identity or `serial` column (`nextval`), a domain with constraints (its
/// check runs on every row), and a volatile default, the column's own or
/// its domain's.
fn added_column_reason(
    storage: &Storage,
    txid: u32,
    column: &crate::sql::ast::ColumnDef<'_>,
    arena: &Arena,
) -> Result<i32, SqlError> {
    if column.generated_text.is_some() {
        return Ok(
            if column.generated_kind == crate::storage::Generation::Stored {
                REWRITE_DEFAULT_VAL
            } else {
                0
            },
        );
    }
    if column.identity.is_some()
        || matches!(
            column.type_name,
            "serial" | "serial4" | "bigserial" | "serial8" | "smallserial" | "serial2"
        )
    {
        return Ok(REWRITE_DEFAULT_VAL);
    }
    let domain = storage
        .resolve_domain_slot(column.type_name, txid)
        .map(|slot| storage.domain(slot));
    if domain
        .as_ref()
        .is_some_and(|domain| domain_has_constraints(storage, domain, txid))
    {
        return Ok(REWRITE_DEFAULT_VAL);
    }
    let volatile = match column.default {
        Some(default) => {
            crate::sql::query::expression_contains_volatile(default, storage, txid, false)
        }
        None => match domain
            .as_ref()
            .and_then(|domain| domain.default_expr.as_ref())
        {
            Some(text) => {
                let default = crate::sql::parser::parse_expr(text.as_str(), arena)?;
                crate::sql::query::expression_contains_volatile(default, storage, txid, false)
            }
            None => false,
        },
    };
    Ok(if volatile { REWRITE_DEFAULT_VAL } else { 0 })
}

/// `DomainHasConstraints`: a `CHECK` or `NOT NULL` of the domain or of a
/// domain it is declared over.
fn domain_has_constraints(
    storage: &Storage,
    domain: &crate::storage::DomainDef,
    txid: u32,
) -> bool {
    let mut current = domain.clone();
    // A domain chain is acyclic and shorter than the domain catalog.
    for _ in 0..=storage.domain_count() {
        if current.n_checks > 0 || current.not_null {
            return true;
        }
        let Some(parent) = current.base_domain else {
            return false;
        };
        let Some(slot) = storage.domain_slot(parent.schema.as_str(), parent.name.as_str(), txid)
        else {
            return false;
        };
        current = storage.domain(slot);
    }
    false
}

/// `ATPrepAlterColumnType` with `ATColumnChangeRequiresRewrite`: the column's
/// values change unless the new value is the old one relabelled (a binary
/// coercible type, a typmod that admits every old value, a domain without
/// constraints over such a type). A virtual generated column has no stored
/// value.
fn retyped_column_reason(
    storage: &Storage,
    txid: u32,
    source: &crate::storage::ColumnMeta,
    type_name: &str,
    type_mod: i32,
    using: Option<&Expr<'_>>,
) -> i32 {
    if source.default.is_virtual() {
        return 0;
    }
    let (target, target_type_mod) = match ColType::from_sql_name(type_name) {
        Some(target) => (target, type_mod),
        None => match storage.resolve_domain_slot(type_name, txid) {
            Some(slot) => {
                let domain = storage.domain(slot);
                if domain_has_constraints(storage, &domain, txid) {
                    return REWRITE_COLUMN_REWRITE;
                }
                (domain.base, domain.base_type_mod)
            }
            // An enum, composite or range: only the column's own type is
            // the old value relabelled.
            None => {
                let (_, name) = crate::sql::type_name_miss::split_type_name(type_name);
                let same = source
                    .user_type
                    .is_some_and(|declared| declared.name.as_str().eq_ignore_ascii_case(name));
                return if same && using.is_none() {
                    0
                } else {
                    REWRITE_COLUMN_REWRITE
                };
            }
        },
    };
    if column_change_requires_rewrite(
        source.ctype,
        source.type_mod,
        source.name.as_str(),
        target,
        target_type_mod,
        using,
    ) {
        REWRITE_COLUMN_REWRITE
    } else {
        0
    }
}

fn column_change_requires_rewrite(
    source: ColType,
    source_type_mod: i32,
    column: &str,
    target: ColType,
    target_type_mod: i32,
    using: Option<&Expr<'_>>,
) -> bool {
    let (expression_type, expression_type_mod) = match using {
        Some(expression) => {
            match relabelled_column_type(expression, column, source, source_type_mod) {
                Some(result) => result,
                None => return true,
            }
        }
        None => (source, source_type_mod),
    };
    type_change_requires_rewrite(expression_type, target)
        || typmod_change_requires_rewrite(target, expression_type_mod, target_type_mod)
}

fn relabelled_column_type(
    expression: &Expr<'_>,
    column: &str,
    source: ColType,
    source_type_mod: i32,
) -> Option<(ColType, i32)> {
    match expression {
        Expr::Column { name, .. } if name.eq_ignore_ascii_case(column) => {
            Some((source, source_type_mod))
        }
        Expr::Cast {
            operand,
            type_name,
            type_mod,
            ..
        } => {
            let (from, from_type_mod) =
                relabelled_column_type(operand, column, source, source_type_mod)?;
            let to = ColType::from_sql_name(type_name)?;
            (!type_change_requires_rewrite(from, to)
                && !typmod_change_requires_rewrite(to, from_type_mod, *type_mod))
            .then_some((to, *type_mod))
        }
        Expr::Collate { operand, .. } => {
            relabelled_column_type(operand, column, source, source_type_mod)
        }
        _ => None,
    }
}

fn type_change_requires_rewrite(source: ColType, target: ColType) -> bool {
    use ColType::*;
    if source == target {
        return false;
    }
    let oid_reference = |ctype| {
        matches!(
            ctype,
            Oid | Regtype
                | Regproc
                | Regprocedure
                | Regoper
                | Regoperator
                | Regclass
                | Regnamespace
                | Regrole
        )
    };
    !matches!(
        (source, target),
        (Text, Varchar)
            | (Varchar, Text)
            | (Cidr, Inet)
            | (Regproc, Regprocedure)
            | (Regprocedure, Regproc)
            | (Regoper, Regoperator)
            | (Regoperator, Regoper)
    ) && !(source == Int4 && oid_reference(target))
        && !(target == Int4 && oid_reference(source))
        && !(source == Oid && oid_reference(target))
        && !(target == Oid && oid_reference(source))
}

fn typmod_change_requires_rewrite(ctype: ColType, old: i32, new: i32) -> bool {
    let (old, new) = (TypeMod::decode(ctype, old), TypeMod::decode(ctype, new));
    match (old, new) {
        (old, new) if old == new => false,
        (_, TypeMod::None) => false,
        (TypeMod::None, _) => true,
        (TypeMod::Length(old), TypeMod::Length(new)) => new < old,
        (TypeMod::BitLength(old), TypeMod::BitLength(new)) => {
            let base = match ctype {
                ColType::Array(element) => element.to_coltype(),
                scalar => scalar,
            };
            !matches!(base, ColType::Bit { varying: true }) || new < old
        }
        (
            TypeMod::NumericPS {
                precision: old_precision,
                scale: old_scale,
            },
            TypeMod::NumericPS {
                precision: new_precision,
                scale: new_scale,
            },
        ) => new_scale != old_scale || new_precision < old_precision,
        (TypeMod::TemporalPrecision(old), TypeMod::TemporalPrecision(new)) => new < old,
        _ => true,
    }
}

/// Every table PostgreSQL rewrites for `statement` and why, in the order its
/// work queue holds them: the named table, then the descendants the
/// subcommands recurse to (`ONLY` stops recursion). Persistence and access
/// method changes do not recurse. Used where the statement cannot stop at
/// each rewrite to fire the event (a statement run by a routine body).
pub(crate) fn rewrite_targets(
    storage: &Storage,
    txid: u32,
    statement: &AlterTable<'_>,
    arena: &Arena,
    visit: &mut dyn FnMut(usize, i32) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let Some(crate::storage::ResolvedRelation::Table(root)) =
        storage.resolve_relation(statement.table.schema, statement.table.name, txid)
    else {
        return Ok(());
    };
    let reason = rewrite_reason(
        storage,
        txid,
        &storage.table_def(root, txid),
        statement.actions,
        arena,
    )?;
    if reason != 0 {
        visit(root, reason)?;
    }
    if statement.only {
        return Ok(());
    }
    let reachable = arena
        .alloc_slice_with(storage.table_count(), |slot| slot == root)
        .map_err(|_| crate::sql::query::arena_full_pub())?;
    // Parents precede children: each pass adds the tables whose parents
    // are reached, as the work queue appends each recursion's children.
    loop {
        let mut changed = false;
        for child in 0..storage.table_count() {
            if reachable[child] || !storage.relation_visible_to_current_session(child, txid) {
                continue;
            }
            let definition = storage.table_def(child, txid);
            let parent_reached = definition
                .inheritance
                .parents_ref()
                .iter()
                .any(|parent| reachable[usize::from(*parent)])
                || definition
                    .partition
                    .attachment
                    .is_some_and(|attachment| reachable[usize::from(attachment.parent)]);
            if !parent_reached {
                continue;
            }
            reachable[child] = true;
            changed = true;
            let reason = rewrite_reason(storage, txid, &definition, statement.actions, arena)?
                & !(REWRITE_ALTER_PERSISTENCE | REWRITE_ACCESS_METHOD);
            if reason != 0 {
                visit(child, reason)?;
            }
        }
        if !changed {
            return Ok(());
        }
    }
}
