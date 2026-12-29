//! Trigger reports over the selected pg_trigger and relation rows.
//! Source: https://github.com/postgres/postgres/blob/REL_18_6/src/backend/catalog/information_schema.sql

use super::information::owner_is_enabled;
use super::view_rows::{CatalogRow, Index, NamespaceJoin, Output};
use super::views::{Base, Read};
use super::{Arena, Datum, SqlError, Storage, SynthTable, arena_full, text};
use crate::mem::arena::ArenaList;
use crate::sql::eval::{CatalogAccess, PrivilegeColumn, PrivilegeRelation, sqlstate};
use crate::sql_err;

const COLUMN_PRIVILEGES: &str = "INSERT, UPDATE, REFERENCES";
const RELATION_PRIVILEGES: &str = "INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER";
const EVENTS: [(i32, &str); 3] = [(4, "INSERT"), (8, "DELETE"), (16, "UPDATE")];

#[derive(Clone, Copy)]
struct Trigger<'a> {
    definition: CatalogRow<'a>,
    relation: i32,
    schema: &'a str,
    table: &'a str,
    name: &'a str,
    owned: bool,
}

impl<'a> Trigger<'a> {
    fn identity(self, database: Datum<'a>) -> [Datum<'a>; 6] {
        [
            database,
            Datum::Text(self.schema),
            Datum::Text(self.name),
            database,
            Datum::Text(self.schema),
            Datum::Text(self.table),
        ]
    }
}

fn visit_triggers<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
    mut visit: impl FnMut(Trigger<'a>) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let triggers = read.base(storage, Base::Trigger, transaction, arena)?;
    let classes = Index::oid(read.base(storage, Base::Class, transaction, arena)?, arena)?;
    let namespaces = Index::oid(
        read.base(storage, Base::Namespace, transaction, arena)?,
        arena,
    )?;
    let relations = NamespaceJoin::new(&classes, &namespaces, "relnamespace")?;
    let catalog = crate::sql::query::storage_catalog(storage, arena, transaction);
    for values in triggers.rows {
        let definition = CatalogRow {
            definition: triggers.def,
            values,
        };
        if definition.boolean("tgisinternal")? {
            continue;
        }
        let relation = definition.integer("tgrelid")?;
        for (relation_row, namespace) in relations.joined(Some((relation as u32, 0))) {
            if !catalog.is_other_temporary_namespace(namespace.integer("oid")?) {
                visit(Trigger {
                    definition,
                    relation,
                    schema: namespace.string("nspname")?,
                    table: relation_row.string("relname")?,
                    name: definition.string("tgname")?,
                    owned: owner_is_enabled(
                        storage,
                        transaction,
                        relation_row.integer("relowner")?,
                    ),
                })?;
            }
        }
    }
    Ok(())
}

pub(super) fn update_columns<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let attributes = Index::attributes(
        read.base(storage, Base::Attribute, transaction, arena)?,
        arena,
    )?;
    let catalog = crate::sql::query::storage_catalog(storage, arena, transaction);
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut output = Output::new(arena);
    visit_triggers(storage, transaction, read, arena, |trigger| {
        let identity = trigger.identity(database);
        for &number in trigger.definition.integers("tgattr", arena)? {
            for attribute in attributes.matching_rows((trigger.relation as u32, number)) {
                if trigger.owned
                    || catalog.has_column_privilege(
                        None,
                        PrivilegeRelation::Oid(trigger.relation),
                        PrivilegeColumn::Number(i16::try_from(number).map_err(|_| {
                            sql_err!(
                                sqlstate::INTERNAL_ERROR,
                                "trigger attribute number is out of range"
                            )
                        })?),
                        COLUMN_PRIVILEGES,
                    )? == Some(true)
                {
                    output.push(&[
                        identity[0],
                        identity[1],
                        identity[2],
                        identity[3],
                        identity[4],
                        identity[5],
                        attribute.get("attname")?,
                    ])?;
                }
            }
        }
        Ok(())
    })?;
    output.finish("triggered_update_columns", true)
}

/// The view searches for the action keyword starting at character 48.
fn action_statement(definition: &str) -> Datum<'_> {
    let after_prefix = definition
        .char_indices()
        .nth(47)
        .map_or(definition.len(), |(offset, _)| offset);
    let begin = definition[after_prefix..]
        .find("EXECUTE FUNCTION")
        .map_or_else(
            || {
                definition
                    .char_indices()
                    .nth(46)
                    .map_or(definition.len(), |(offset, _)| offset)
            },
            |offset| after_prefix + offset,
        );
    Datum::Text(&definition[begin..])
}

pub(super) fn triggers<'a>(
    storage: &Storage,
    transaction: u32,
    read: Read,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let catalog = crate::sql::query::storage_catalog(storage, arena, transaction);
    let database = text(storage.current_database_name(transaction).as_str(), arena)?;
    let mut selected = ArenaList::new(arena);
    visit_triggers(storage, transaction, read, arena, |trigger| {
        let relation = PrivilegeRelation::Oid(trigger.relation);
        if trigger.definition.integer("tgtype")? & (4 | 8 | 16) != 0
            && (trigger.owned
                || catalog.has_table_privilege(None, relation, RELATION_PRIVILEGES)? == Some(true)
                || catalog.has_any_column_privilege(None, relation, COLUMN_PRIVILEGES)?
                    == Some(true))
        {
            selected.push(trigger).map_err(|_| arena_full())?;
        }
        Ok(())
    })?;
    let selected = selected.as_mut_slice().map_err(|_| arena_full())?;
    selected.sort_unstable_by_key(|trigger| (trigger.schema, trigger.table, trigger.name));
    let mut output = Output::new(arena);
    let mut previous_relation = None;
    let mut order = [[[0i32; 3]; 3]; 2];
    for trigger in selected {
        let relation = (trigger.schema, trigger.table);
        if previous_relation != Some(relation) {
            order = [[[0; 3]; 3]; 2];
            previous_relation = Some(relation);
        }
        let flags = trigger.definition.integer("tgtype")?;
        let row_level = flags & 1 != 0;
        let orientation = if row_level { "ROW" } else { "STATEMENT" };
        let (timing_index, timing) = match flags & 66 {
            2 => (0, "BEFORE"),
            64 => (1, "INSTEAD OF"),
            _ => (2, "AFTER"),
        };
        let (condition, action) = match super::trigger_def_text(
            storage,
            transaction,
            trigger.definition.integer("oid")?,
            false,
            arena,
        )? {
            Some(definition) => (
                if trigger.owned {
                    crate::sql::eval::regex_substring(
                        definition,
                        r".{35,} WHEN \((.+)\) EXECUTE FUNCTION",
                    )?
                } else {
                    Datum::Null
                },
                action_statement(definition),
            ),
            None => (Datum::Null, Datum::Null),
        };
        let identity = trigger.identity(database);
        for (event_index, (flag, event)) in EVENTS.into_iter().enumerate() {
            if flags & flag == 0 {
                continue;
            }
            let position = &mut order[usize::from(row_level)][timing_index][event_index];
            *position = position.checked_add(1).ok_or_else(arena_full)?;
            output.push(&[
                identity[0],
                identity[1],
                identity[2],
                Datum::Text(event),
                identity[3],
                identity[4],
                identity[5],
                Datum::Int4(*position),
                condition,
                action,
                Datum::Text(orientation),
                Datum::Text(timing),
                trigger.definition.get("tgoldtable")?,
                trigger.definition.get("tgnewtable")?,
                Datum::Null,
                Datum::Null,
                Datum::Null,
            ])?;
        }
    }
    output.finish("triggers", true)
}
