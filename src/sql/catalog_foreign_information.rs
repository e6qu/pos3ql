//! Foreign-data information schema reports over the transaction's catalog.
//! Source: https://github.com/postgres/postgres/blob/REL_18_6/src/backend/catalog/information_schema.sql

use crate::mem::arena::Arena;
use crate::storage::column_attributes::AttributeSlot;
use crate::storage::foreign::{ForeignMappingUser, ForeignOption, UserMappingDefinition};
use crate::storage::{
    AccessClass, AccessObject, ColumnPrivilegeTarget, PredefinedRole, PrivilegeSet, Storage,
};
use crate::{sql_err, stack_format};

use super::{
    Datum, SqlError, SynthTable, arena_full, finish, foreign_column_options_datum,
    foreign_options_datum, owner_name, row, schema, sqlstate, text,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Projection {
    Helper,
    Summary,
    Options,
}

impl Projection {
    fn name(
        self,
        helper: &'static str,
        summary: &'static str,
        options: &'static str,
    ) -> &'static str {
        match self {
            Self::Helper => helper,
            Self::Summary => summary,
            Self::Options => options,
        }
    }
}

pub(crate) fn private_relation(schema: &str, name: &str) -> bool {
    matches!(
        (schema, name),
        ("pg_catalog", "pg_user_mapping")
            | (
                "information_schema",
                "_pg_foreign_data_wrappers"
                    | "_pg_foreign_servers"
                    | "_pg_foreign_tables"
                    | "_pg_foreign_table_columns"
                    | "_pg_user_mappings"
            )
    )
}

pub(crate) fn privileged_reader(storage: &Storage, role: usize, txid: u32) -> bool {
    storage.role_has_privileges_of(role, PredefinedRole::ReadAllData.slot(), txid)
        || storage
            .role_slot_by_oid(10, txid)
            .is_some_and(|owner| storage.role_has_privileges_of(role, owner, txid))
}

pub(super) fn require_private_read(
    storage: &Storage,
    txid: u32,
    kind: &str,
    name: &str,
) -> Result<(), SqlError> {
    if storage
        .current_role_slot(txid)
        .is_some_and(|role| privileged_reader(storage, role, txid))
    {
        return Ok(());
    }
    Err(sql_err!(
        sqlstate::INSUFFICIENT_PRIVILEGE,
        "permission denied for {} {}",
        kind,
        name
    ))
}

fn object_visible(storage: &Storage, object: AccessObject, role: usize, txid: u32) -> bool {
    storage.role_has_privileges_of(role, storage.object_owner(object, txid), txid)
        || storage.has_object_privilege(object, role, PrivilegeSet::USAGE, txid)
}

const COLUMN_PRIVILEGES: [PrivilegeSet; 4] = [
    PrivilegeSet::SELECT,
    PrivilegeSet::INSERT,
    PrivilegeSet::UPDATE,
    PrivilegeSet::REFERENCES,
];

fn table_privilege(storage: &Storage, table: AccessObject, role: usize, txid: u32) -> bool {
    storage.role_has_privileges_of(role, storage.object_owner(table, txid), txid)
        || COLUMN_PRIVILEGES
            .into_iter()
            .chain([
                PrivilegeSet::DELETE,
                PrivilegeSet::TRUNCATE,
                PrivilegeSet::TRIGGER,
            ])
            .any(|privilege| storage.has_object_privilege(table, role, privilege, txid))
}

fn column_visible(
    storage: &Storage,
    column: ColumnPrivilegeTarget,
    role: usize,
    txid: u32,
) -> bool {
    storage.role_has_privileges_of(role, storage.object_owner(column.relation(), txid), txid)
        || COLUMN_PRIVILEGES
            .into_iter()
            .any(|privilege| storage.has_column_privilege(column, role, privilege, txid))
}

pub(super) fn mapping_options_visible(
    storage: &Storage,
    mapping: &UserMappingDefinition,
    txid: u32,
) -> bool {
    let Some(role) = storage.current_role_slot(txid) else {
        return false;
    };
    if storage.role(role).attributes_to(txid).superuser {
        return true;
    }
    let server = AccessObject {
        class: AccessClass::ForeignServer,
        slot: mapping.server,
    };
    match mapping.user {
        ForeignMappingUser::Public => {
            storage.role_has_privileges_of(role, storage.object_owner(server, txid), txid)
        }
        ForeignMappingUser::Role(mapped) => {
            usize::from(mapped) == role && object_visible(storage, server, role, txid)
        }
    }
}

fn append_options<'a>(
    rows: &mut [&'a [Datum<'a>]],
    count: &mut usize,
    prefix: &[Datum<'a>],
    options: impl IntoIterator<Item = ForeignOption>,
    show_value: bool,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let mut values = [Datum::Null; 6];
    let width = prefix.len();
    values[..width].copy_from_slice(prefix);
    for option in options {
        values[width] = text(option.name.as_str(), arena)?;
        values[width + 1] = if show_value {
            text(option.value.as_str(), arena)?
        } else {
            Datum::Null
        };
        rows[*count] = row(&values[..width + 2], arena)?;
        *count += 1;
    }
    Ok(())
}

pub(super) fn wrappers<'a>(
    storage: &Storage,
    txid: u32,
    projection: Projection,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let name = projection.name(
        "_pg_foreign_data_wrappers",
        "foreign_data_wrappers",
        "foreign_data_wrapper_options",
    );
    let definition = schema::require(name, true);
    let Some(role) = storage.current_role_slot(txid) else {
        return finish(definition, &[], arena);
    };
    let capacity = storage
        .foreign_wrappers(txid)
        .map(|(_, entry)| {
            if projection == Projection::Options {
                entry.definition_for(txid).options.entries().len()
            } else {
                1
            }
        })
        .sum();
    let rows = arena
        .alloc_slice_with(capacity, |_| &[] as &[Datum])
        .map_err(|_| arena_full())?;
    let catalog = text(storage.current_database_name(txid).as_str(), arena)?;
    let mut count = 0;
    for (slot, entry) in storage.foreign_wrappers(txid) {
        let object = AccessObject {
            class: AccessClass::ForeignDataWrapper,
            slot: slot as u16,
        };
        if !object_visible(storage, object, role, txid) {
            continue;
        }
        let wrapper = entry.definition_for(txid);
        let wrapper_name = text(wrapper.name.as_str(), arena)?;
        if projection == Projection::Options {
            append_options(
                rows,
                &mut count,
                &[catalog, wrapper_name],
                wrapper.options.entries().iter().copied(),
                true,
                arena,
            )?;
            continue;
        }
        let owner = owner_name(storage, object.class, slot, txid, arena)?;
        let language = text("c", arena)?;
        rows[count] = if projection == Projection::Helper {
            row(
                &[
                    Datum::Oid(entry.oid() as u32),
                    Datum::Oid(storage.role_oid(storage.object_owner(object, txid)) as u32),
                    foreign_options_datum(&wrapper.options, arena)?,
                    catalog,
                    wrapper_name,
                    owner,
                    language,
                ],
                arena,
            )?
        } else {
            row(
                &[catalog, wrapper_name, owner, Datum::Null, language],
                arena,
            )?
        };
        count += 1;
    }
    finish(definition, &rows[..count], arena)
}

pub(super) fn servers<'a>(
    storage: &Storage,
    txid: u32,
    projection: Projection,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let name = projection.name(
        "_pg_foreign_servers",
        "foreign_servers",
        "foreign_server_options",
    );
    let definition = schema::require(name, true);
    let Some(role) = storage.current_role_slot(txid) else {
        return finish(definition, &[], arena);
    };
    let capacity = storage
        .foreign_servers(txid)
        .map(|(_, entry)| {
            if projection == Projection::Options {
                entry.definition_for(txid).options.entries().len()
            } else {
                1
            }
        })
        .sum();
    let rows = arena
        .alloc_slice_with(capacity, |_| &[] as &[Datum])
        .map_err(|_| arena_full())?;
    let catalog = text(storage.current_database_name(txid).as_str(), arena)?;
    let mut count = 0;
    for (slot, entry) in storage.foreign_servers(txid) {
        let object = AccessObject {
            class: AccessClass::ForeignServer,
            slot: slot as u16,
        };
        if !object_visible(storage, object, role, txid) {
            continue;
        }
        let server = entry.definition_for(txid);
        let server_name = text(server.name.as_str(), arena)?;
        if projection == Projection::Options {
            append_options(
                rows,
                &mut count,
                &[catalog, server_name],
                server.options.entries().iter().copied(),
                true,
                arena,
            )?;
            continue;
        }
        let wrapper = storage
            .foreign_wrapper_by_slot(usize::from(server.wrapper), txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "foreign server references a missing foreign-data wrapper"
                )
            })?;
        let summary = [
            catalog,
            server_name,
            catalog,
            text(wrapper.name.as_str(), arena)?,
            server
                .server_type
                .map_or(Ok(Datum::Null), |value| text(value.as_str(), arena))?,
            server
                .version
                .map_or(Ok(Datum::Null), |value| text(value.as_str(), arena))?,
            owner_name(storage, object.class, slot, txid, arena)?,
        ];
        rows[count] = if projection == Projection::Helper {
            let mut values = [Datum::Null; 9];
            values[0] = Datum::Oid(entry.oid() as u32);
            values[1] = foreign_options_datum(&server.options, arena)?;
            values[2..].copy_from_slice(&summary);
            row(&values, arena)?
        } else {
            row(&summary, arena)?
        };
        count += 1;
    }
    finish(definition, &rows[..count], arena)
}

pub(super) fn tables<'a>(
    storage: &Storage,
    txid: u32,
    projection: Projection,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let name = projection.name(
        "_pg_foreign_tables",
        "foreign_tables",
        "foreign_table_options",
    );
    let definition = schema::require(name, true);
    let Some(role) = storage.current_role_slot(txid) else {
        return finish(definition, &[], arena);
    };
    let capacity = storage
        .foreign_tables(txid)
        .map(|(_, entry)| {
            if projection == Projection::Options {
                entry.definition_for(txid).options.entries().len()
            } else {
                1
            }
        })
        .sum();
    let rows = arena
        .alloc_slice_with(capacity, |_| &[] as &[Datum])
        .map_err(|_| arena_full())?;
    let catalog = text(storage.current_database_name(txid).as_str(), arena)?;
    let mut count = 0;
    for (_, entry) in storage.foreign_tables(txid) {
        let foreign = entry.definition_for(txid);
        let object = AccessObject {
            class: AccessClass::Table,
            slot: foreign.table,
        };
        if !table_privilege(storage, object, role, txid)
            && !COLUMN_PRIVILEGES
                .into_iter()
                .any(|privilege| storage.has_any_column_privilege(object, role, privilege, txid))
        {
            continue;
        }
        let table = storage.table_def(usize::from(foreign.table), txid);
        let namespace = text(table.schema.as_str(), arena)?;
        let table_name = text(table.name.as_str(), arena)?;
        if projection == Projection::Options {
            append_options(
                rows,
                &mut count,
                &[catalog, namespace, table_name],
                foreign.options.entries().iter().copied(),
                true,
                arena,
            )?;
            continue;
        }
        let server = storage
            .foreign_server_by_slot(usize::from(foreign.server), txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "foreign table references a missing foreign server"
                )
            })?;
        let server_name = text(server.name.as_str(), arena)?;
        rows[count] = if projection == Projection::Helper {
            row(
                &[
                    catalog,
                    namespace,
                    table_name,
                    foreign_options_datum(&foreign.options, arena)?,
                    catalog,
                    server_name,
                    owner_name(storage, object.class, usize::from(object.slot), txid, arena)?,
                ],
                arena,
            )?
        } else {
            row(
                &[catalog, namespace, table_name, catalog, server_name],
                arena,
            )?
        };
        count += 1;
    }
    finish(definition, &rows[..count], arena)
}

pub(super) fn columns<'a>(
    storage: &Storage,
    txid: u32,
    helper: bool,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let name = if helper {
        "_pg_foreign_table_columns"
    } else {
        "column_options"
    };
    let definition = schema::require(name, true);
    let Some(role) = storage.current_role_slot(txid) else {
        return finish(definition, &[], arena);
    };
    let capacity = storage
        .foreign_tables(txid)
        .map(|(_, entry)| {
            let foreign = entry.definition_for(txid);
            if helper {
                usize::from(
                    storage
                        .table_def(usize::from(foreign.table), txid)
                        .attributes
                        .count,
                )
            } else {
                foreign.column_options.entries().len()
            }
        })
        .sum();
    let rows = arena
        .alloc_slice_with(capacity, |_| &[] as &[Datum])
        .map_err(|_| arena_full())?;
    let catalog = text(storage.current_database_name(txid).as_str(), arena)?;
    let mut count = 0;
    for (_, entry) in storage.foreign_tables(txid) {
        let foreign = entry.definition_for(txid);
        if !helper && foreign.column_options.entries().is_empty() {
            continue;
        }
        let object = AccessObject {
            class: AccessClass::Table,
            slot: foreign.table,
        };
        let table = storage.table_def(usize::from(foreign.table), txid);
        if !helper {
            for entry in foreign.column_options.entries() {
                let target = ColumnPrivilegeTarget::new(object, entry.column)?;
                if column_visible(storage, target, role, txid) {
                    let column =
                        table
                            .columns()
                            .get(usize::from(entry.column))
                            .ok_or_else(|| {
                                sql_err!(
                                    sqlstate::INTERNAL_ERROR,
                                    "foreign column option references a missing column"
                                )
                            })?;
                    append_options(
                        rows,
                        &mut count,
                        &[
                            catalog,
                            text(table.schema.as_str(), arena)?,
                            text(table.name.as_str(), arena)?,
                            text(column.name.as_str(), arena)?,
                        ],
                        [entry.option],
                        true,
                        arena,
                    )?;
                }
            }
            continue;
        }
        let namespace = text(table.schema.as_str(), arena)?;
        let table_name = text(table.name.as_str(), arena)?;
        for (attribute, state) in table.attributes.slots[..usize::from(table.attributes.count)]
            .iter()
            .enumerate()
        {
            match *state {
                AttributeSlot::Live(column) => {
                    if !column_visible(
                        storage,
                        ColumnPrivilegeTarget::new(object, column)?,
                        role,
                        txid,
                    ) {
                        continue;
                    }
                    let column_name =
                        text(table.columns[usize::from(column)].name.as_str(), arena)?;
                    rows[count] = row(
                        &[
                            namespace,
                            table_name,
                            column_name,
                            foreign_column_options_datum(&foreign.column_options, column, arena)?,
                        ],
                        arena,
                    )?;
                    count += 1;
                }
                AttributeSlot::Dropped { .. } => {
                    let owner = storage.object_owner(object, txid);
                    if storage.role_has_privileges_of(role, owner, txid)
                        || COLUMN_PRIVILEGES.into_iter().any(|privilege| {
                            storage.has_object_privilege(object, role, privilege, txid)
                        })
                    {
                        let number = attribute + 1;
                        let column_name = stack_format!(64, "........pg.dropped.{number}........");
                        rows[count] = row(
                            &[
                                namespace,
                                table_name,
                                text(column_name.as_str(), arena)?,
                                Datum::Null,
                            ],
                            arena,
                        )?;
                        count += 1;
                    }
                }
                _ => {}
            }
        }
    }
    finish(definition, &rows[..count], arena)
}

pub(super) fn mappings<'a>(
    storage: &Storage,
    txid: u32,
    projection: Projection,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let name = projection.name("_pg_user_mappings", "user_mappings", "user_mapping_options");
    let definition = schema::require(name, true);
    let Some(role) = storage.current_role_slot(txid) else {
        return finish(definition, &[], arena);
    };
    let capacity = storage
        .foreign_user_mappings(txid)
        .map(|(_, entry)| {
            if projection == Projection::Options {
                entry.definition_for(txid).options.entries().len()
            } else {
                1
            }
        })
        .sum();
    let rows = arena
        .alloc_slice_with(capacity, |_| &[] as &[Datum])
        .map_err(|_| arena_full())?;
    let catalog = text(storage.current_database_name(txid).as_str(), arena)?;
    let mut count = 0;
    for (_, entry) in storage.foreign_user_mappings(txid) {
        let mapping = entry.definition_for(txid);
        let object = AccessObject {
            class: AccessClass::ForeignServer,
            slot: mapping.server,
        };
        if !object_visible(storage, object, role, txid) {
            continue;
        }
        let server = storage
            .foreign_server_by_slot(usize::from(mapping.server), txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "user mapping references a missing foreign server"
                )
            })?;
        let (user, authorization) = match mapping.user {
            ForeignMappingUser::Public => (0, text("PUBLIC", arena)?),
            ForeignMappingUser::Role(mapped) => (
                storage.role_oid(usize::from(mapped)) as u32,
                text(storage.role_name(usize::from(mapped), txid).as_str(), arena)?,
            ),
        };
        let summary = [authorization, catalog, text(server.name.as_str(), arena)?];
        if projection == Projection::Options {
            append_options(
                rows,
                &mut count,
                &summary,
                mapping.options.entries().iter().copied(),
                mapping_options_visible(storage, mapping, txid),
                arena,
            )?;
            continue;
        }
        rows[count] = if projection == Projection::Helper {
            row(
                &[
                    Datum::Oid(entry.oid() as u32),
                    foreign_options_datum(&mapping.options, arena)?,
                    Datum::Oid(user),
                    summary[0],
                    summary[1],
                    summary[2],
                    owner_name(storage, object.class, usize::from(object.slot), txid, arena)?,
                ],
                arena,
            )?
        } else {
            row(&summary, arena)?
        };
        count += 1;
    }
    finish(definition, &rows[..count], arena)
}
