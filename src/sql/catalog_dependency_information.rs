//! Dependency reports over selected PostgreSQL catalog rows.
//! Source: https://github.com/postgres/postgres/blob/REL_18_6/src/backend/catalog/information_schema.sql

use super::information::owner_is_enabled;
use super::view_rows::{CatalogRow, Index, NamespaceJoin, Output};
use super::views::{Base, Read};
use super::{
    Arena, Datum, PG_ATTRDEF_OID, PG_CLASS_OID, PG_CONSTRAINT_OID, PG_PROC_OID, SqlError, Storage,
    SynthTable, finish, information, routines, schema, text, trigger_information,
};

pub(super) fn read_report<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    name: &'a str,
    arena: &'a Arena,
) -> Option<Result<SynthTable<'a>, SqlError>> {
    let routine = match name {
        "routine_column_usage" => Some(RoutineUse::Column),
        "routine_routine_usage" => Some(RoutineUse::Routine),
        "routine_sequence_usage" => Some(RoutineUse::Sequence),
        "routine_table_usage" => Some(RoutineUse::Table),
        _ => None,
    };
    if let Some(usage) = routine {
        return Some(routine_usage(storage, transaction, read, usage, arena));
    }
    Some(match name {
        "check_constraint_routine_usage" => check_routines(storage, transaction, read, arena),
        "column_column_usage" => generated_columns(storage, transaction, read, arena),
        "view_routine_usage" => information::view_usage(
            storage,
            transaction,
            read,
            information::ViewUsage::Routines,
            arena,
        ),
        "triggers" => trigger_information::triggers(storage, transaction, read, arena),
        "triggered_update_columns" => {
            trigger_information::update_columns(storage, transaction, read, arena)
        }
        // pg_transform contains no rows. Transform creation is refused explicitly.
        "transforms" => finish(schema::require("transforms", true), &[], arena),
        _ => return None,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoutineUse {
    Column,
    Routine,
    Sequence,
    Table,
}

impl RoutineUse {
    const fn name(self) -> &'static str {
        match self {
            Self::Column => "routine_column_usage",
            Self::Routine => "routine_routine_usage",
            Self::Sequence => "routine_sequence_usage",
            Self::Table => "routine_table_usage",
        }
    }
}

fn routine_usage<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    usage: RoutineUse,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let dependencies = read.base(storage, Base::Dependencies, transaction, arena)?;
    let namespaces = Index::oid(
        read.base(storage, Base::Namespace, transaction, arena)?,
        arena,
    )?;
    let procedures = Index::oid(
        read.base(storage, Base::Procedure, transaction, arena)?,
        arena,
    )?;
    let procedures = NamespaceJoin::new(&procedures, &namespaces, "pronamespace")?;
    let classes = (usage != RoutineUse::Routine)
        .then(|| Index::oid(read.base(storage, Base::Class, transaction, arena)?, arena))
        .transpose()?;
    let relations = classes
        .as_ref()
        .map(|classes| NamespaceJoin::new(classes, &namespaces, "relnamespace"))
        .transpose()?;
    let attributes = (usage == RoutineUse::Column)
        .then(|| {
            Index::attributes(
                read.base(storage, Base::Attribute, transaction, arena)?,
                arena,
            )
        })
        .transpose()?;
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut output = Output::new(arena);
    for values in dependencies.rows {
        let edge = CatalogRow {
            definition: dependencies.def,
            values,
        };
        let target_class = if usage == RoutineUse::Routine {
            PG_PROC_OID
        } else {
            PG_CLASS_OID
        };
        if edge.integer("classid")? != PG_PROC_OID || edge.integer("refclassid")? != target_class {
            continue;
        }
        let target = edge.integer("refobjid")? as u32;
        for (caller, caller_namespace) in
            procedures.joined(Some((edge.integer("objid")? as u32, 0)))
        {
            let schema = caller_namespace.get("nspname")?;
            let specific = routines::specific_name(caller, arena)?;
            if let Some(relations) = &relations {
                for (relation, namespace) in relations.joined(Some((target, 0))) {
                    let kind = relation.character("relkind")?;
                    let eligible = if usage == RoutineUse::Sequence {
                        kind == b'S'
                    } else {
                        matches!(kind, b'r' | b'v' | b'f' | b'p')
                    };
                    if !eligible
                        || !owner_is_enabled(storage, transaction, relation.integer("relowner")?)
                    {
                        continue;
                    }
                    let mut fields = [
                        database,
                        schema,
                        specific,
                        database,
                        schema,
                        caller.get("proname")?,
                        database,
                        namespace.get("nspname")?,
                        relation.get("relname")?,
                        Datum::Null,
                    ];
                    if let Some(attributes) = &attributes {
                        for attribute in
                            attributes.matching_rows((target, edge.integer("refobjsubid")?))
                        {
                            fields[9] = attribute.get("attname")?;
                            output.push(&fields)?;
                        }
                    } else {
                        output.push(&fields[..9])?;
                    }
                }
            } else if matches!(caller.character("prokind")?, b'f' | b'p') {
                for (target, namespace) in procedures.joined(Some((target, 0))) {
                    if matches!(target.character("prokind")?, b'f' | b'p')
                        && owner_is_enabled(storage, transaction, target.integer("proowner")?)
                    {
                        output.push(&[
                            database,
                            schema,
                            specific,
                            database,
                            namespace.get("nspname")?,
                            routines::specific_name(target, arena)?,
                        ])?;
                    }
                }
            }
        }
    }
    output.finish_distinct_names(usage.name())
}

fn check_routines<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let dependencies = read.base(storage, Base::Dependencies, transaction, arena)?;
    let namespaces = Index::oid(
        read.base(storage, Base::Namespace, transaction, arena)?,
        arena,
    )?;
    let procedures = Index::oid(
        read.base(storage, Base::Procedure, transaction, arena)?,
        arena,
    )?;
    let procedures = NamespaceJoin::new(&procedures, &namespaces, "pronamespace")?;
    let constraints = Index::oid(
        read.base(storage, Base::Constraint, transaction, arena)?,
        arena,
    )?;
    let constraints = NamespaceJoin::new(&constraints, &namespaces, "connamespace")?;
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut output = Output::new(arena);
    for values in dependencies.rows {
        let edge = CatalogRow {
            definition: dependencies.def,
            values,
        };
        if edge.integer("classid")? != PG_CONSTRAINT_OID
            || edge.integer("refclassid")? != PG_PROC_OID
        {
            continue;
        }
        for (constraint, constraint_namespace) in
            constraints.joined(Some((edge.integer("objid")? as u32, 0)))
        {
            if constraint.character("contype")? != b'c' {
                continue;
            }
            for (procedure, procedure_namespace) in
                procedures.joined(Some((edge.integer("refobjid")? as u32, 0)))
            {
                if owner_is_enabled(storage, transaction, procedure.integer("proowner")?) {
                    output.push(&[
                        database,
                        constraint_namespace.get("nspname")?,
                        constraint.get("conname")?,
                        database,
                        procedure_namespace.get("nspname")?,
                        routines::specific_name(procedure, arena)?,
                    ])?;
                }
            }
        }
    }
    output.finish_distinct_names("check_constraint_routine_usage")
}

fn generated_columns<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let dependencies = read.base(storage, Base::Dependencies, transaction, arena)?;
    let namespaces = Index::oid(
        read.base(storage, Base::Namespace, transaction, arena)?,
        arena,
    )?;
    let classes = Index::oid(read.base(storage, Base::Class, transaction, arena)?, arena)?;
    let relations = NamespaceJoin::new(&classes, &namespaces, "relnamespace")?;
    let defaults = Index::oid(
        read.base(storage, Base::Defaults, transaction, arena)?,
        arena,
    )?;
    let attributes = Index::attributes(
        read.base(storage, Base::Attribute, transaction, arena)?,
        arena,
    )?;
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut output = Output::new(arena);
    for values in dependencies.rows {
        let edge = CatalogRow {
            definition: dependencies.def,
            values,
        };
        if edge.integer("classid")? != PG_ATTRDEF_OID || edge.integer("refclassid")? != PG_CLASS_OID
        {
            continue;
        }
        let relation_oid = edge.integer("refobjid")? as u32;
        let source_column = edge.integer("refobjsubid")?;
        for default in defaults.matching_rows((edge.integer("objid")? as u32, 0)) {
            let generated_column = default.integer("adnum")?;
            if relation_oid != default.integer("adrelid")? as u32
                || generated_column == source_column
            {
                continue;
            }
            for generated in attributes.matching_rows((relation_oid, generated_column)) {
                if generated.character("attgenerated")? == 0 {
                    continue;
                }
                for (relation, namespace) in relations.joined(Some((relation_oid, 0))) {
                    if !owner_is_enabled(storage, transaction, relation.integer("relowner")?) {
                        continue;
                    }
                    for column in attributes.matching_rows((relation_oid, source_column)) {
                        output.push(&[
                            database,
                            namespace.get("nspname")?,
                            relation.get("relname")?,
                            column.get("attname")?,
                            generated.get("attname")?,
                        ])?;
                    }
                }
            }
        }
    }
    output.finish_distinct_names("column_column_usage")
}
