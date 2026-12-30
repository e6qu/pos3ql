//! Set-returning functions in the select list, and scalar or set-returning
//! functions used as row sources in FROM.
//!
//! A set-returning function in the select list makes each input row produce as
//! many output rows as the function yields, so the projection has to know how
//! many that is before it can emit any of them. In FROM the same function is a
//! table, and needs a definition — column names and types — that the ordinary
//! scan machinery can resolve against, which is what is synthesized here.

use crate::mem::arena::{Arena, ArenaList, ArenaString};
use crate::sql::ast::{Expr, Select, SelectItem, SetTree, TableRef};
use crate::sql::eval::{ColumnLookup, EvalHooks, ProjectSetValue, SqlError, eval_full, sqlstate};
use crate::sql::exec::MAX_PROJ;

use crate::sql::types::{ColDesc, ColType, Datum};
use crate::sql_err;
use crate::storage::{
    ColumnMeta, ColumnSet, MAX_COLUMNS, RelationDefinition, RoutineDef, SqlName, Storage,
};
use crate::util::StackStr;

use super::setops::describe_set_body;
use super::subquery::subquery_witness;

use super::{QueryScope, arena_full, describe_scope_items, record_star_width};

enum SrfArity {
    Exact(usize),
    Between(usize, usize),
}

impl SrfArity {
    fn accepts(&self, count: usize) -> bool {
        match *self {
            Self::Exact(expected) => count == expected,
            Self::Between(minimum, maximum) => (minimum..=maximum).contains(&count),
        }
    }
}

// Execution contracts cover every supported set function. The public pg_proc
// inventory is a separate compatibility surface and is still incomplete.
fn srf_arity_unqualified(name: &str) -> Option<SrfArity> {
    let named = |names: &[&str]| {
        names
            .iter()
            .any(|candidate| name.eq_ignore_ascii_case(candidate))
    };
    if is_event_trigger_introspection(name)
        || named(&[
            "pg_cursor",
            "pg_listening_channels",
            "pg_available_extensions",
            "pg_available_extension_versions",
        ])
    {
        Some(SrfArity::Exact(0))
    } else if is_json_each_name(name)
        || named(&[
            "_pg_expandarray",
            "unnest",
            "jsonb_object_keys",
            "json_object_keys",
            "jsonb_array_elements",
            "json_array_elements",
            "jsonb_array_elements_text",
            "json_array_elements_text",
            "pg_snapshot_xip",
            "txid_snapshot_xip",
            "pg_options_to_table",
            "pg_partition_ancestors",
            "pg_partition_tree",
            "aclexplode",
            "pg_get_sequence_data",
            "ts_token_type",
        ])
    {
        Some(SrfArity::Exact(1))
    } else if named(&[
        "jsonb_populate_recordset",
        "pg_input_error_info",
        "ts_parse",
    ]) {
        Some(SrfArity::Exact(2))
    } else if regex_srf_name(name).is_some()
        || named(&[
            "generate_series",
            "string_to_table",
            "generate_subscripts",
            "json_populate_recordset",
        ])
    {
        Some(SrfArity::Between(2, 3))
    } else if named(&["jsonb_path_query", "jsonb_path_query_tz"]) {
        Some(SrfArity::Between(2, 4))
    } else if named(&["ts_debug", "ts_stat"]) {
        Some(SrfArity::Between(1, 2))
    } else if named(&["pg_get_publication_tables"]) {
        Some(SrfArity::Between(1, crate::storage::MAX_ROUTINE_ARGUMENTS))
    } else {
        None
    }
}

/// Candidate spelling only: typed catalog selection still decides user overloads.
pub(crate) fn builtin_set_routine_name(written: &str) -> Option<&str> {
    let (qualifier, name) = written
        .split_once('.')
        .map_or((None, written), |(schema, name)| (Some(schema), name));
    if name.bytes().any(|byte| byte.is_ascii_uppercase()) || srf_arity_unqualified(name).is_none() {
        return None;
    }
    let schema = crate::sql::catalog::builtin_callable_schema(name)?;
    match qualifier {
        Some(qualifier) if qualifier == schema => Some(name),
        None if schema == "pg_catalog"
            || schema == "information_schema" && crate::storage::information_schema_on_path() =>
        {
            Some(name)
        }
        _ => None,
    }
}

fn srf_arity(name: &str) -> Option<SrfArity> {
    srf_arity_unqualified(builtin_set_routine_name(name)?)
}

/// Whether `name` is one of the supported set-returning functions.
pub(crate) fn is_srf_name(name: &str) -> bool {
    srf_arity(name).is_some()
}

/// `Some(versions)` for `pg_available_extension_versions` (`true`) and
/// `pg_available_extensions` (`false`).
fn available_extensions_function(name: &str) -> Option<bool> {
    if name.eq_ignore_ascii_case("pg_available_extensions") {
        Some(false)
    } else if name.eq_ignore_ascii_case("pg_available_extension_versions") {
        Some(true)
    } else {
        None
    }
}

fn is_object_address_record_function(name: &str) -> bool {
    name.eq_ignore_ascii_case("pg_identify_object")
        || name.eq_ignore_ascii_case("pg_identify_object_as_address")
        || name.eq_ignore_ascii_case("pg_get_object_address")
}

fn regex_srf_name(name: &str) -> Option<&str> {
    match name.split_once('.') {
        Some((schema, routine))
            if schema == "pg_catalog"
                && matches!(routine, "regexp_matches" | "regexp_split_to_table") =>
        {
            Some(routine)
        }
        None if matches!(name, "regexp_matches" | "regexp_split_to_table") => Some(name),
        _ => None,
    }
}

fn is_event_trigger_introspection(name: &str) -> bool {
    name.eq_ignore_ascii_case("pg_event_trigger_ddl_commands")
        || name.eq_ignore_ascii_case("pg_event_trigger_dropped_objects")
}

fn is_logical_slot_record_function(name: &str) -> bool {
    name.eq_ignore_ascii_case("pg_create_logical_replication_slot")
        || name.eq_ignore_ascii_case("pg_copy_logical_replication_slot")
        || name.eq_ignore_ascii_case("pg_replication_slot_advance")
}

fn require_no_arguments(name: &str, arguments: &[&Expr<'_>]) -> Result<(), SqlError> {
    if arguments.is_empty() {
        Ok(())
    } else {
        Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "function {}(...) does not exist",
            name
        ))
    }
}

fn event_trigger_column_names(name: &str) -> &'static [&'static str] {
    if name.eq_ignore_ascii_case("pg_event_trigger_ddl_commands") {
        &[
            "classid",
            "objid",
            "objsubid",
            "command_tag",
            "object_type",
            "schema_name",
            "object_identity",
            "in_extension",
            "command",
        ]
    } else {
        &[
            "classid",
            "objid",
            "objsubid",
            "original",
            "normal",
            "is_temporary",
            "object_type",
            "schema_name",
            "object_name",
            "object_identity",
            "address_names",
            "address_args",
        ]
    }
}

fn event_trigger_column_types(name: &str) -> &'static [ColType] {
    if name.eq_ignore_ascii_case("pg_event_trigger_ddl_commands") {
        &[
            ColType::Oid,
            ColType::Oid,
            ColType::Int4,
            ColType::Text,
            ColType::Text,
            ColType::Text,
            ColType::Text,
            ColType::Bool,
            ColType::PgDdlCommand,
        ]
    } else {
        &[
            ColType::Oid,
            ColType::Oid,
            ColType::Int4,
            ColType::Bool,
            ColType::Bool,
            ColType::Bool,
            ColType::Text,
            ColType::Text,
            ColType::Text,
            ColType::Text,
            ColType::Array(crate::sql::types::ArrElem::Text),
            ColType::Array(crate::sql::types::ArrElem::Text),
        ]
    }
}

fn event_text_array<'a, const N: usize>(
    parts: &[StackStr<N>],
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let mut values = [Datum::Null; crate::sql::event_trigger::MAX_ADDRESS_PARTS];
    for (value, part) in values.iter_mut().zip(parts) {
        *value = Datum::Text(part.as_str());
    }
    Ok(Datum::Array {
        element: crate::sql::types::ArrElem::Text,
        raw: crate::sql::array::build(&values[..parts.len()], arena)?,
    })
}

fn event_trigger_rows<'a>(
    name: &str,
    arguments: &[&Expr<'_>],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a [&'a [u8]], SqlError> {
    require_no_arguments(name, arguments)?;
    const EMPTY: &[u8] = &[];
    if name.eq_ignore_ascii_case("pg_event_trigger_ddl_commands") {
        return crate::sql::event_trigger::with_ddl_commands(|commands| {
            let rows = arena
                .alloc_slice_with(commands.len(), |_| EMPTY)
                .map_err(|_| arena_full())?;
            let mut count = 0;
            for command in commands {
                let Some(object) = command.object(storage, txid)? else {
                    continue;
                };
                let addressed = command.addressed();
                let class_id = if addressed {
                    Datum::Oid(object.class_id as u32)
                } else {
                    Datum::Null
                };
                let object_id = if addressed {
                    Datum::Oid(object.object_id as u32)
                } else {
                    Datum::Null
                };
                let sub_id = if addressed {
                    Datum::Int4(object.sub_id)
                } else {
                    Datum::Null
                };
                let identity = if addressed {
                    Datum::Text(object.identity.as_str())
                } else {
                    Datum::Null
                };
                rows[count] = crate::sql::exec::encode_projected_pub(
                    &[
                        class_id,
                        object_id,
                        sub_id,
                        Datum::Text(command.command_tag.as_str()),
                        Datum::Text(object.object_type.as_str()),
                        object
                            .schema_name
                            .as_ref()
                            .map_or(Datum::Null, |v| Datum::Text(v.as_str())),
                        identity,
                        Datum::Bool(command.in_extension),
                        Datum::PgDdlCommand,
                    ],
                    arena,
                )?;
                count += 1;
            }
            Ok(&rows[..count])
        })?;
    }
    crate::sql::event_trigger::with_dropped_objects(|objects| {
        let rows = arena
            .alloc_slice_with(objects.len(), |_| EMPTY)
            .map_err(|_| arena_full())?;
        for (slot, dropped) in rows.iter_mut().zip(objects) {
            let object = dropped.object(storage, txid)?;
            *slot = crate::sql::exec::encode_projected_pub(
                &[
                    Datum::Oid(object.class_id as u32),
                    Datum::Oid(object.object_id as u32),
                    Datum::Int4(object.sub_id),
                    Datum::Bool(dropped.original),
                    Datum::Bool(dropped.normal),
                    Datum::Bool(dropped.temporary),
                    Datum::Text(object.object_type.as_str()),
                    object
                        .schema_name
                        .as_ref()
                        .map_or(Datum::Null, |v| Datum::Text(v.as_str())),
                    object
                        .object_name
                        .as_ref()
                        .map_or(Datum::Null, |v| Datum::Text(v.as_str())),
                    Datum::Text(object.identity.as_str()),
                    event_text_array(&object.address_names[..object.address_name_count], arena)?,
                    event_text_array(&object.address_args[..object.address_arg_count], arena)?,
                ],
                arena,
            )?;
        }
        Ok(&*rows)
    })?
}

fn srf_signature_error(name: &str) -> SqlError {
    sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "function {}(...) does not exist",
        name
    )
}

pub(super) fn tsvector_unnest_values<'a>(
    vector: &crate::sql::full_text::Vector<'a>,
    index: usize,
    arena: &'a Arena,
) -> Result<[Datum<'a>; 3], SqlError> {
    let (lexeme, positions) = vector.lexeme(index).expect("vector index");
    let position_values = arena
        .alloc_slice_with(positions.len(), |_| Datum::Null)
        .map_err(|_| arena_full())?;
    let weight_values = arena
        .alloc_slice_with(positions.len(), |_| Datum::Null)
        .map_err(|_| arena_full())?;
    for (position_index, position) in positions.iter().enumerate() {
        position_values[position_index] = Datum::Int2(position.number as i16);
        weight_values[position_index] = Datum::Text(match position.weight {
            3 => "A",
            2 => "B",
            1 => "C",
            _ => "D",
        });
    }
    Ok([
        Datum::Text(lexeme),
        Datum::Array {
            element: crate::sql::types::ArrElem::Int2,
            raw: crate::sql::array::build(position_values, arena)?,
        },
        Datum::Array {
            element: crate::sql::types::ArrElem::Text,
            raw: crate::sql::array::build(weight_values, arena)?,
        },
    ])
}

fn evaluate_publication_arguments<'a, R: ColumnLookup<'a>>(
    arguments: &'a [&'a Expr<'a>],
    variadic: bool,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &R,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<&'a [Datum<'a>], SqlError> {
    evaluate_publication_arguments_with(arguments, variadic, arena, |argument| {
        eval_full(argument, arena, params, row, hooks)
    })
}

fn evaluate_publication_arguments_with<'a, F>(
    arguments: &'a [&'a Expr<'a>],
    variadic: bool,
    arena: &'a Arena,
    mut evaluate: F,
) -> Result<&'a [Datum<'a>], SqlError>
where
    F: FnMut(&'a Expr<'a>) -> Result<Datum<'a>, SqlError>,
{
    if arguments.is_empty() {
        return Err(srf_signature_error("pg_get_publication_tables"));
    }
    if variadic {
        if arguments.len() != 1 {
            return Err(srf_signature_error("pg_get_publication_tables"));
        }
        return match evaluate(arguments[0])? {
            Datum::Null => Ok(&[]),
            Datum::Array {
                element: crate::sql::types::ArrElem::Text,
                raw,
            } => {
                let values = arena
                    .alloc_slice_with(crate::sql::array::len(raw), |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                for (value, source) in values.iter_mut().zip(crate::sql::array::elements(
                    raw,
                    crate::sql::types::ArrElem::Text,
                )) {
                    *value = match source {
                        Datum::Text(value) => Datum::Text(value),
                        Datum::Null => {
                            return Err(sql_err!(
                                sqlstate::NULL_VALUE_NOT_ALLOWED,
                                "null array element not allowed in this context"
                            ));
                        }
                        _ => unreachable!("text array has text elements"),
                    };
                }
                Ok(values)
            }
            _ => Err(srf_signature_error("pg_get_publication_tables")),
        };
    }
    let values = arena
        .alloc_slice_with(arguments.len(), |_| Datum::Null)
        .map_err(|_| arena_full())?;
    for (value, argument) in values.iter_mut().zip(arguments) {
        *value = evaluate(argument)?;
        match value {
            Datum::Text(_) | Datum::Bpchar(_) => {}
            Datum::Null => {
                return Err(sql_err!(
                    sqlstate::NULL_VALUE_NOT_ALLOWED,
                    "null array element not allowed in this context"
                ));
            }
            _ => return Err(srf_signature_error("pg_get_publication_tables")),
        }
    }
    Ok(values)
}

#[derive(Clone, Copy)]
struct PublishedRelation {
    publication_slot: usize,
    relation_slot: usize,
}

fn publication_member_for(
    storage: &Storage,
    txid: u32,
    definition: crate::storage::PublicationDefinition,
    table_slot: usize,
) -> Option<usize> {
    if let Some(index) = definition.tables[..definition.table_count]
        .iter()
        .position(|member| usize::from(*member) == table_slot)
    {
        return Some(index);
    }
    let mut partition = table_slot;
    while let Some(attachment) = storage.table_def(partition, txid).partition.attachment {
        partition = usize::from(attachment.parent);
        if let Some(index) = definition.tables[..definition.table_count]
            .iter()
            .position(|member| usize::from(*member) == partition)
        {
            return Some(index);
        }
    }
    definition.tables[..definition.table_count]
        .iter()
        .enumerate()
        .find_map(|(index, member)| {
            let member = usize::from(*member);
            (definition.table_include_descendants[index]
                && storage.relation_descends_from(table_slot, member, txid))
            .then_some(index)
        })
}

fn publication_schema_member_for(
    storage: &Storage,
    txid: u32,
    definition: crate::storage::PublicationDefinition,
    table_slot: usize,
) -> bool {
    let mut current = table_slot;
    loop {
        let schema_selected = storage
            .find_schema(storage.table_def(current, txid).schema.as_str())
            .is_some_and(|slot| {
                definition.schemas[..definition.schema_count].contains(&(slot as u8))
            });
        if schema_selected {
            return true;
        }
        let Some(attachment) = storage.table_def(current, txid).partition.attachment else {
            return false;
        };
        current = usize::from(attachment.parent);
    }
}

fn publication_partition_root_for(storage: &Storage, txid: u32, table_slot: usize) -> usize {
    let mut current = table_slot;
    while let Some(attachment) = storage.table_def(current, txid).partition.attachment {
        current = usize::from(attachment.parent);
    }
    current
}

fn publication_output_relation_for(
    storage: &Storage,
    txid: u32,
    definition: crate::storage::PublicationDefinition,
    table_slot: usize,
    explicit: Option<usize>,
) -> usize {
    if !definition.publish_via_partition_root {
        return table_slot;
    }
    if definition.all_tables {
        return publication_partition_root_for(storage, txid, table_slot);
    }
    if let Some(index) = explicit {
        return usize::from(definition.tables[index]);
    }
    let mut current = table_slot;
    let mut selected = table_slot;
    loop {
        let schema_selected = storage
            .find_schema(storage.table_def(current, txid).schema.as_str())
            .is_some_and(|slot| {
                definition.schemas[..definition.schema_count].contains(&(slot as u8))
            });
        if schema_selected {
            selected = current;
        }
        let Some(attachment) = storage.table_def(current, txid).partition.attachment else {
            return selected;
        };
        current = usize::from(attachment.parent);
    }
}

fn publication_int2vector<'a>(
    mask: ColumnSet,
    table: &crate::storage::TableDef,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let count = mask.count_ones() as usize;
    let raw = arena
        .alloc_slice_with(count * 2, |_| 0u8)
        .map_err(|_| arena_full())?;
    let mut output = 0usize;
    for column in 0..MAX_COLUMNS {
        if !mask.contains(column) {
            continue;
        }
        let attribute_number = i16::try_from(table.attribute_number(column)).map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "publication column number is too large"
            )
        })?;
        raw[output * 2..output * 2 + 2].copy_from_slice(&attribute_number.to_le_bytes());
        output += 1;
    }
    Ok(Datum::Int2Vector {
        lower_bound: 0,
        raw,
    })
}

fn publication_table_rows<'a>(
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    arguments: &[Datum<'a>],
) -> Result<&'a [&'a [u8]], SqlError> {
    let mut names = ArenaList::new(arena);
    for argument in arguments {
        match argument {
            Datum::Text(name) | Datum::Bpchar(name) => {
                names.push(*name).map_err(|_| arena_full())?;
            }
            _ => return Err(srf_signature_error("pg_get_publication_tables")),
        }
    }

    let mut published: ArenaList<'a, PublishedRelation> = ArenaList::new(arena);
    let mut any_via_root = false;
    for name in names.as_slice() {
        let (publication_slot, publication) = storage
            .publications_with_slots_visible_to(txid)
            .find(|(_, publication)| publication.name_for(txid).as_str() == *name)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "publication \"{}\" does not exist",
                    name
                )
            })?;
        let definition = publication.definition_for(txid);
        any_via_root |= definition.publish_via_partition_root;
        let publication_start = published.len();
        for (table_slot, table) in storage.live_tables() {
            if !table.visible_to(txid) {
                continue;
            }
            let explicit = publication_member_for(storage, txid, definition, table_slot);
            let schema = publication_schema_member_for(storage, txid, definition, table_slot);
            if !definition.all_tables && !schema && explicit.is_none() {
                continue;
            }
            if !definition.publish_via_partition_root
                && storage
                    .table_def(table_slot, txid)
                    .partition
                    .is_partitioned()
            {
                continue;
            }
            let relation_slot =
                publication_output_relation_for(storage, txid, definition, table_slot, explicit);
            if published.as_slice()[publication_start..]
                .iter()
                .any(|entry| entry.relation_slot == relation_slot)
            {
                continue;
            }
            published
                .push(PublishedRelation {
                    publication_slot,
                    relation_slot,
                })
                .map_err(|_| arena_full())?;
        }
    }

    let published = published.as_slice();
    const EMPTY_ROW: &[u8] = &[];
    let rows = arena
        .alloc_slice_with(published.len(), |_| EMPTY_ROW)
        .map_err(|_| arena_full())?;
    let mut row_count = 0usize;
    for info in published {
        if any_via_root {
            let mut ancestor = storage
                .table_def(info.relation_slot, txid)
                .partition
                .attachment;
            let mut shadowed = false;
            while let Some(attachment) = ancestor {
                let parent = usize::from(attachment.parent);
                if published.iter().any(|other| other.relation_slot == parent) {
                    shadowed = true;
                    break;
                }
                ancestor = storage.table_def(parent, txid).partition.attachment;
            }
            if shadowed {
                continue;
            }
        }
        let (_, publication) = storage
            .publications_with_slots_visible_to(txid)
            .find(|(slot, _)| *slot == info.publication_slot)
            .expect("published relation retains a visible publication");
        let definition = publication.definition_for(txid);
        let table = storage.table_def(info.relation_slot, txid);
        let explicit = definition.tables[..definition.table_count]
            .iter()
            .position(|member| usize::from(*member) == info.relation_slot);
        let schema = storage
            .find_schema(table.schema.as_str())
            .is_some_and(|slot| {
                definition.schemas[..definition.schema_count].contains(&(slot as u8))
            });
        let implicit_mask = || {
            let mut mask = ColumnSet::EMPTY;
            for (column, metadata) in table.columns().iter().enumerate() {
                if !metadata.default.is_generated()
                    || definition.publish_generated_columns
                        == crate::storage::PublishGeneratedColumns::Stored
                {
                    mask.insert(column);
                }
            }
            mask
        };
        let (column_mask, filter) = if definition.all_tables || schema {
            (implicit_mask(), None)
        } else if let Some(index) = explicit {
            let selected = definition.table_column_masks[index];
            (
                if selected.is_empty() {
                    implicit_mask()
                } else {
                    selected
                },
                (!definition.table_filters.get(index).is_empty())
                    .then(|| definition.table_filters.get(index)),
            )
        } else {
            (implicit_mask(), None)
        };
        let qual = match filter {
            Some(filter) => Datum::PgNodeTree(crate::sql::catalog::expressions::bind(
                filter,
                crate::sql::catalog::expressions::Kind::Expression,
                Some(&table),
                arena,
            )?),
            None => Datum::Null,
        };
        rows[row_count] = crate::sql::exec::encode_projected_pub(
            &[
                Datum::Oid(storage.publication_at(info.publication_slot).oid() as u32),
                Datum::Oid(crate::sql::catalog::user_table_oid(storage, info.relation_slot) as u32),
                publication_int2vector(column_mask, &table, arena)?,
                qual,
            ],
            arena,
        )?;
        row_count += 1;
    }
    Ok(&rows[..row_count])
}

/// The set-returning function call (if any) driving a single expression's
/// expansion — the outermost SRF reachable through wrapping expressions.
pub(super) fn srf_in_expr<'a>(e: &'a Expr<'a>) -> Option<&'a Expr<'a>> {
    let mut found = None;
    let _ = for_each_srf(e, &mut |call| {
        if found.is_none() {
            found = Some(call);
        }
        Ok(())
    });
    found
}

/// Visits the independently lockstepped outer SRFs in one target expression.
/// Nested calls belong to the lower project-set level owned by their parent.
fn for_each_srf<'a>(
    expression: &'a Expr<'a>,
    visit: &mut dyn FnMut(&'a Expr<'a>) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    if matches!(expression, Expr::Call { name, .. } if is_srf_name(name)) {
        return visit(expression);
    }
    super::walk_children(expression, &mut |child| for_each_srf(child, visit))
}

/// The SRF (if any) driving a single select item's expansion.
pub(super) fn srf_in_item<'a>(item: &'a SelectItem<'a>) -> Option<&'a Expr<'a>> {
    match item {
        SelectItem::Expr { expression, .. } => srf_in_expr(expression),
        SelectItem::RecordStar(base) => srf_in_expr(base),
        SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => None,
    }
}

/// Finds a set-returning function call among the SELECT items (the whole call
/// node, so the caller can compute its row count), or None for a single row.
pub(super) fn find_srf<'a>(items: &'a [SelectItem<'a>]) -> Option<&'a Expr<'a>> {
    items.iter().find_map(srf_in_item)
}

/// Whether a SELECT list contains a built-in or catalog set-returning call.
/// This is a planning predicate: overload selection still happens at the
/// typed execution boundary once the input row is available.
pub(crate) fn expression_has_project_set(
    expression: &Expr<'_>,
    storage: &Storage,
    txid: u32,
) -> bool {
    if let Expr::Call { name, args, .. } = expression
        && (is_srf_name(name) || storage.has_set_routine_candidate(name, args.len(), txid))
    {
        return true;
    }
    let mut found = false;
    let _ = super::walk_children(expression, &mut |child| {
        found |= expression_has_project_set(child, storage, txid);
        Ok(())
    });
    found
}

pub(super) fn has_project_set(items: &[SelectItem<'_>], storage: &Storage, txid: u32) -> bool {
    items.iter().any(|item| match item {
        SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
            expression_has_project_set(expression, storage, txid)
        }
        SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => false,
    })
}

pub(super) struct ProjectSet<'a> {
    pub count: usize,
    pub values: &'a [ProjectSetValue<'a>],
    pub any: bool,
    /// The `ProjectSet` node that counts the rows the calls return.
    node: super::instrument::Node,
}

impl ProjectSet<'_> {
    pub(super) const fn empty() -> Self {
        Self {
            count: 0,
            values: &[],
            any: false,
            node: super::instrument::Node::NONE,
        }
    }

    pub(super) const fn single() -> Self {
        Self {
            count: 1,
            values: &[],
            any: false,
            node: super::instrument::Node::NONE,
        }
    }

    /// The calls PostgreSQL's `ExecProjectSRF` makes for one input row read
    /// to its end: one per output row, then, when the list returns sets, one
    /// that finds every set-returning function done. That last call still
    /// evaluates the other outputs (their calls and errors happen) and
    /// returns no row, so call `count + 1` is evaluated and discarded.
    pub(super) const fn calls(&self) -> usize {
        if self.any { self.count + 1 } else { self.count }
    }

    /// Whether call `call` (1-based) returns a row. Ask once per call: a
    /// returned row counts toward the `ProjectSet` node, as PostgreSQL's
    /// counts the rows it returns, not those `Limit` never asks for.
    pub(super) fn returns_row(&self, call: usize) -> bool {
        let returns = call <= self.count;
        if returns {
            self.node.row();
        }
        returns
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_project_set<'a, R: ColumnLookup<'a>>(
    items: &'a [SelectItem<'a>],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &R,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<ProjectSet<'a>, SqlError> {
    let empty = ProjectSetValue {
        node: None,
        values: &[],
        fixed_index: None,
    };
    let mut materialized = [empty; MAX_PROJ];
    let mut materialized_count = 0usize;
    let mut max = 0usize;
    let mut any = false;

    fn visit<'a, R: ColumnLookup<'a>>(
        expression: &'a Expr<'a>,
        storage: &Storage,
        txid: u32,
        arena: &'a Arena,
        params: &[Datum<'a>],
        row: &R,
        hooks: &EvalHooks<'_, 'a>,
        materialized: &mut [ProjectSetValue<'a>; MAX_PROJ],
        materialized_count: &mut usize,
        max: &mut usize,
        any: &mut bool,
    ) -> Result<(), SqlError> {
        let Expr::Call { .. } = expression else {
            return super::walk_children(expression, &mut |child| {
                visit(
                    child,
                    storage,
                    txid,
                    arena,
                    params,
                    row,
                    hooks,
                    materialized,
                    materialized_count,
                    max,
                    any,
                )
            });
        };
        let columns = crate::sql::eval::RuntimeColumnTypes {
            row,
            catalog: hooks.catalog,
        };
        if !crate::sql::exec::resolved_set_call(expression, &columns, storage, txid)? {
            return super::walk_children(expression, &mut |child| {
                visit(
                    child,
                    storage,
                    txid,
                    arena,
                    params,
                    row,
                    hooks,
                    materialized,
                    materialized_count,
                    max,
                    any,
                )
            });
        }
        if materialized[..*materialized_count]
            .iter()
            .any(|set| set.node.is_some_and(|node| core::ptr::eq(node, expression)))
        {
            return Ok(());
        }
        if *materialized_count == materialized.len() {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "select list has too many set-returning functions"
            ));
        }
        let values = materialize_call(expression, storage, txid, arena, params, row, hooks)?;
        materialized[*materialized_count] = ProjectSetValue {
            node: Some(expression),
            values,
            fixed_index: None,
        };
        *materialized_count += 1;
        *max = (*max).max(values.len());
        *any = true;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_call<'a, R: ColumnLookup<'a>>(
        expression: &'a Expr<'a>,
        storage: &Storage,
        txid: u32,
        arena: &'a Arena,
        params: &[Datum<'a>],
        row: &R,
        hooks: &EvalHooks<'_, 'a>,
    ) -> Result<&'a [Datum<'a>], SqlError> {
        let Expr::Call { args, .. } = expression else {
            unreachable!("project-set materialization requires a call")
        };
        let empty = ProjectSetValue {
            node: None,
            values: &[],
            fixed_index: None,
        };
        let mut nested = [empty; MAX_PROJ];
        let mut nested_count = 0usize;
        let mut nested_max = 0usize;
        let mut nested_any = false;
        for argument in *args {
            visit(
                argument,
                storage,
                txid,
                arena,
                params,
                row,
                hooks,
                &mut nested,
                &mut nested_count,
                &mut nested_max,
                &mut nested_any,
            )?;
        }
        if !nested_any {
            return materialize_direct(expression, storage, txid, arena, params, row, hooks);
        }

        const EMPTY_VALUES: &[Datum<'_>] = &[];
        let chunks = arena
            .alloc_slice_with(nested_max, |_| EMPTY_VALUES)
            .map_err(|_| arena_full())?;
        let mut total = 0usize;
        for (offset, chunk) in chunks.iter_mut().enumerate() {
            let mut selected = nested;
            for value in &mut selected[..nested_count] {
                value.fixed_index = Some(offset + 1);
            }
            let selected_hooks = EvalHooks {
                project_sets: Some(&selected[..nested_count]),
                ..*hooks
            };
            *chunk = materialize_direct(
                expression,
                storage,
                txid,
                arena,
                params,
                row,
                &selected_hooks,
            )?;
            total = total.checked_add(chunk.len()).ok_or_else(|| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "nested set-returning function result is too large"
                )
            })?;
        }
        let values = arena
            .alloc_slice_with(total, |_| Datum::Null)
            .map_err(|_| arena_full())?;
        let mut at = 0usize;
        for chunk in chunks {
            values[at..at + chunk.len()].copy_from_slice(chunk);
            at += chunk.len();
        }
        Ok(values)
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_direct<'a, R: ColumnLookup<'a>>(
        expression: &'a Expr<'a>,
        storage: &Storage,
        txid: u32,
        arena: &'a Arena,
        params: &[Datum<'a>],
        row: &R,
        hooks: &EvalHooks<'_, 'a>,
    ) -> Result<&'a [Datum<'a>], SqlError> {
        let Expr::Call {
            name,
            args,
            argument_names,
            variadic,
            bound_oid,
            source_position,
            ..
        } = expression
        else {
            unreachable!("project-set materialization requires a call")
        };
        if args.len() > crate::storage::MAX_ROUTINE_ARGUMENTS {
            return Err(sql_err!(
                sqlstate::TOO_MANY_ARGUMENTS,
                "set-returning call has too many arguments"
            ));
        }
        let mut input_oids =
            [crate::sql::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
        for (output, argument) in input_oids.iter_mut().zip(*args) {
            *output = crate::sql::eval::expression_type_identity(argument, row, hooks)?
                .routine_argument_oid();
        }
        let selection = if let Some(oid) = *bound_oid {
            storage.routine_slot_by_oid(oid, txid).map_or(
                crate::storage::RoutineCallSelection::Absent,
                crate::storage::RoutineCallSelection::Stored,
            )
        } else {
            storage.select_routine_call(
                name,
                argument_names,
                &input_oids[..args.len()],
                *variadic,
                txid,
                crate::storage::RoutineCallKind::Function,
            )
        };
        let mut builtin_oid = None;
        let selected = match selection {
            crate::storage::RoutineCallSelection::Stored(slot) => {
                let (schema, table) = name
                    .split_once('.')
                    .map_or((None, *name), |(schema, table)| (Some(schema), table));
                let source = arena
                    .alloc(TableRef {
                        schema,
                        table,
                        alias: None,
                        subquery: None,
                        func_args: Some(args),
                        func_argument_names: argument_names,
                        func_variadic: *variadic,
                        func_source_position: *source_position,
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
                    })
                    .map_err(|_| arena_full())?;
                let routine = capture_table_func_routine(
                    source,
                    storage,
                    txid,
                    slot,
                    &input_oids[..args.len()],
                    arena,
                )?;
                Some((source, routine))
            }
            crate::storage::RoutineCallSelection::Builtin { oid, schema }
                if builtin_set_routine_name(name).is_some()
                    && crate::sql::catalog::builtin_callable_schema(
                        name.rsplit('.').next().unwrap_or(name),
                    ) == Some(schema) =>
            {
                builtin_oid = Some(oid);
                None
            }
            crate::storage::RoutineCallSelection::Ambiguous => {
                return Err(crate::sql::exec::function_lookup_error(
                    name,
                    &input_oids[..args.len()],
                    argument_names,
                    crate::sql::exec::FunctionLookupFailure::Ambiguous,
                    &crate::sql::eval::RuntimeColumnTypes {
                        row,
                        catalog: hooks.catalog,
                    },
                ));
            }
            crate::storage::RoutineCallSelection::WrongKind { .. } => {
                return Err(crate::sql::exec::function_lookup_error(
                    name,
                    &input_oids[..args.len()],
                    argument_names,
                    crate::sql::exec::FunctionLookupFailure::IsProcedure,
                    &crate::sql::eval::RuntimeColumnTypes {
                        row,
                        catalog: hooks.catalog,
                    },
                ));
            }
            _ => {
                return Err(crate::sql::exec::function_lookup_error(
                    name,
                    &input_oids[..args.len()],
                    argument_names,
                    crate::sql::exec::FunctionLookupFailure::Missing,
                    &crate::sql::eval::RuntimeColumnTypes {
                        row,
                        catalog: hooks.catalog,
                    },
                ));
            }
        };
        if selected.is_none() {
            let oid = builtin_oid.expect("builtin project-set target was selected");
            let arguments = crate::sql::eval::bind_builtin_arguments(
                oid,
                args,
                argument_names,
                *variadic,
                arena,
            )?;
            let mut bound = *expression;
            let declaration = crate::sql::catalog::builtin_callable_by_oid(oid)
                .expect("selected builtin declaration");
            let effective_variadic = *variadic && declaration.variadic_element.is_some();
            let qualified =
                crate::stack_format!(128, "{}.{}", declaration.schema, declaration.name);
            if qualified.is_truncated() {
                return Err(arena_full());
            }
            if let Expr::Call {
                name,
                args,
                argument_names,
                variadic: bound_variadic,
                ..
            } = &mut bound
            {
                *name = arena
                    .alloc_str(qualified.as_str())
                    .map_err(|_| arena_full())?;
                *args = arguments;
                *argument_names = &[];
                *bound_variadic = effective_variadic;
            }
            let expression = &*arena.alloc(bound).map_err(|_| arena_full())?;
            let args = &arguments;
            let variadic = &effective_variadic;
            let written_name = *name;
            let builtin_name = builtin_set_routine_name(written_name).unwrap_or(written_name);
            let name = &builtin_name;
            if is_event_trigger_introspection(name) {
                let rows = event_trigger_rows(name, args, storage, txid, arena)?;
                let names = event_trigger_column_names(name);
                let types = event_trigger_column_types(name);
                let values = arena
                    .alloc_slice_with(rows.len(), |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                for (value, encoded) in values.iter_mut().zip(rows) {
                    let fields = arena
                        .alloc_slice_with(names.len(), |index| crate::sql::types::RecordField {
                            name: names[index],
                            type_oid: types[index].oid(),
                            type_mod: -1,
                            value: Datum::Null,
                        })
                        .map_err(|_| arena_full())?;
                    for (index, field) in fields.iter_mut().enumerate() {
                        field.value =
                            crate::sql::exec::decode_projected_col_record(encoded, index, arena)?;
                    }
                    *value = Datum::Record(fields);
                }
                return Ok(values);
            }
            if name.eq_ignore_ascii_case("pg_get_publication_tables") {
                let evaluated =
                    evaluate_publication_arguments(args, *variadic, arena, params, row, hooks)?;
                let rows = publication_table_rows(storage, txid, arena, evaluated)?;
                let values = arena
                    .alloc_slice_with(rows.len(), |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                let fields = [
                    ("pubid", ColType::Oid),
                    ("relid", ColType::Oid),
                    ("attrs", ColType::Int2Vector),
                    ("qual", ColType::PgNodeTree),
                ];
                for (value, encoded) in values.iter_mut().zip(rows) {
                    let decoded = arena
                        .alloc_slice_with(fields.len(), |index| crate::sql::types::RecordField {
                            name: fields[index].0,
                            type_oid: fields[index].1.oid(),
                            type_mod: -1,
                            value: Datum::Null,
                        })
                        .map_err(|_| arena_full())?;
                    for (index, field) in decoded.iter_mut().enumerate() {
                        field.value =
                            crate::sql::exec::decode_projected_col_record(encoded, index, arena)?;
                    }
                    *value = Datum::Record(decoded);
                }
                return Ok(values);
            }
            if name.eq_ignore_ascii_case("pg_input_error_info") {
                if args.len() != 2 || *variadic {
                    return Err(srf_signature_error(name));
                }
                let input = match eval_full(args[0], arena, params, row, hooks)? {
                    Datum::Text(value) | Datum::Bpchar(value) => value,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(name)),
                };
                let type_name = match eval_full(args[1], arena, params, row, hooks)? {
                    Datum::Text(value) | Datum::Bpchar(value) => value,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(name)),
                };
                let error = crate::sql::eval::input_error(input, type_name, arena, hooks)?;
                let fields = arena
                    .alloc_slice_with(4, |index| crate::sql::types::RecordField {
                        name: ["message", "detail", "hint", "sql_error_code"][index],
                        type_oid: crate::sql::types::oid::TEXT,
                        type_mod: -1,
                        value: Datum::Null,
                    })
                    .map_err(|_| arena_full())?;
                if let Some(error) = error {
                    fields[0].value = Datum::Text(error.message);
                    fields[1].value = error.detail.map_or(Datum::Null, Datum::Text);
                    fields[2].value = error.hint.map_or(Datum::Null, Datum::Text);
                    fields[3].value = Datum::Text(
                        arena
                            .alloc_str(error.sqlstate.as_str())
                            .map_err(|_| arena_full())?,
                    );
                }
                let values = arena
                    .alloc_slice_with(1, |_| Datum::Record(fields))
                    .map_err(|_| arena_full())?;
                return Ok(values);
            }
            if name.eq_ignore_ascii_case("jsonb_path_query")
                || name.eq_ignore_ascii_case("jsonb_path_query_tz")
            {
                if !(2..=4).contains(&args.len()) {
                    return Err(srf_signature_error(name));
                }
                let target = eval_full(args[0], arena, params, row, hooks)?;
                crate::sql::eval::funcs::json::check_json_family(name, &target)?;
                let path = eval_full(args[1], arena, params, row, hooks)?;
                let variables = if args.len() >= 3 {
                    Some(eval_full(args[2], arena, params, row, hooks)?)
                } else {
                    None
                };
                let silent = if args.len() == 4 {
                    Some(eval_full(args[3], arena, params, row, hooks)?)
                } else {
                    None
                };
                let Some(path_values) = crate::sql::eval::funcs::json::path_query_values(
                    target,
                    path,
                    variables,
                    silent,
                    name.ends_with("_tz"),
                    arena,
                )?
                else {
                    return Ok(&[]);
                };
                let values = arena
                    .alloc_slice_with(path_values.len(), |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                for (value, path_value) in values.iter_mut().zip(path_values) {
                    *value = Datum::Json {
                        text: crate::sql::eval::json_to_text_pub(path_value, arena)?,
                        jsonb: true,
                    };
                }
                return Ok(values);
            }
            if name.eq_ignore_ascii_case("json_populate_recordset")
                || name.eq_ignore_ascii_case("jsonb_populate_recordset")
            {
                let valid_arity = if name.eq_ignore_ascii_case("json_populate_recordset") {
                    matches!(args.len(), 2 | 3)
                } else {
                    args.len() == 2
                };
                if !valid_arity {
                    return Err(srf_signature_error(name));
                }
                let base = eval_full(args[0], arena, params, row, hooks)?;
                let source = eval_full(args[1], arena, params, row, hooks)?;
                if let Some(option) = args.get(2) {
                    crate::sql::eval::cast_to(
                        eval_full(option, arena, params, row, hooks)?,
                        ColType::Bool,
                        arena,
                    )?;
                }
                let source = match source {
                    Datum::Json { text, .. } | Datum::Text(text) => text,
                    Datum::Null => return Ok(&[]),
                    other => {
                        return Err(crate::sql::eval::function_argument_mismatch(name, &other));
                    }
                };
                let crate::sql::json::Json::Array(items) = crate::sql::json::parse(source, arena)?
                else {
                    return Err(sql_err!(
                        sqlstate::INVALID_PARAMETER_VALUE,
                        "cannot call populate_recordset on a non-array"
                    ));
                };
                let values = arena
                    .alloc_slice_with(items.len(), |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                for (value, item) in values.iter_mut().zip(items) {
                    *value = crate::sql::eval::funcs::json::populate_record_from_json(
                        args[0], base, *item, arena, row, hooks,
                    )?;
                }
                return Ok(values);
            }
            if name.eq_ignore_ascii_case("pg_partition_tree") {
                if args.len() != 1 || *variadic {
                    return Err(srf_signature_error(name));
                }
                let rows = partition_tree_rows(
                    eval_full(args[0], arena, params, row, hooks)?,
                    storage,
                    txid,
                    arena,
                )?;
                let values = arena
                    .alloc_slice_with(rows.len(), |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                for (value, row) in values.iter_mut().zip(rows) {
                    let fields = arena
                        .alloc_slice_with(4, |index| crate::sql::types::RecordField {
                            name: PARTITION_TREE_COLUMNS[index].0,
                            type_oid: PARTITION_TREE_COLUMNS[index].1.oid(),
                            type_mod: -1,
                            value: row[index],
                        })
                        .map_err(|_| arena_full())?;
                    *value = Datum::Record(fields);
                }
                return Ok(values);
            }
            if name.eq_ignore_ascii_case("pg_partition_ancestors") {
                if args.len() != 1 || *variadic {
                    return Err(srf_signature_error(name));
                }
                return partition_ancestor_values(
                    eval_full(args[0], arena, params, row, hooks)?,
                    storage,
                    txid,
                    arena,
                );
            }
            if name.eq_ignore_ascii_case("pg_snapshot_xip")
                || name.eq_ignore_ascii_case("txid_snapshot_xip")
            {
                if args.len() != 1 || *variadic {
                    return Err(srf_signature_error(name));
                }
                let legacy = name.eq_ignore_ascii_case("txid_snapshot_xip");
                let snapshot = match eval_full(args[0], arena, params, row, hooks)? {
                    Datum::Snapshot {
                        value,
                        legacy: actual,
                    } if actual == legacy => value,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(name)),
                };
                let values = arena
                    .alloc_slice_with(snapshot.xip().len(), |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                for (value, transaction_id) in values.iter_mut().zip(snapshot.xip()) {
                    *value = if legacy {
                        Datum::Int8(i64::try_from(transaction_id).map_err(|_| {
                            sql_err!(sqlstate::NUMERIC_OUT_OF_RANGE, "bigint out of range")
                        })?)
                    } else {
                        Datum::Xid8(transaction_id)
                    };
                }
                return Ok(values);
            }
            if name.eq_ignore_ascii_case("unnest")
                && args.len() == 1
                && crate::sql::eval::static_type_pub(args[0], row) == Some(ColType::TsVector)
            {
                let vector = match eval_full(args[0], arena, params, row, hooks)? {
                    Datum::TsVector(vector) => vector,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(name)),
                };
                let parsed = crate::sql::full_text::parse_vector(vector.as_str(), arena)?;
                let values = arena
                    .alloc_slice_with(parsed.lexeme_count(), |_| Datum::Null)
                    .map_err(|_| arena_full())?;
                for (index, value) in values.iter_mut().enumerate() {
                    let row = tsvector_unnest_values(&parsed, index, arena)?;
                    let fields = arena
                        .alloc_slice_with(3, |field| crate::sql::types::RecordField {
                            name: ["lexeme", "positions", "weights"][field],
                            type_oid: [
                                crate::sql::types::oid::TEXT,
                                crate::sql::types::ArrElem::Int2.array_oid(),
                                crate::sql::types::ArrElem::Text.array_oid(),
                            ][field],
                            type_mod: -1,
                            value: row[field],
                        })
                        .map_err(|_| arena_full())?;
                    *value = Datum::Record(fields);
                }
                return Ok(values);
            }
            // The text search parser functions have no per-row evaluation;
            // their FROM materialization yields the rows this call returns.
            if matches!(*name, "ts_token_type" | "ts_parse" | "ts_debug" | "ts_stat") {
                return builtin_table_function_values(
                    qualified.as_str(),
                    args,
                    *variadic,
                    *source_position,
                    storage,
                    txid,
                    arena,
                    params,
                    row,
                    hooks,
                );
            }
            if is_srf_name(written_name) {
                let catalog = super::storage_catalog(storage, arena, txid);
                return with_bound_srf_inputs(
                    &catalog,
                    expression,
                    arena,
                    params,
                    row,
                    hooks,
                    |bound, inputs| {
                        let count = srf_count(&catalog, bound, arena, inputs, row, hooks)?;
                        let values = arena
                            .alloc_slice_with(count, |_| Datum::Null)
                            .map_err(|_| arena_full())?;
                        for (offset, value) in values.iter_mut().enumerate() {
                            let indexed_hooks = EvalHooks {
                                srf_index: Some(offset + 1),
                                ..*hooks
                            };
                            *value = eval_full(bound, arena, inputs, row, &indexed_hooks)?;
                        }
                        Ok(&*values)
                    },
                );
            }
        }
        let Some((source, routine)) = selected else {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "function {}(...) does not exist",
                name
            ));
        };
        let rows = table_func_base_rows_outer(
            source,
            TableFunctionSite::Other,
            storage,
            txid,
            arena,
            params,
            row,
            Some(hooks),
            None,
            None,
        )?
        .encoded;
        let values = arena
            .alloc_slice_with(rows.len(), |_| Datum::Null)
            .map_err(|_| arena_full())?;
        if let Some(columns) = routine.record_result_columns() {
            for (value, encoded) in values.iter_mut().zip(rows) {
                let decoded = arena
                    .alloc_slice_with(columns.len(), |_| crate::sql::types::RecordField {
                        name: "",
                        type_oid: 0,
                        type_mod: -1,
                        value: Datum::Null,
                    })
                    .map_err(|_| arena_full())?;
                for (index, column) in columns.iter().enumerate() {
                    decoded[index] = crate::sql::types::RecordField {
                        name: arena
                            .alloc_str(column.name.as_str())
                            .map_err(|_| arena_full())?,
                        type_oid: storage
                            .routine_type_oid(column.ctype, column.user_type, txid)
                            .ok_or_else(|| {
                                sql_err!(
                                    sqlstate::INTERNAL_ERROR,
                                    "routine result type is absent from the catalog"
                                )
                            })?,
                        type_mod: -1,
                        value: crate::sql::exec::decode_projected_col_record(
                            encoded, index, arena,
                        )?,
                    };
                }
                *value = Datum::Record(&*decoded);
            }
        } else {
            for (value, encoded) in values.iter_mut().zip(rows) {
                *value = crate::sql::exec::decode_projected_col_record(encoded, 0, arena)?;
            }
        }
        Ok(values)
    }

    for item in items {
        let expression = match item {
            SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => expression,
            SelectItem::Wildcard(_) | SelectItem::TableWildcard(_) => continue,
        };
        visit(
            expression,
            storage,
            txid,
            arena,
            params,
            row,
            hooks,
            &mut materialized,
            &mut materialized_count,
            &mut max,
            &mut any,
        )?;
    }
    let values = arena
        .alloc_slice_copy(&materialized[..materialized_count])
        .map_err(|_| arena_full())?;
    let count = if any { max } else { 1 };
    Ok(ProjectSet {
        count,
        values,
        any,
        node: super::instrument::node(super::instrument::Role::ProjectSet),
    })
}

/// Bind one builtin set-returning call's inputs before counting or emitting rows.
/// Parameter values and their SQL types stay local to this call; row iteration
/// never replays an argument effect and keeps bounded inputs for large results.
pub(super) fn with_bound_srf_inputs<'a, R: ColumnLookup<'a>, T>(
    catalog: &super::StorageCatalog<'_, '_, '_, '_>,
    expression: &'a Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &R,
    hooks: &EvalHooks<'_, 'a>,
    run: impl FnOnce(&'a Expr<'a>, &'a [Datum<'a>]) -> Result<T, SqlError>,
) -> Result<T, SqlError> {
    super::input_progress::call(arena, || {
        let Expr::Call {
            name,
            args,
            argument_names,
            variadic,
            ..
        } = expression
        else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "set input binding requires a call"
            ));
        };
        if args.len() > crate::storage::MAX_ROUTINE_ARGUMENTS {
            return Err(sql_err!(
                sqlstate::TOO_MANY_ARGUMENTS,
                "set-returning call has too many arguments"
            ));
        }
        if !srf_arity(name).is_some_and(|arity| arity.accepts(args.len())) {
            return crate::sql::eval::undefined_function(name, args, row, hooks);
        }
        let mut input_oids =
            [crate::sql::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
        for (output, argument) in input_oids.iter_mut().zip(*args) {
            *output = crate::sql::eval::expression_type_identity(argument, row, hooks)?
                .routine_argument_oid();
        }
        let selected_oid = match catalog.storage.select_routine_call(
            name,
            argument_names,
            &input_oids[..args.len()],
            *variadic,
            catalog.txid,
            crate::storage::RoutineCallKind::Function,
        ) {
            crate::storage::RoutineCallSelection::Builtin { oid, schema }
                if builtin_set_routine_name(name).is_some()
                    && crate::sql::catalog::builtin_callable_schema(
                        name.rsplit('.').next().unwrap_or(name),
                    ) == Some(schema) =>
            {
                oid
            }
            crate::storage::RoutineCallSelection::Ambiguous => {
                return Err(crate::sql::exec::function_lookup_error(
                    name,
                    &input_oids[..args.len()],
                    argument_names,
                    crate::sql::exec::FunctionLookupFailure::Ambiguous,
                    &crate::sql::eval::RuntimeColumnTypes {
                        row,
                        catalog: hooks.catalog,
                    },
                ));
            }
            crate::storage::RoutineCallSelection::WrongKind { .. } => {
                return Err(crate::sql::exec::function_lookup_error(
                    name,
                    &input_oids[..args.len()],
                    argument_names,
                    crate::sql::exec::FunctionLookupFailure::IsProcedure,
                    &crate::sql::eval::RuntimeColumnTypes {
                        row,
                        catalog: hooks.catalog,
                    },
                ));
            }
            crate::storage::RoutineCallSelection::Stored(_) => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "stored set-returning routine reached builtin input binding"
                ));
            }
            _ => {
                return Err(crate::sql::exec::function_lookup_error(
                    name,
                    &input_oids[..args.len()],
                    argument_names,
                    crate::sql::exec::FunctionLookupFailure::Missing,
                    &crate::sql::eval::RuntimeColumnTypes {
                        row,
                        catalog: Some(catalog),
                    },
                ));
            }
        };
        let arguments = crate::sql::eval::bind_builtin_arguments(
            selected_oid,
            args,
            argument_names,
            *variadic,
            arena,
        )?;
        let mut types = [crate::sql::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
        for (output, argument) in types.iter_mut().zip(arguments) {
            *output = crate::sql::eval::expression_type_identity(argument, row, hooks)?
                .routine_argument_oid();
        }
        let values = arena
            .alloc_slice_with(arguments.len(), |_| Datum::Null)
            .map_err(|_| arena_full())?;
        let mut bound_arguments = crate::mem::arena::ArenaList::new(arena);
        for (index, argument) in arguments.iter().enumerate() {
            let value = {
                let _inputs = super::input_progress::enter();
                eval_full(argument, arena, params, row, hooks)?
            };
            let encoded = crate::sql::exec::encode_projected_pub(&[value], arena)?;
            values[index] = crate::sql::exec::decode_projected_col_record(encoded, 0, arena)?;
            let parameter: &'a Expr<'a> = arena
                .alloc(Expr::Param(index as u32 + 1))
                .map_err(|_| arena_full())?;
            bound_arguments.push(parameter).map_err(|_| arena_full())?;
        }
        let mut bound = *expression;
        let Expr::Call {
            name,
            args,
            argument_names,
            variadic: bound_variadic,
            ..
        } = &mut bound
        else {
            unreachable!()
        };
        *args = bound_arguments.as_slice();
        *argument_names = &[];
        let declaration = crate::sql::catalog::builtin_callable_by_oid(selected_oid)
            .expect("selected builtin declaration");
        *bound_variadic &= declaration.variadic_element.is_some();
        let qualified = crate::stack_format!(128, "{}.{}", declaration.schema, declaration.name);
        if qualified.is_truncated() {
            return Err(arena_full());
        }
        *name = arena
            .alloc_str(qualified.as_str())
            .map_err(|_| arena_full())?;
        let bound = arena.alloc(bound).map_err(|_| arena_full())?;
        crate::sql::exec::with_bound_parameter_types(&types[..arguments.len()], || {
            run(bound, values)
        })
    })
}

/// The values a builtin set function in a select list returns, produced by
/// its FROM-clause materialization: one value per row, a record when the
/// function has several output columns.
#[allow(clippy::too_many_arguments)]
fn builtin_table_function_values<'a, R: ColumnLookup<'a>>(
    qualified: &str,
    args: &'a [&'a Expr<'a>],
    variadic: bool,
    source_position: crate::sql::ast::SourcePosition,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &R,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<&'a [Datum<'a>], SqlError> {
    let (schema, table) = qualified
        .split_once('.')
        .expect("builtin set function names are schema-qualified");
    let source = arena
        .alloc(TableRef {
            schema: Some(arena.alloc_str(schema).map_err(|_| arena_full())?),
            table: arena.alloc_str(table).map_err(|_| arena_full())?,
            alias: None,
            subquery: None,
            func_args: Some(args),
            func_argument_names: &[],
            func_variadic: variadic,
            func_source_position: source_position,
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
        })
        .map_err(|_| arena_full())?;
    let definition = table_func_def_outer(source, storage, txid, arena, params, row)?;
    let columns = &definition.columns[..definition.n_columns];
    let rows = table_func_base_rows_outer(
        source,
        TableFunctionSite::Other,
        storage,
        txid,
        arena,
        params,
        row,
        Some(hooks),
        None,
        None,
    )?
    .encoded;
    let values = arena
        .alloc_slice_with(rows.len(), |_| Datum::Null)
        .map_err(|_| arena_full())?;
    for (value, encoded) in values.iter_mut().zip(rows) {
        if let [_] = columns {
            *value = crate::sql::exec::decode_projected_col_record(encoded, 0, arena)?;
            continue;
        }
        let fields = arena
            .alloc_slice_with(columns.len(), |_| crate::sql::types::RecordField {
                name: "",
                type_oid: 0,
                type_mod: -1,
                value: Datum::Null,
            })
            .map_err(|_| arena_full())?;
        for (index, (field, column)) in fields.iter_mut().zip(columns).enumerate() {
            *field = crate::sql::types::RecordField {
                name: arena
                    .alloc_str(column.name.as_str())
                    .map_err(|_| arena_full())?,
                type_oid: storage
                    .routine_type_oid(column.ctype, column.user_type, txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "set function result type is absent from the catalog"
                        )
                    })?,
                type_mod: column.type_mod,
                value: crate::sql::exec::decode_projected_col_record(encoded, index, arena)?,
            };
        }
        *value = Datum::Record(&*fields);
    }
    Ok(values)
}

/// Whether a builtin set function yields its rows through `srf_count` plus
/// evaluation at each `srf_index`, so a spilled `LATERAL` item can stream it
/// row by row. The rest have dedicated table-function materialization.
pub(super) fn streams_indexed_rows(qualified: &str) -> bool {
    let Some(name) = builtin_set_routine_name(qualified) else {
        return false;
    };
    is_json_each_name(name)
        || regex_srf_name(name).is_some()
        || matches!(
            name,
            "unnest"
                | "_pg_expandarray"
                | "generate_series"
                | "generate_subscripts"
                | "string_to_table"
                | "jsonb_path_query"
                | "jsonb_path_query_tz"
                | "jsonb_object_keys"
                | "json_object_keys"
                | "jsonb_array_elements"
                | "json_array_elements"
                | "jsonb_array_elements_text"
                | "json_array_elements_text"
                | "json_populate_recordset"
                | "jsonb_populate_recordset"
                | "aclexplode"
                | "pg_listening_channels"
                | "pg_available_extensions"
                | "pg_available_extension_versions"
        )
}

/// Number of output rows a set-returning call yields for the current source row.
pub(super) fn srf_count<'a, R: ColumnLookup<'a>>(
    catalog: &super::StorageCatalog<'_, '_, '_, '_>,
    call: &'a Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &R,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<usize, SqlError> {
    let Expr::Call {
        name,
        args,
        argument_names,
        ..
    } = call
    else {
        return Ok(1);
    };
    let Some(regex_name) = regex_srf_name(name) else {
        return srf_count_positional(catalog, name, args, arena, params, row, hooks);
    };
    let mut reordered = [&Expr::Null; 3];
    let args = if argument_names.iter().any(Option::is_some) {
        let parameters: &[&str] = match args.len() {
            2 => &["string", "pattern"],
            3 => &["string", "pattern", "flags"],
            _ => return Err(srf_signature_error(regex_name)),
        };
        crate::sql::eval::reorder_required_arguments(
            regex_name,
            args,
            argument_names,
            parameters,
            &mut reordered[..args.len()],
        )?;
        &reordered[..args.len()]
    } else {
        args
    };
    srf_count_positional(catalog, regex_name, args, arena, params, row, hooks)
}

fn srf_count_positional<'a, R: ColumnLookup<'a>>(
    catalog: &super::StorageCatalog<'_, '_, '_, '_>,
    name: &str,
    args: &[&'a Expr<'a>],
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &R,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<usize, SqlError> {
    let Some(name) = builtin_set_routine_name(name) else {
        return crate::sql::eval::undefined_function(name, args, row, hooks);
    };
    if is_event_trigger_introspection(name) {
        require_no_arguments(name, args)?;
        return if name.eq_ignore_ascii_case("pg_event_trigger_ddl_commands") {
            crate::sql::event_trigger::with_ddl_commands(|rows| {
                rows.iter()
                    .try_fold(0, |count, command| -> Result<usize, SqlError> {
                        Ok(count
                            + usize::from(command.object(catalog.storage, catalog.txid)?.is_some()))
                    })
            })?
        } else {
            crate::sql::event_trigger::with_dropped_objects(|rows| rows.len())
        };
    }
    if name.eq_ignore_ascii_case("pg_cursor") {
        require_no_arguments(name, args)?;
        return crate::sql::cursor::with_active(|pool| {
            Ok(pool.map_or(0, crate::sql::cursor::CursorPool::len))
        });
    }
    if name.eq_ignore_ascii_case("pg_listening_channels") {
        require_no_arguments(name, args)?;
        return Ok(hooks
            .catalog
            .map_or(0, crate::sql::eval::CatalogAccess::listening_channel_count));
    }
    if let Some(versions) = available_extensions_function(name) {
        require_no_arguments(name, args)?;
        let Some(catalog) = hooks.catalog else {
            return Ok(0);
        };
        return Ok(catalog.available_extension_rows(versions, arena)?.len());
    }
    let as_i64 = |d: &Datum| -> Option<i64> {
        match d {
            Datum::Int4(v) => Some(*v as i64),
            Datum::Int8(v) => Some(*v),
            _ => None,
        }
    };
    if name.eq_ignore_ascii_case("generate_series") {
        if !(2..=3).contains(&args.len()) {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "generate_series(...) argument count"
            ));
        }
        let start = crate::sql::eval::text_view(eval_full(args[0], arena, params, row, hooks)?);
        let stop = crate::sql::eval::text_view(eval_full(args[1], arena, params, row, hooks)?);
        let step = if args.len() == 3 {
            crate::sql::eval::text_view(eval_full(args[2], arena, params, row, hooks)?)
        } else {
            Datum::Int4(1)
        };
        if start.is_null() || stop.is_null() || step.is_null() {
            return Ok(0);
        }
        if let (Some(s), Some(e), Some(st)) = (as_i64(&start), as_i64(&stop), as_i64(&step)) {
            if st == 0 {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "step size cannot equal zero"
                ));
            }
            let n = if st > 0 {
                if e < s { 0 } else { (e - s) / st + 1 }
            } else if e > s {
                0
            } else {
                (s - e) / (-st) + 1
            };
            return Ok(n as usize);
        }
        if let Some((base, kind)) = crate::sql::eval::timestamp_series_start(&start)? {
            if args.len() != 3 {
                return Err(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "generate_series over timestamps requires a step"
                ));
            }
            // Temporal series: date/timestamp[tz] bounds with an interval
            // step. Coerce bare strings according to the chosen overload.
            let stop = crate::sql::eval::cast_to(stop, kind.coltype(), arena)?;
            let step = crate::sql::eval::cast_to(step, ColType::Interval, arena)?;
            let (Some((stop_micros, _)), Datum::Interval(step_iv)) =
                (crate::sql::eval::timestamp_series_start(&stop)?, step)
            else {
                return Ok(0);
            };
            crate::sql::eval::timestamp_series_count(base, stop_micros, step_iv)
        } else {
            let start = crate::sql::eval::cast_to(start, ColType::Numeric, arena)?;
            let stop = crate::sql::eval::cast_to(stop, ColType::Numeric, arena)?;
            let step = crate::sql::eval::cast_to(step, ColType::Numeric, arena)?;
            let (Datum::Numeric(start), Datum::Numeric(stop), Datum::Numeric(step)) =
                (start, stop, step)
            else {
                return Ok(0);
            };
            crate::sql::eval::numeric_series_count(start, stop, step, arena)
        }
    } else if name.eq_ignore_ascii_case("aclexplode") {
        if args.len() != 1 {
            return Err(srf_signature_error(name));
        }
        match eval_full(args[0], arena, params, row, hooks)? {
            Datum::Array {
                element: crate::sql::types::ArrElem::AclItem,
                raw,
            } => crate::sql::acl::explode_count(raw),
            Datum::Null => Ok(0),
            _ => Err(srf_signature_error(name)),
        }
    } else if name.eq_ignore_ascii_case("pg_options_to_table") {
        if args.len() != 1 {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "pg_options_to_table(...) argument count"
            ));
        }
        match eval_full(args[0], arena, params, row, hooks)? {
            Datum::Array {
                element: crate::sql::types::ArrElem::Text,
                raw,
            } => Ok(crate::sql::array::len(raw)),
            Datum::Null => Ok(0),
            _ => Err(srf_signature_error(name)),
        }
    } else if name.eq_ignore_ascii_case("pg_get_sequence_data") {
        if args.len() != 1 {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "pg_get_sequence_data(...) argument count"
            ));
        }
        let Some(oid) =
            crate::sql::eval::sequence_data_oid(eval_full(args[0], arena, params, row, hooks)?)?
        else {
            return Ok(0);
        };
        Ok(usize::from(
            hooks
                .catalog
                .and_then(|catalog| catalog.sequence_state_by_oid(oid))
                .is_some(),
        ))
    } else if name.eq_ignore_ascii_case("pg_input_error_info") {
        if args.len() != 2 {
            return Err(srf_signature_error(name));
        }
        let input = eval_full(args[0], arena, params, row, hooks)?;
        let type_name = eval_full(args[1], arena, params, row, hooks)?;
        match (input, type_name) {
            (Datum::Null, _) | (_, Datum::Null) => Ok(0),
            (Datum::Text(_) | Datum::Bpchar(_), Datum::Text(_) | Datum::Bpchar(_)) => Ok(1),
            _ => Err(srf_signature_error(name)),
        }
    } else if name.eq_ignore_ascii_case("regexp_matches") {
        // Number of matches: 0/1 without the `g` flag, else all non-overlapping.
        if !(2..=3).contains(&args.len()) {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "regexp_matches(...) argument count"
            ));
        }
        let string = crate::sql::eval::text_view(eval_full(args[0], arena, params, row, hooks)?);
        let pattern = crate::sql::eval::text_view(eval_full(args[1], arena, params, row, hooks)?);
        let (string, pattern) = match (string, pattern) {
            (Datum::Text(string), Datum::Text(pattern)) => (string, pattern),
            (Datum::Null, _) | (_, Datum::Null) => return Ok(0),
            _ => return Err(srf_signature_error(name)),
        };
        let flags = if args.len() == 3 {
            match crate::sql::eval::text_view(eval_full(args[2], arena, params, row, hooks)?) {
                Datum::Text(f) => f,
                Datum::Null => return Ok(0),
                _ => return Err(srf_signature_error(name)),
            }
        } else {
            ""
        };
        let parsed = crate::sql::eval::regexp_options(flags)?;
        let mut spans = [(-1i64, -1i64); crate::sql::regex::MAX_GROUPS];
        let mut from = 0usize;
        let mut n = 0usize;
        while let Some(((mstart, mend), _)) = crate::sql::regex::find_captures_with_options(
            pattern,
            string,
            from,
            parsed.options,
            &mut spans,
        )? {
            n += 1;
            if !parsed.global {
                break;
            }
            let Some(next) = crate::sql::regex::next_match_from(string, mstart, mend) else {
                break;
            };
            from = next;
        }
        Ok(n)
    } else if name.eq_ignore_ascii_case("jsonb_path_query")
        || name.eq_ignore_ascii_case("jsonb_path_query_tz")
    {
        if !(2..=4).contains(&args.len()) {
            return Err(srf_signature_error(name));
        }
        let target = eval_full(args[0], arena, params, row, hooks)?;
        let path = eval_full(args[1], arena, params, row, hooks)?;
        let variables = if args.len() >= 3 {
            Some(eval_full(args[2], arena, params, row, hooks)?)
        } else {
            None
        };
        let silent = if args.len() == 4 {
            Some(eval_full(args[3], arena, params, row, hooks)?)
        } else {
            None
        };
        Ok(crate::sql::eval::funcs::json::path_query_values(
            target,
            path,
            variables,
            silent,
            name.ends_with("_tz"),
            arena,
        )?
        .map_or(0, <[_]>::len))
    } else if name.eq_ignore_ascii_case("json_populate_recordset")
        || name.eq_ignore_ascii_case("jsonb_populate_recordset")
    {
        let valid_arity = if name.eq_ignore_ascii_case("json_populate_recordset") {
            matches!(args.len(), 2 | 3)
        } else {
            args.len() == 2
        };
        if !valid_arity {
            return Err(srf_signature_error(name));
        }
        if let Some(option) = args.get(2) {
            crate::sql::eval::cast_to(
                eval_full(option, arena, params, row, hooks)?,
                ColType::Bool,
                arena,
            )?;
        }
        let source = match eval_full(args[1], arena, params, row, hooks)? {
            Datum::Json { text, .. } | Datum::Text(text) => text,
            Datum::Null => return Ok(0),
            other => {
                return Err(crate::sql::eval::function_argument_mismatch(name, &other));
            }
        };
        match crate::sql::json::parse(source, arena)? {
            crate::sql::json::Json::Array(items) => Ok(items.len()),
            _ => Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "cannot call populate_recordset on a non-array"
            )),
        }
    } else if name.eq_ignore_ascii_case("jsonb_object_keys")
        || name.eq_ignore_ascii_case("json_object_keys")
    {
        if args.len() != 1 {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "{}(...) argument count",
                name
            ));
        }
        let document = eval_full(args[0], arena, params, row, hooks)?;
        crate::sql::eval::funcs::json::check_json_family(name, &document)?;
        let text = match crate::sql::eval::text_view(document) {
            Datum::Json { text, .. } => text,
            Datum::Text(s) => s,
            Datum::Null => return Ok(0),
            _ => {
                return Err(crate::sql::json::object_keys_error(
                    name,
                    crate::sql::json::Kind::Scalar,
                ));
            }
        };
        let kind = crate::sql::json::container_kind(text)?;
        if kind != crate::sql::json::Kind::Object {
            return Err(crate::sql::json::object_keys_error(name, kind));
        }
        if name.eq_ignore_ascii_case("jsonb_object_keys") {
            return match crate::sql::json::parse(text, arena)? {
                crate::sql::json::Json::Object(members) => Ok(members.len()),
                _ => Err(crate::sql::json::object_keys_error(name, kind)),
            };
        }
        Ok(crate::sql::json::object_members_source(text, arena)?.len())
    } else if name.eq_ignore_ascii_case("jsonb_array_elements")
        || name.eq_ignore_ascii_case("json_array_elements")
        || name.eq_ignore_ascii_case("jsonb_array_elements_text")
        || name.eq_ignore_ascii_case("json_array_elements_text")
    {
        if args.len() != 1 {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "{}(...) argument count",
                name
            ));
        }
        let jsonb = name.eq_ignore_ascii_case("jsonb_array_elements")
            || name.eq_ignore_ascii_case("jsonb_array_elements_text");
        let document = eval_full(args[0], arena, params, row, hooks)?;
        crate::sql::eval::funcs::json::check_json_family(name, &document)?;
        let text = match crate::sql::eval::text_view(document) {
            Datum::Json { text, .. } => text,
            Datum::Text(s) => s,
            Datum::Null => return Ok(0),
            _ => {
                return Err(crate::sql::json::array_elements_error(
                    name,
                    jsonb,
                    crate::sql::json::Kind::Scalar,
                ));
            }
        };
        let kind = crate::sql::json::container_kind(text)?;
        if kind != crate::sql::json::Kind::Array {
            return Err(crate::sql::json::array_elements_error(name, jsonb, kind));
        }
        if jsonb {
            return match crate::sql::json::parse(text, arena)? {
                crate::sql::json::Json::Array(items) => Ok(items.len()),
                _ => Err(crate::sql::json::array_elements_error(name, jsonb, kind)),
            };
        }
        Ok(crate::sql::json::array_elements_source(text, false, arena)?.len())
    } else if is_json_each_name(name) {
        if args.len() != 1 {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "{}(...) argument count",
                name
            ));
        }
        let jsonb =
            name.eq_ignore_ascii_case("jsonb_each") || name.eq_ignore_ascii_case("jsonb_each_text");
        let document = eval_full(args[0], arena, params, row, hooks)?;
        crate::sql::eval::funcs::json::check_json_family(name, &document)?;
        let text = match crate::sql::eval::text_view(document) {
            Datum::Json { text, .. } => text,
            Datum::Text(s) => s,
            Datum::Null => return Ok(0),
            _ => {
                return Err(crate::sql::json::each_error(
                    name,
                    jsonb,
                    crate::sql::json::Kind::Scalar,
                ));
            }
        };
        Ok(crate::sql::eval::json_each_pairs(name, text, arena)?.len())
    } else if name.eq_ignore_ascii_case("regexp_split_to_table") {
        if !(2..=3).contains(&args.len()) {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "regexp_split_to_table(...) argument count"
            ));
        }
        let (src, pat) = match (
            crate::sql::eval::text_view(eval_full(args[0], arena, params, row, hooks)?),
            crate::sql::eval::text_view(eval_full(args[1], arena, params, row, hooks)?),
        ) {
            (Datum::Text(s), Datum::Text(p)) => (s, p),
            (Datum::Null, _) | (_, Datum::Null) => return Ok(0),
            _ => return Err(srf_signature_error(name)),
        };
        let parsed = if args.len() == 3 {
            match crate::sql::eval::text_view(eval_full(args[2], arena, params, row, hooks)?) {
                Datum::Text(f) => crate::sql::eval::regexp_options(f)?,
                Datum::Null => return Ok(0),
                _ => return Err(srf_signature_error(name)),
            }
        } else {
            crate::sql::eval::regexp_options("")?
        };
        if parsed.global {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "regexp_split_to_table() does not support the \"global\" option"
            ));
        }
        crate::sql::eval::regex_split_count_pub(src, pat, parsed.options)
    } else if name.eq_ignore_ascii_case("string_to_table") {
        if !(2..=3).contains(&args.len()) {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "string_to_table(...) argument count"
            ));
        }
        let (src, delimiter) = match (
            crate::sql::eval::text_view(eval_full(args[0], arena, params, row, hooks)?),
            crate::sql::eval::text_view(eval_full(args[1], arena, params, row, hooks)?),
        ) {
            (Datum::Text(s), Datum::Text(d)) => (s, Some(d)),
            // A NULL delimiter splits into characters; a NULL input yields nothing.
            (Datum::Text(s), Datum::Null) => (s, None),
            (Datum::Null, _) => return Ok(0),
            _ => return Err(srf_signature_error(name)),
        };
        crate::sql::eval::count_split_pieces(src, delimiter)
    } else if name.eq_ignore_ascii_case("generate_subscripts") {
        if !(2..=3).contains(&args.len()) {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "generate_subscripts(...) argument count"
            ));
        }
        let input =
            match crate::sql::eval::text_view(eval_full(args[0], arena, params, row, hooks)?) {
                Datum::Null => return Ok(0),
                value => crate::sql::array::Input::from_datum(value)
                    .ok_or_else(|| srf_signature_error(name))?,
            };
        let dim = match crate::sql::eval::text_view(eval_full(args[1], arena, params, row, hooks)?)
        {
            Datum::Int4(v) => v as i64,
            Datum::Int8(v) => v,
            Datum::Null => return Ok(0),
            _ => return Err(srf_signature_error(name)),
        };
        if args.len() == 3 {
            match eval_full(args[2], arena, params, row, hooks)? {
                Datum::Bool(_) => {}
                Datum::Null => return Ok(0),
                _ => return Err(srf_signature_error(name)),
            }
        }
        let dimension = usize::try_from(dim).ok().and_then(|dim| dim.checked_sub(1));
        Ok(match dimension {
            Some(dimension) => input.bounds(dimension)?.map_or(0, |(length, _, _)| length),
            None => 0,
        })
    } else if name.eq_ignore_ascii_case("unnest") || name.eq_ignore_ascii_case("_pg_expandarray") {
        if args.len() != 1 {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "{}(...) argument count",
                name
            ));
        }
        match crate::sql::eval::text_view(eval_full(args[0], arena, params, row, hooks)?) {
            Datum::Array { raw, .. } => Ok(crate::sql::array::len(raw)),
            Datum::Multirange { text, .. } => crate::sql::range::component_count(text),
            Datum::Int2Vector { raw, .. } => Ok(raw.len() / 2),
            Datum::OidVector { raw, .. } => Ok(raw.len() / 4),
            Datum::Null => Ok(0),
            _ => Err(srf_signature_error(name)),
        }
    } else {
        unreachable!("accepted set-returning routine has an explicit cardinality branch")
    }
}

pub(super) fn preserve_projection_type_identities(
    items: &[SelectItem<'_>],
    scope: Option<&QueryScope<'_>>,
    resolver: &dyn crate::sql::exec::ColTypeResolver,
    descriptors: &[ColDesc<'_>],
    type_oids: &mut [i32],
) -> Result<(), SqlError> {
    let shape_error = || {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "projection type identities do not match its described columns"
        )
    };
    let type_oids = type_oids
        .get_mut(..descriptors.len())
        .ok_or_else(shape_error)?;
    for (output, description) in type_oids.iter_mut().zip(descriptors) {
        *output = description.type_oid;
    }
    let column_oid = |scope: &QueryScope<'_>, entry| -> Result<i32, SqlError> {
        match entry {
            super::ResolvedColumn::Table(table, column) => resolver
                .column_meta(
                    Some(scope.column_reference_name(table, column).0),
                    scope.column_reference_name(table, column).1,
                )
                .map(|metadata| metadata.type_oid)
                .ok_or_else(shape_error),
            super::ResolvedColumn::Merged(_) | super::ResolvedColumn::TableOid(_) => {
                Ok(scope.output_type(entry).oid())
            }
        }
    };
    let mut output = 0usize;
    for item in items {
        match item {
            SelectItem::Wildcard(_) => {
                let scope = scope.ok_or_else(shape_error)?;
                for index in 0..scope.star_columns() {
                    *type_oids.get_mut(output).ok_or_else(shape_error)? =
                        column_oid(scope, scope.star_entry(index))?;
                    output += 1;
                }
            }
            SelectItem::TableWildcard(name) => {
                let scope = scope.ok_or_else(shape_error)?;
                for index in 0..scope.qualified_star_columns(name)? {
                    *type_oids.get_mut(output).ok_or_else(shape_error)? =
                        column_oid(scope, scope.qualified_star_entry(name, index)?)?;
                    output += 1;
                }
            }
            SelectItem::RecordStar(base) => {
                let mut overflow = false;
                crate::sql::exec::record_shape_metadata(base, resolver, |_, metadata| {
                    if let Some(type_oid) = type_oids.get_mut(output) {
                        if metadata.type_oid != crate::sql::types::oid::UNKNOWN {
                            *type_oid = metadata.type_oid;
                        }
                    } else {
                        overflow = true;
                    }
                    output += 1;
                })?
                .ok_or_else(shape_error)?;
                if overflow {
                    return Err(shape_error());
                }
            }
            SelectItem::Expr { expression, .. } => {
                let semantic = crate::sql::exec::infer_routine_argument_oid(expression, resolver)?;
                let type_oid = type_oids.get_mut(output).ok_or_else(shape_error)?;
                if semantic != crate::sql::types::oid::UNKNOWN {
                    *type_oid = semantic;
                }
                output += 1;
            }
        }
    }
    if output != descriptors.len() {
        return Err(shape_error());
    }
    Ok(())
}

/// A record column of a set operation has the field shape of its leftmost
/// query's expression, as PostgreSQL resolves `(u.tail).f1` through the
/// first query's target list.
fn register_set_record_shapes<'a>(
    storage: &Storage,
    tree: &SetTree<'_>,
    txid: u32,
    arena: &'a Arena,
    descriptors: &mut [ColDesc<'a>],
) -> Result<(), SqlError> {
    let mut leaf = tree;
    while let SetTree::Op { left, .. } = leaf {
        leaf = left;
    }
    let SetTree::Select(leaf) = leaf else {
        unreachable!("set tree leaf");
    };
    if leaf.set_body.is_some()
        || !descriptors
            .iter()
            .any(|column| column.type_oid == crate::sql::types::oid::RECORD)
    {
        return Ok(());
    }
    let scope = leaf
        .from
        .as_ref()
        .map(|from| QueryScope::resolve_schema(storage, from, txid, arena, None))
        .transpose()?;
    let scoped = scope.as_ref().map(|scope| super::CatalogScopeCols {
        scope,
        outer: None,
        storage,
        txid,
        arena,
    });
    let fromless = crate::sql::exec::CatalogCols {
        remote_ctid: false,
        definition: None,
        alias: None,
        output_aliases: &[],
        storage,
        txid,
        arena,
    };
    let columns: &dyn crate::sql::exec::ColTypeResolver = match scoped.as_ref() {
        Some(columns) => columns,
        None => &fromless,
    };
    let mut slot = 0usize;
    for item in leaf.items {
        match item {
            SelectItem::Wildcard(_) => slot += scope.as_ref().map_or(0, QueryScope::star_columns),
            SelectItem::TableWildcard(name) => {
                if let Some(scope) = scope.as_ref() {
                    slot += scope.qualified_star_columns(name)?;
                }
            }
            SelectItem::RecordStar(base) => {
                slot += record_star_width(base, scope.as_ref(), None, storage, txid, arena)?;
            }
            SelectItem::Expr { expression, .. } => {
                if let Some(column) = descriptors.get_mut(slot)
                    && column.type_oid == crate::sql::types::oid::RECORD
                    && let Some(handle) =
                        crate::sql::exec::register_shape_for(expression, columns, arena)?
                {
                    column.type_mod = handle;
                }
                slot += 1;
            }
        }
    }
    Ok(())
}

/// Describes a derived table without retaining a maximum-width arena image.
/// `outer` resolves the names the derived table may read from outside
/// itself: the enclosing queries, and for a `LATERAL` item first the FROM
/// items before it.
pub(crate) fn describe_derived_definition<'a>(
    storage: &Storage,
    sub: &Select<'_>,
    exposed: &str,
    col_alias: Option<&[&str]>,
    txid: u32,
    arena: &'a Arena,
    outer: Option<&dyn ColumnLookup<'_>>,
) -> Result<RelationDefinition<'a>, SqlError> {
    let outer_types = outer.map(super::scope::OuterColumnTypes);
    let sub = if sub.with.is_empty() {
        sub
    } else {
        // Its local WITH names must be bound before resolving this table's
        // columns, including during procedural input/dependency analysis. A
        // recursive query, or one with a column list, is described with the
        // names the derived table reads around it.
        super::cte::expand_ctes_in(
            sub,
            storage,
            txid,
            outer_types
                .as_ref()
                .map(|types| types as &dyn ColumnLookup<'_>),
            arena,
        )?
    };
    let outer_columns = outer;
    let mut descriptors = [ColDesc::new("", 0, 0); MAX_PROJ];
    let mut type_oids = [0_i32; MAX_PROJ];
    let n_cols = match sub.set_body {
        Some(tree) => {
            let n = describe_set_body(
                storage,
                tree,
                txid,
                &mut descriptors,
                arena,
                Some(&mut type_oids),
                crate::sql::exec::DescriptionTarget::Sql,
                outer_types
                    .as_ref()
                    .map(|types| types as &dyn ColumnLookup<'_>),
            )?;
            register_set_record_shapes(storage, tree, txid, arena, &mut descriptors[..n])?;
            n
        }
        None => match &sub.from {
            // A FROM-less body may still read the enclosing queries
            // (`LATERAL (SELECT t.a * 2)` sees the enclosing `t`).
            from if from.is_some() || outer.is_some() => {
                let ss = match from {
                    Some(f) => QueryScope::resolve_schema(storage, f, txid, arena, outer_columns)?,
                    None => QueryScope::singleton(storage, txid, arena)?,
                };
                let n = describe_scope_items(
                    sub.items,
                    &ss,
                    outer,
                    storage,
                    txid,
                    arena,
                    &mut descriptors,
                    crate::sql::exec::DescriptionTarget::Sql,
                )?;
                // A bare scalar/array subquery item (possibly correlated) has
                // no static type from the scope and describes as text; infer
                // its real type from the inner select's projection so the
                // derived-table column is typed correctly.
                let mut slot = 0usize;
                for item in sub.items {
                    match item {
                        SelectItem::Wildcard(_) => slot += ss.star_columns(),
                        SelectItem::TableWildcard(q) => {
                            slot += ss.qualified_star_columns(q)?;
                        }
                        SelectItem::RecordStar(base) => {
                            slot +=
                                record_star_width(base, Some(&ss), outer, storage, txid, arena)?;
                        }
                        SelectItem::Expr { expression, .. } => {
                            // A record-valued item registers its field shape;
                            // the column's type_mod carries the handle so
                            // later field access is typed statically.
                            if slot < n
                                && descriptors[slot].type_oid == crate::sql::types::oid::RECORD
                                && let Some(handle) = crate::sql::exec::register_shape_for(
                                    expression,
                                    &super::CatalogScopeCols {
                                        scope: &ss,
                                        outer,
                                        storage,
                                        txid,
                                        arena,
                                    },
                                    arena,
                                )?
                            {
                                descriptors[slot].type_mod = handle;
                            }
                            if slot < n
                                && descriptors[slot].type_oid == crate::sql::types::oid::TEXT
                                && let Expr::Subquery(inner_sub) = &**expression
                                && let Some(SelectItem::Expr {
                                    expression: inner, ..
                                }) = inner_sub.items.first()
                            {
                                let inner_scope = inner_sub.from.as_ref().and_then(|inf| {
                                    QueryScope::resolve_schema(storage, inf, txid, arena, None).ok()
                                });
                                let witness = subquery_witness(
                                    storage,
                                    txid,
                                    inner,
                                    inner_scope.as_ref().or(Some(&ss)),
                                    arena,
                                )?;
                                if !witness.is_null() {
                                    descriptors[slot] = ColDesc::new(
                                        descriptors[slot].name,
                                        witness.type_oid(),
                                        -1,
                                    );
                                }
                            }
                            slot += 1;
                        }
                    }
                }
                // Collation conflicts in the projection fail here; the
                // descriptors already carry each column's collation.
                for item in sub.items {
                    match item {
                        SelectItem::TableWildcard(name) => {
                            for index in 0..ss.qualified_star_columns(name)? {
                                ss.qualified_star_entry(name, index)?;
                            }
                        }
                        SelectItem::Expr { expression, .. } => {
                            ss.enclosed_expression_collation(storage, arena, expression, outer)?;
                        }
                        SelectItem::Wildcard(_) | SelectItem::RecordStar(_) => {}
                    }
                }
                preserve_projection_type_identities(
                    sub.items,
                    Some(&ss),
                    &super::CatalogScopeCols {
                        scope: &ss,
                        outer,
                        storage,
                        txid,
                        arena,
                    },
                    &descriptors[..n],
                    &mut type_oids[..n],
                )?;
                n
            }
            _ => {
                let n = super::describe_catalog_items(
                    sub.items,
                    None,
                    storage,
                    txid,
                    arena,
                    &mut descriptors,
                    crate::sql::exec::DescriptionTarget::Sql,
                )?;
                let mut slot = 0usize;
                for item in sub.items {
                    if let SelectItem::Expr { expression, .. } = item {
                        if slot < n
                            && descriptors[slot].type_oid == crate::sql::types::oid::RECORD
                            && let Some(handle) = crate::sql::exec::register_shape_for(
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
                                arena,
                            )?
                        {
                            descriptors[slot].type_mod = handle;
                        }
                        slot += 1;
                    }
                }
                preserve_projection_type_identities(
                    sub.items,
                    None,
                    &crate::sql::exec::CatalogCols {
                        remote_ctid: false,
                        definition: None,
                        alias: None,
                        output_aliases: &[],
                        storage,
                        txid,
                        arena,
                    },
                    &descriptors[..n],
                    &mut type_oids[..n],
                )?;
                n
            }
        },
    };
    finish_derived_definition(
        storage,
        exposed,
        col_alias,
        txid,
        arena,
        &mut descriptors[..n_cols],
        &type_oids[..n_cols],
    )
}

fn finish_derived_definition<'a, 'd>(
    storage: &Storage,
    exposed: &str,
    col_alias: Option<&[&'d str]>,
    txid: u32,
    arena: &'a Arena,
    descriptors: &mut [ColDesc<'d>],
    type_oids: &[i32],
) -> Result<RelationDefinition<'a>, SqlError> {
    let n_cols = descriptors.len();
    if n_cols > MAX_COLUMNS {
        return Err(sql_err!(
            sqlstate::TOO_MANY_COLUMNS,
            "derived table \"{}\" has too many columns",
            exposed
        ));
    }
    // A column-alias list renames the output columns; PostgreSQL requires it to
    // supply no more names than the derived table has columns.
    if let Some(aliases) = col_alias {
        if aliases.len() > n_cols {
            return Err(super::scope::derived_alias_mismatch(
                exposed, n_cols, aliases,
            ));
        }
        for (i, alias) in aliases.iter().enumerate() {
            descriptors[i].name = alias;
        }
    }
    let blank = ColumnMeta {
        name: SqlName::parse("").expect("empty name is valid"),
        ctype: ColType::Bool,
        type_mod: -1,
        collation: crate::sql::ast::Collation::None,
        storage: crate::sql::ast::ColumnStorage::Plain,
        compression: crate::sql::ast::ColumnCompression::Default,
        not_null: crate::storage::NotNullOrigin::Nullable,
        not_null_inheritable: true,
        not_null_validated: true,
        unique: false,
        primary: false,
        auto_increment: false,
        default: crate::storage::ColumnDefault::NONE,
        is_identity: false,
        identity_always: false,
        user_type: None,
        statistics_target: -1,
        statistics_options: crate::sql::ast::ColumnStatisticsOptions::DEFAULT,
        local: true,
    };
    let mut columns = [blank; MAX_COLUMNS];
    for i in 0..n_cols {
        let (ctype, user_type) = crate::sql::exec::catalog_column_type(storage, txid, type_oids[i])
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "derived table column \"{}\" type (oid {}) is not supported",
                    descriptors[i].name,
                    type_oids[i]
                )
            })?;
        columns[i] = ColumnMeta {
            name: SqlName::parse(descriptors[i].name)?,
            ctype,
            type_mod: descriptors[i].type_mod,
            collation: if ctype.is_collatable() {
                match descriptors[i].collation {
                    crate::sql::ast::Collation::None => crate::sql::ast::Collation::Default,
                    collation => collation,
                }
            } else {
                crate::sql::ast::Collation::None
            },
            user_type,
            ..blank
        };
    }
    super::scope::retain_query_definition(
        RelationDefinition {
            schema: SqlName::EMPTY,
            name: SqlName::parse(exposed)?,
            columns: &columns[..n_cols],
            n_columns: n_cols,
        },
        arena,
    )
}

/// Describes the actual columns of a supported table function
/// (`FROM func(args) alias`). The output column is named after the alias (or the
/// function name), so a bare reference to the alias resolves to the value.
pub(super) fn table_func_def<'a>(
    tref: &'a TableRef<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
) -> Result<RelationDefinition<'a>, SqlError> {
    table_func_def_outer(
        tref,
        storage,
        txid,
        arena,
        params,
        &crate::sql::eval::NoColumns,
    )
}

fn table_function_column(
    name: SqlName,
    ctype: ColType,
    user_type: Option<crate::storage::UserTypeName>,
    type_mod: i32,
    collation: crate::sql::ast::Collation,
) -> ColumnMeta {
    ColumnMeta {
        name,
        ctype,
        user_type,
        type_mod,
        collation: if ctype.is_collatable() {
            match collation {
                crate::sql::ast::Collation::None => crate::sql::ast::Collation::Default,
                resolved => resolved,
            }
        } else {
            crate::sql::ast::Collation::None
        },
        ..ColumnMeta::EMPTY
    }
}

fn json_table_append_columns(
    specifications: &[&Expr<'_>],
    storage: &Storage,
    txid: u32,
    output: &mut [ColumnMeta; MAX_COLUMNS],
    count: &mut usize,
) -> Result<(), SqlError> {
    for specification in specifications {
        let Expr::Call { name, args, .. } = specification else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid JSON_TABLE column specification"
            ));
        };
        if *name == "__json_table_nested" {
            let Some(Expr::Call {
                name: "__json_table_columns",
                args: children,
                ..
            }) = args.get(2).copied()
            else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "invalid JSON_TABLE nested column specification"
                ));
            };
            json_table_append_columns(children, storage, txid, output, count)?;
            continue;
        }
        let Some(Expr::Str(column_name)) = args.first().copied() else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid JSON_TABLE column name"
            ));
        };
        if output[..*count]
            .iter()
            .any(|column| column.name.as_str() == *column_name)
        {
            return Err(sql_err!(
                sqlstate::DUPLICATE_COLUMN,
                "column name \"{}\" specified more than once",
                column_name
            ));
        }
        if *count == output.len() {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "JSON_TABLE output exceeds configured column capacity"
            ));
        }
        let (ctype, user_type, type_mod) = if *name == "__json_table_ordinality" {
            (ColType::Int8, None, -1)
        } else if matches!(*name, "__json_table_value" | "__json_table_exists") {
            let (Some(Expr::Str(type_name)), Some(Expr::Int(type_mod))) =
                (args.get(1).copied(), args.get(2).copied())
            else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "invalid JSON_TABLE column type"
                ));
            };
            let resolved = crate::sql::exec::resolve_routine_type(storage, txid, type_name)?;
            (
                resolved.ctype,
                resolved.user_type,
                i32::try_from(*type_mod).map_err(|_| {
                    sql_err!(sqlstate::INTERNAL_ERROR, "invalid JSON_TABLE type modifier")
                })?,
            )
        } else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid JSON_TABLE column kind"
            ));
        };
        output[*count] = table_function_column(
            SqlName::parse(column_name)?,
            ctype,
            user_type,
            type_mod,
            if ctype.is_collatable() {
                crate::sql::ast::Collation::Default
            } else {
                crate::sql::ast::Collation::None
            },
        );
        *count += 1;
    }
    Ok(())
}

fn json_table_validate_names(args: &[&Expr<'_>]) -> Result<(), SqlError> {
    if !matches!(args.get(1).copied(), Some(Expr::Str(_))) {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "only string constants are supported in JSON_TABLE path specification"
        ));
    }
    let mut names = [SqlName::EMPTY; MAX_COLUMNS * 2];
    let mut count = 0usize;
    let mut add = |name: &str| -> Result<(), SqlError> {
        let parsed = SqlName::parse(name)?;
        if names[..count].contains(&parsed) {
            return Err(sql_err!(
                sqlstate::DUPLICATE_ALIAS,
                "duplicate JSON_TABLE column or path name: {}",
                name
            ));
        }
        if count == names.len() {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "JSON_TABLE has too many column and path names"
            ));
        }
        names[count] = parsed;
        count += 1;
        Ok(())
    };

    fn columns<'a>(
        specifications: &[&'a Expr<'a>],
        add: &mut impl FnMut(&'a str) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        for specification in specifications {
            let Expr::Call { name, args, .. } = specification else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "invalid JSON_TABLE column specification"
                ));
            };
            if *name == "__json_table_nested" {
                if let Some(Expr::Str(path_name)) = args.get(1).copied() {
                    add(path_name)?;
                }
                let Some(Expr::Call {
                    name: "__json_table_columns",
                    args: children,
                    ..
                }) = args.get(2).copied()
                else {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "invalid JSON_TABLE nested column specification"
                    ));
                };
                columns(children, add)?;
            } else if let Some(Expr::Str(column_name)) = args.first().copied() {
                add(column_name)?;
            } else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "invalid JSON_TABLE column name"
                ));
            }
        }
        Ok(())
    }

    if let Some(Expr::Str(root_name)) = args.get(2).copied() {
        add(root_name)?;
    }
    let Some(Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name: "__json_table_columns",
        args: specifications,
        ..
    }) = args.get(4).copied()
    else {
        return Err(srf_signature_error("json_table"));
    };
    columns(specifications, &mut add)
}

fn populate_record_append_columns<'a, C: ColumnLookup<'a>>(
    args: &[&'a Expr<'a>],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    columns: &C,
    output: &mut [ColumnMeta; MAX_COLUMNS],
) -> Result<usize, SqlError> {
    if args.len() != 2 {
        return Err(srf_signature_error("populate_record"));
    }
    let catalog = super::storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        catalog: Some(&catalog),
        ..crate::sql::eval::NO_HOOKS
    };
    let type_oid = match crate::sql::eval::expression_type_identity(args[0], columns, &hooks)? {
        crate::sql::eval::ExpressionTypeIdentity::Known(oid) => oid,
        crate::sql::eval::ExpressionTypeIdentity::Unresolved => {
            return Err(sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "first argument of populate_record requires a declared row type"
            ));
        }
    };
    let Some(composite_oid) =
        crate::sql::eval::CatalogAccess::composite_base_type_oid(&catalog, type_oid)
    else {
        return Err(sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "first argument of populate_record must be a row type"
        ));
    };
    let mut count = 0usize;
    let mut push = |column: ColumnMeta| -> Result<(), SqlError> {
        if count == output.len() {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "populate_record output exceeds configured column capacity"
            ));
        }
        output[count] = column;
        count += 1;
        Ok(())
    };
    // A view's row type is described from its stored query.
    if let Some(slot) =
        crate::sql::catalog::view_slot_by_row_type_oid(storage, txid, composite_oid, false)
    {
        let view = storage.view(slot);
        let width = view.columns_for(txid).names().len();
        let described = arena
            .alloc_slice_with(width, |_| crate::sql::types::ColDesc::new("", 0, 0))
            .map_err(|_| arena_full())?;
        let count = crate::sql::catalog::describe_view(&view, txid, arena, described)?;
        for column in &described[..count] {
            let (ctype, user_type) =
                crate::sql::exec::catalog_column_type(storage, txid, column.type_oid).ok_or_else(
                    || {
                        sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "view rowtype field has unsupported type OID {}",
                            column.type_oid
                        )
                    },
                )?;
            push(table_function_column(
                crate::storage::SqlName::parse(column.name)?,
                ctype,
                user_type,
                column.type_mod,
                column.collation,
            ))?;
        }
        return Ok(count);
    }
    if let Some(ColType::Composite(Some(creation))) = ColType::from_oid(composite_oid) {
        let definition = storage.require_row_type_definition(creation, txid)?;
        for field in definition.active_fields() {
            push(table_function_column(
                field.name,
                field.ctype,
                field.user_type,
                field.type_mod,
                field.collation,
            ))?;
        }
        return Ok(count);
    }
    Err(sql_err!(
        sqlstate::DATATYPE_MISMATCH,
        "first argument of populate_record must be a row type"
    ))
}

fn json_to_record_append_columns(
    name: &str,
    args: &[&Expr<'_>],
    storage: &Storage,
    txid: u32,
    output: &mut [ColumnMeta; MAX_COLUMNS],
) -> Result<usize, SqlError> {
    if args.len() != 2 {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "a column definition list is required for functions returning record"
        ));
    }
    crate::sql::eval::funcs::json::check_json_family_static(name, args[0])?;
    let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name: "__json_record_columns",
        args: definitions,
        ..
    } = args[1]
    else {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "a column definition list is required for functions returning record"
        ));
    };
    if definitions.len() > crate::storage::MAX_RELATION_COLUMNS {
        return Err(sql_err!(
            sqlstate::TOO_MANY_COLUMNS,
            "column definition lists can have at most {} entries",
            crate::storage::MAX_RELATION_COLUMNS
        ));
    }
    for (index, definition) in definitions.iter().enumerate() {
        if index == output.len() {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "record definition exceeds configured column capacity"
            ));
        }
        let Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__json_record_column",
            args: [Expr::Str(name), Expr::Str(type_name), Expr::Int(type_mod)],
            ..
        } = definition
        else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid JSON record column definition"
            ));
        };
        if output[..index]
            .iter()
            .any(|column| column.name.as_str() == *name)
        {
            return Err(sql_err!(
                sqlstate::DUPLICATE_COLUMN,
                "column name \"{}\" specified more than once",
                name
            ));
        }
        let resolved = crate::sql::exec::resolve_routine_type(storage, txid, type_name)?;
        output[index] = table_function_column(
            SqlName::parse(name)?,
            resolved.ctype,
            resolved.user_type,
            i32::try_from(*type_mod)
                .map_err(|_| sql_err!(sqlstate::INTERNAL_ERROR, "invalid record type modifier"))?,
            if resolved.ctype.is_collatable() {
                crate::sql::ast::Collation::Default
            } else {
                crate::sql::ast::Collation::None
            },
        );
    }
    Ok(definitions.len())
}

fn table_function_input_type<'a>(
    expression: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    columns: &impl ColumnLookup<'a>,
) -> Result<Option<ColType>, SqlError> {
    let catalog = super::storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        catalog: Some(&catalog),
        ..crate::sql::eval::NO_HOOKS
    };
    let crate::sql::eval::ExpressionTypeIdentity::Known(oid) =
        crate::sql::eval::expression_type_identity(expression, columns, &hooks)?
    else {
        return Ok(None);
    };
    if oid == crate::sql::types::oid::UNKNOWN {
        return Ok(None);
    }
    storage
        .routine_result_for_oid(oid, txid)
        .map(|result| Some(result.ctype))
        .ok_or_else(|| {
            sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "table function input type with OID {} is unavailable",
                oid
            )
        })
}

fn table_function_array_element_type(
    storage: &Storage,
    txid: u32,
    element: crate::sql::types::ArrElem,
) -> Result<(ColType, Option<crate::storage::UserTypeName>), SqlError> {
    let result = storage
        .routine_result_for_oid(element.element_oid(), txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "array element type does not exist"
            )
        })?;
    Ok((result.ctype, result.user_type))
}

/// [`table_func_def`] with column types supplied by an enclosing row or the
/// preceding FROM items. PostgreSQL table-function arguments are implicitly
/// lateral, so their result type must be resolvable before a value exists for
/// every referenced column.
pub(super) fn sql_table_constructor(tref: &TableRef<'_>) -> bool {
    if tref.schema.is_some() {
        return false;
    }
    let Some(args) = tref.func_args else {
        return false;
    };
    matches!(
        (tref.table, args),
        (
            "json_table",
            [
                _,
                _,
                _,
                _,
                Expr::Call {
                    kind: crate::sql::ast::CallKind::SqlSyntax,
                    name: "__json_table_columns",
                    ..
                },
                _,
            ],
        ) | (
            "xmltable",
            [
                _,
                _,
                Expr::Call {
                    kind: crate::sql::ast::CallKind::SqlSyntax,
                    name: "__xml_table_columns",
                    ..
                },
                _,
            ],
        )
    )
}

pub(super) fn table_func_def_outer<'a, C: ColumnLookup<'a>>(
    tref: &'a TableRef<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
) -> Result<RelationDefinition<'a>, SqlError> {
    table_func_def_unpositioned(tref, storage, txid, arena, params, columns)
        .map_err(|error| function_type_miss(error, tref))
}

/// Positions a missing type named in a FROM function's arguments or its
/// column definition list where it is written.
fn function_type_miss(mut error: SqlError, tref: &TableRef<'_>) -> SqlError {
    if !crate::sql::type_name_miss::is_type_name_miss(&error) {
        return error;
    }
    for argument in tref.func_args.unwrap_or(&[]) {
        if let Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__json_record_columns",
            args: entries,
            ..
        } = argument
        {
            for entry in *entries {
                if let Expr::Call {
                    args: [_, Expr::Str(type_name), _],
                    ..
                } = entry
                    && crate::sql::error_position::names_missed_type(&error, type_name)
                {
                    return crate::sql::error_position::at_reference(error, type_name);
                }
            }
        } else {
            error = crate::sql::error_position::type_miss_within(error, argument);
        }
    }
    error
}

fn table_func_def_unpositioned<'a, C: ColumnLookup<'a>>(
    tref: &'a TableRef<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
) -> Result<RelationDefinition<'a>, SqlError> {
    if let Some(functions) = tref.rows_from {
        return rows_from_def_outer(tref, functions, storage, txid, arena, params, columns);
    }
    reject_unnest_column_definitions(tref)?;
    let routine = if sql_table_constructor(tref) {
        None
    } else {
        let (selection, input_oids) =
            select_table_func_routine(tref, storage, txid, arena, columns, None)?;
        match selection {
            crate::storage::RoutineCallSelection::Stored(slot) => Some((
                slot,
                capture_table_func_routine(
                    tref,
                    storage,
                    txid,
                    slot,
                    &input_oids[..table_function_input_count(tref)],
                    arena,
                )?,
            )),
            crate::storage::RoutineCallSelection::Builtin { .. } => None,
            failure @ (crate::storage::RoutineCallSelection::Ambiguous
            | crate::storage::RoutineCallSelection::WrongKind { .. }) => {
                return Err(table_function_selection_error(
                    tref,
                    &input_oids,
                    failure,
                    storage,
                    txid,
                    arena,
                    columns,
                ));
            }
            crate::storage::RoutineCallSelection::Absent => {
                return Err(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "function {}(...) does not exist",
                    tref.table
                ));
            }
        }
    };
    let builtin_name = if routine.is_none() { tref.table } else { "" };
    let is_expand_array = builtin_name == "_pg_expandarray";
    let is_gs = builtin_name.eq_ignore_ascii_case("generate_series");
    let is_unnest = builtin_name.eq_ignore_ascii_case("unnest");
    let is_re = builtin_name.eq_ignore_ascii_case("regexp_matches");
    let is_keys = builtin_name.eq_ignore_ascii_case("jsonb_object_keys")
        || builtin_name.eq_ignore_ascii_case("json_object_keys");
    let is_elems = builtin_name.eq_ignore_ascii_case("jsonb_array_elements")
        || builtin_name.eq_ignore_ascii_case("json_array_elements")
        || builtin_name.eq_ignore_ascii_case("jsonb_array_elements_text")
        || builtin_name.eq_ignore_ascii_case("json_array_elements_text");
    let is_jsonpath_query = builtin_name.eq_ignore_ascii_case("jsonb_path_query")
        || builtin_name.eq_ignore_ascii_case("jsonb_path_query_tz");
    let is_json_table = builtin_name.eq_ignore_ascii_case("json_table");
    let is_xml_table = builtin_name.eq_ignore_ascii_case("xmltable");
    let is_populate_record = matches!(
        builtin_name,
        "json_populate_record"
            | "jsonb_populate_record"
            | "json_populate_recordset"
            | "jsonb_populate_recordset"
    );
    let is_json_to_record = matches!(
        builtin_name,
        "json_to_record" | "jsonb_to_record" | "json_to_recordset" | "jsonb_to_recordset"
    );
    let is_each = is_json_each_name(builtin_name);
    let is_rstt = builtin_name.eq_ignore_ascii_case("regexp_split_to_table");
    let is_gsub = builtin_name.eq_ignore_ascii_case("generate_subscripts");
    let is_snapshot_xip = builtin_name.eq_ignore_ascii_case("pg_snapshot_xip")
        || builtin_name.eq_ignore_ascii_case("txid_snapshot_xip");
    let is_partition_ancestors = builtin_name.eq_ignore_ascii_case("pg_partition_ancestors");
    let is_partition_tree = builtin_name.eq_ignore_ascii_case("pg_partition_tree");
    let is_stt = builtin_name.eq_ignore_ascii_case("string_to_table");
    let is_options = builtin_name.eq_ignore_ascii_case("pg_options_to_table");
    let is_acl_explode = builtin_name.eq_ignore_ascii_case("aclexplode");
    let is_sequence_data = builtin_name.eq_ignore_ascii_case("pg_get_sequence_data");
    let is_publication_tables = builtin_name.eq_ignore_ascii_case("pg_get_publication_tables");
    let is_input_error_info = builtin_name.eq_ignore_ascii_case("pg_input_error_info");
    let is_parse_ident = builtin_name.eq_ignore_ascii_case("parse_ident");
    let is_ts_parse = builtin_name.eq_ignore_ascii_case("ts_parse");
    let is_ts_token_type = builtin_name.eq_ignore_ascii_case("ts_token_type");
    let is_ts_debug = builtin_name.eq_ignore_ascii_case("ts_debug");
    let is_ts_stat = builtin_name.eq_ignore_ascii_case("ts_stat");
    let is_event_introspection = is_event_trigger_introspection(builtin_name);
    let is_cursor_introspection = builtin_name.eq_ignore_ascii_case("pg_cursor");
    let is_listening_channels = builtin_name.eq_ignore_ascii_case("pg_listening_channels");
    let available_extensions = available_extensions_function(builtin_name);
    let is_logical_slot_record = is_logical_slot_record_function(builtin_name);
    let is_object_address_record = is_object_address_record_function(builtin_name);
    let built_in = is_expand_array
        || is_gs
        || is_unnest
        || is_re
        || is_keys
        || is_elems
        || is_jsonpath_query
        || is_json_table
        || is_xml_table
        || is_populate_record
        || is_json_to_record
        || is_each
        || is_rstt
        || is_gsub
        || is_snapshot_xip
        || is_partition_ancestors
        || is_partition_tree
        || is_stt
        || is_options
        || is_acl_explode
        || is_sequence_data
        || is_publication_tables
        || is_input_error_info
        || is_parse_ident
        || is_ts_parse
        || is_ts_token_type
        || is_ts_debug
        || is_ts_stat
        || is_event_introspection
        || is_cursor_introspection
        || is_listening_channels
        || available_extensions.is_some()
        || is_logical_slot_record
        || is_object_address_record;
    if !built_in && routine.is_none() {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "table function \"{}\" is not supported",
            tref.table
        ));
    }
    // Of these built-ins only the `json_to_record` family returns `record`.
    if routine.is_none()
        && !is_json_to_record
        && let Some(Expr::Call {
            source_position, ..
        }) = column_definition_list(tref)
    {
        return Err(crate::sql::error_position::at_source_position(
            sql_err!(
                sqlstate::SYNTAX_ERROR,
                "a column definition list is only allowed for functions returning \"record\""
            ),
            *source_position,
        ));
    }
    if (is_keys || is_elems || is_each)
        && let Some(document) = tref.func_args.unwrap_or(&[]).first()
    {
        crate::sql::eval::funcs::json::check_json_family_static(tref.table, document)?;
    }
    let name = tref.alias.unwrap_or(tref.table);
    // Each supported function's output columns: `key`/`value` for the `each`
    // family (two columns), a single column named per the function otherwise.
    // generate_series yields its resolved overload type; regexp_matches yields
    // text[]; unnest yields the array's element type; array_elements' default
    // column is `value`.
    let mut default_cols = [ColumnMeta::EMPTY; MAX_COLUMNS];
    let n_default = if is_expand_array {
        let input = tref
            .func_args
            .and_then(|args| args.first())
            .ok_or_else(|| srf_signature_error(tref.table))?;
        let (ctype, user_type) =
            match table_function_input_type(input, storage, txid, arena, columns)? {
                Some(ColType::Array(element)) => {
                    table_function_array_element_type(storage, txid, element)?
                }
                Some(ColType::Int2Vector) => (ColType::Int2, None),
                Some(ColType::OidVector) => (ColType::Oid, None),
                _ => return Err(srf_signature_error(tref.table)),
            };
        default_cols[0] = table_function_column(
            SqlName::parse("x")?,
            ctype,
            user_type,
            -1,
            if ctype.is_collatable() {
                crate::sql::ast::Collation::Default
            } else {
                crate::sql::ast::Collation::None
            },
        );
        default_cols[1] = table_function_column(
            SqlName::parse("n")?,
            ColType::Int4,
            None,
            -1,
            crate::sql::ast::Collation::None,
        );
        2
    } else if is_input_error_info {
        if tref.func_args.unwrap_or(&[]).len() != 2 {
            return Err(srf_signature_error(tref.table));
        }
        for (index, name) in ["message", "detail", "hint", "sql_error_code"]
            .into_iter()
            .enumerate()
        {
            default_cols[index] = table_function_column(
                SqlName::parse(name)?,
                ColType::Text,
                None,
                -1,
                crate::sql::ast::Collation::Default,
            );
        }
        4
    } else if is_object_address_record {
        let arguments = tref.func_args.unwrap_or(&[]);
        if arguments.len() != 3 {
            return Err(srf_signature_error(tref.table));
        }
        let mut count = 0usize;
        while let Some((field, _, ctype)) = crate::sql::catalog::intrinsic_record_field(
            tref.table,
            &[crate::sql::types::oid::UNKNOWN; 3],
            count,
        ) {
            default_cols[count] = table_function_column(
                SqlName::parse(field)?,
                ctype,
                None,
                -1,
                if ctype.is_collatable() {
                    crate::sql::ast::Collation::Default
                } else {
                    crate::sql::ast::Collation::None
                },
            );
            count += 1;
        }
        count
    } else if is_cursor_introspection {
        require_no_arguments(tref.table, tref.func_args.unwrap_or(&[]))?;
        for (index, (name, ctype)) in [
            ("name", ColType::Text),
            ("statement", ColType::Text),
            ("is_holdable", ColType::Bool),
            ("is_binary", ColType::Bool),
            ("is_scrollable", ColType::Bool),
            ("creation_time", ColType::Timestamptz),
        ]
        .into_iter()
        .enumerate()
        {
            default_cols[index] = table_function_column(
                SqlName::parse(name)?,
                ctype,
                None,
                -1,
                crate::sql::ast::Collation::None,
            );
        }
        6
    } else if let Some(versions) = available_extensions {
        require_no_arguments(tref.table, tref.func_args.unwrap_or(&[]))?;
        let columns = crate::sql::catalog::available_extension_function_columns(versions);
        for (index, &(name, ctype)) in columns.iter().enumerate() {
            default_cols[index] = table_function_column(
                SqlName::parse(name)?,
                ctype,
                None,
                -1,
                if ctype.is_collatable() {
                    crate::sql::ast::Collation::Default
                } else {
                    crate::sql::ast::Collation::None
                },
            );
        }
        columns.len()
    } else if is_listening_channels {
        require_no_arguments(tref.table, tref.func_args.unwrap_or(&[]))?;
        default_cols[0] = table_function_column(
            SqlName::parse("pg_listening_channels")?,
            ColType::Text,
            None,
            -1,
            crate::sql::ast::Collation::Default,
        );
        1
    } else if is_json_to_record {
        json_to_record_append_columns(
            tref.table,
            tref.func_args.unwrap_or(&[]),
            storage,
            txid,
            &mut default_cols,
        )?
    } else if is_populate_record {
        let args = tref.func_args.unwrap_or(&[]);
        if let Some(document) = args.get(1) {
            crate::sql::eval::funcs::json::check_json_family_static(tref.table, document)?;
        }
        populate_record_append_columns(args, storage, txid, arena, columns, &mut default_cols)?
    } else if is_json_table {
        let args = tref.func_args.unwrap_or(&[]);
        if args.len() != 6 {
            return Err(srf_signature_error(tref.table));
        }
        json_table_validate_names(args)?;
        let Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__json_table_columns",
            args: specifications,
            ..
        } = args[4]
        else {
            return Err(srf_signature_error(tref.table));
        };
        let mut count = 0usize;
        json_table_append_columns(specifications, storage, txid, &mut default_cols, &mut count)?;
        count
    } else if is_xml_table {
        let args = tref.func_args.unwrap_or(&[]);
        if args.len() != 4 {
            return Err(srf_signature_error(tref.table));
        }
        let Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__xml_table_columns",
            args: specifications,
            ..
        } = *args[2]
        else {
            return Err(srf_signature_error(tref.table));
        };
        let mut count = 0usize;
        for specification in specifications {
            let Expr::Call { name, args, .. } = specification else {
                return Err(srf_signature_error(tref.table));
            };
            let Some(Expr::Str(column_name)) = args.first().copied() else {
                return Err(srf_signature_error(tref.table));
            };
            if default_cols[..count]
                .iter()
                .any(|column| column.name.as_str() == *column_name)
            {
                return Err(sql_err!(
                    sqlstate::DUPLICATE_COLUMN,
                    "column name \"{}\" specified more than once",
                    column_name
                ));
            }
            if count == default_cols.len() {
                return Err(sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "XMLTABLE output exceeds configured column capacity"
                ));
            }
            let (ctype, user_type, type_mod) = if *name == "__xml_table_ordinality" {
                (ColType::Int8, None, -1)
            } else if *name == "__xml_table_column" {
                let (Some(Expr::Str(type_name)), Some(Expr::Int(type_mod))) =
                    (args.get(1).copied(), args.get(2).copied())
                else {
                    return Err(srf_signature_error(tref.table));
                };
                let resolved = crate::sql::exec::resolve_routine_type(storage, txid, type_name)?;
                (resolved.ctype, resolved.user_type, *type_mod as i32)
            } else {
                return Err(srf_signature_error(tref.table));
            };
            default_cols[count] = table_function_column(
                SqlName::parse(column_name)?,
                ctype,
                user_type,
                type_mod,
                if ctype.is_collatable() {
                    crate::sql::ast::Collation::Default
                } else {
                    crate::sql::ast::Collation::None
                },
            );
            count += 1;
        }
        count
    } else if is_logical_slot_record {
        let argument_count = tref.func_args.unwrap_or(&[]).len();
        if crate::sql::logical_replication::result_type(tref.table, argument_count)
            != Some((crate::sql::types::oid::RECORD, -1))
        {
            return Err(srf_signature_error(tref.table));
        }
        default_cols[0] = table_function_column(
            SqlName::parse("slot_name")?,
            ColType::Name,
            None,
            -1,
            crate::sql::ast::Collation::Default,
        );
        default_cols[1] = table_function_column(
            SqlName::parse(
                if tref
                    .table
                    .eq_ignore_ascii_case("pg_replication_slot_advance")
                {
                    "end_lsn"
                } else {
                    "lsn"
                },
            )?,
            ColType::PgLsn,
            None,
            -1,
            crate::sql::ast::Collation::None,
        );
        2
    } else if is_publication_tables {
        if tref.func_args.unwrap_or(&[]).is_empty() {
            return Err(srf_signature_error(tref.table));
        }
        for (index, (name, ctype)) in [
            ("pubid", ColType::Oid),
            ("relid", ColType::Oid),
            ("attrs", ColType::Int2Vector),
            ("qual", ColType::PgNodeTree),
        ]
        .into_iter()
        .enumerate()
        {
            default_cols[index] = table_function_column(
                SqlName::parse(name)?,
                ctype,
                None,
                -1,
                crate::sql::ast::Collation::None,
            );
        }
        4
    } else if is_ts_stat {
        if !(1..=2).contains(&tref.func_args.unwrap_or(&[]).len()) {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "function ts_stat(...) does not exist"
            ));
        }
        for (index, (name, ctype)) in [
            ("word", ColType::Text),
            ("ndoc", ColType::Int4),
            ("nentry", ColType::Int4),
        ]
        .into_iter()
        .enumerate()
        {
            default_cols[index] = table_function_column(
                SqlName::parse(name)?,
                ctype,
                None,
                -1,
                crate::sql::ast::Collation::None,
            );
        }
        3
    } else if is_ts_debug {
        if !(1..=2).contains(&tref.func_args.unwrap_or(&[]).len()) {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "function ts_debug(...) does not exist"
            ));
        }
        for (index, (name, ctype)) in [
            ("alias", ColType::Text),
            ("description", ColType::Text),
            ("token", ColType::Text),
            (
                "dictionaries",
                ColType::Array(crate::sql::types::ArrElem::Regdictionary),
            ),
            ("dictionary", ColType::Regdictionary),
            ("lexemes", ColType::Array(crate::sql::types::ArrElem::Text)),
        ]
        .into_iter()
        .enumerate()
        {
            default_cols[index] = table_function_column(
                SqlName::parse(name)?,
                ctype,
                None,
                -1,
                crate::sql::ast::Collation::None,
            );
        }
        6
    } else if is_ts_parse {
        if tref.func_args.unwrap_or(&[]).len() != 2 {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "function ts_parse(...) does not exist"
            ));
        }
        default_cols[0] = table_function_column(
            SqlName::parse("tokid")?,
            ColType::Int4,
            None,
            -1,
            crate::sql::ast::Collation::None,
        );
        default_cols[1] = table_function_column(
            SqlName::parse("token")?,
            ColType::Text,
            None,
            -1,
            crate::sql::ast::Collation::Default,
        );
        2
    } else if is_ts_token_type {
        if tref.func_args.unwrap_or(&[]).len() != 1 {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "function ts_token_type(...) does not exist"
            ));
        }
        for (index, (name, ctype)) in [
            ("tokid", ColType::Int4),
            ("alias", ColType::Text),
            ("description", ColType::Text),
        ]
        .into_iter()
        .enumerate()
        {
            default_cols[index] = table_function_column(
                SqlName::parse(name)?,
                ctype,
                None,
                -1,
                crate::sql::ast::Collation::None,
            );
        }
        3
    } else if is_event_introspection {
        require_no_arguments(tref.table, tref.func_args.unwrap_or(&[]))?;
        let names = event_trigger_column_names(tref.table);
        let types = event_trigger_column_types(tref.table);
        for index in 0..names.len() {
            default_cols[index] = table_function_column(
                SqlName::parse(names[index])?,
                types[index],
                None,
                -1,
                crate::sql::ast::Collation::None,
            );
        }
        names.len()
    } else if let Some((_, ref routine)) = routine {
        if let Some(creation) = routine_composite_result(routine, storage, txid)? {
            let definition = storage
                .row_type_definition(creation, txid)?
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "composite result type does not exist"
                    )
                })?;
            if definition.active_field_count() > default_cols.len() {
                return Err(sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "table function output exceeds configured column capacity"
                ));
            }
            for (out, field) in default_cols.iter_mut().zip(definition.active_fields()) {
                *out = table_function_column(
                    field.name,
                    field.ctype,
                    field.user_type,
                    field.type_mod,
                    field.collation,
                );
            }
            definition.active_field_count()
        } else if let Some(output) = routine.table_columns() {
            for (slot, column) in output.iter().enumerate() {
                default_cols[slot] = table_function_column(
                    column.name,
                    column.ctype,
                    column.user_type,
                    -1,
                    crate::sql::ast::Collation::None,
                );
            }
            output.len()
        } else {
            default_cols[0] = table_function_column(
                SqlName::parse(name)?,
                routine.kind.function_result().expect("set routine result"),
                routine.kind.function_result().and(match routine.kind {
                    crate::storage::RoutineKind::Function { result }
                    | crate::storage::RoutineKind::SetFunction { result } => result.user_type,
                    _ => None,
                }),
                -1,
                crate::sql::ast::Collation::None,
            );
            1
        }
    } else if is_sequence_data {
        default_cols[0] = table_function_column(
            SqlName::parse("last_value")?,
            ColType::Int8,
            None,
            -1,
            crate::sql::ast::Collation::None,
        );
        default_cols[1] = table_function_column(
            SqlName::parse("is_called")?,
            ColType::Bool,
            None,
            -1,
            crate::sql::ast::Collation::None,
        );
        2
    } else if is_partition_tree {
        for (index, (name, ctype)) in PARTITION_TREE_COLUMNS.into_iter().enumerate() {
            default_cols[index] = table_function_column(
                SqlName::parse(name)?,
                ctype,
                None,
                -1,
                crate::sql::ast::Collation::None,
            );
        }
        4
    } else if is_acl_explode {
        for (index, (name, ctype)) in [
            ("grantor", ColType::Oid),
            ("grantee", ColType::Oid),
            ("privilege_type", ColType::Text),
            ("is_grantable", ColType::Bool),
        ]
        .into_iter()
        .enumerate()
        {
            default_cols[index] = table_function_column(
                SqlName::parse(name)?,
                ctype,
                None,
                -1,
                if ctype.is_collatable() {
                    crate::sql::ast::Collation::Default
                } else {
                    crate::sql::ast::Collation::None
                },
            );
        }
        4
    } else if is_options {
        default_cols[0] = table_function_column(
            SqlName::parse("option_name")?,
            ColType::Text,
            None,
            -1,
            crate::sql::ast::Collation::Default,
        );
        default_cols[1] = table_function_column(
            SqlName::parse("option_value")?,
            ColType::Text,
            None,
            -1,
            crate::sql::ast::Collation::Default,
        );
        2
    } else if is_each {
        let value_type = if tref.table.eq_ignore_ascii_case("json_each") {
            ColType::Json
        } else if tref.table.eq_ignore_ascii_case("jsonb_each") {
            ColType::Jsonb
        } else {
            ColType::Text // json_each_text / jsonb_each_text
        };
        default_cols[0] = table_function_column(
            SqlName::parse("key")?,
            ColType::Text,
            None,
            -1,
            crate::sql::ast::Collation::Default,
        );
        default_cols[1] = table_function_column(
            SqlName::parse("value")?,
            value_type,
            None,
            -1,
            crate::sql::ast::Collation::Default,
        );
        2
    } else if is_unnest {
        let args = tref.func_args.unwrap_or(&[]);
        if args.is_empty() {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "function unnest() does not exist"
            ));
        }
        let vector_unnest = args.len() == 1
            && table_function_input_type(args[0], storage, txid, arena, columns)?
                == Some(ColType::TsVector);
        if vector_unnest {
            for (index, (name, ctype)) in [
                ("lexeme", ColType::Text),
                (
                    "positions",
                    ColType::Array(crate::sql::types::ArrElem::Int2),
                ),
                ("weights", ColType::Array(crate::sql::types::ArrElem::Text)),
            ]
            .into_iter()
            .enumerate()
            {
                default_cols[index] = table_function_column(
                    SqlName::parse(name)?,
                    ctype,
                    None,
                    -1,
                    crate::sql::ast::Collation::None,
                );
            }
            3
        } else {
            if args.len() > MAX_COLUMNS {
                return Err(sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "UNNEST output exceeds configured column capacity"
                ));
            }
            for (index, argument) in args.iter().enumerate() {
                let (ctype, user_type) =
                    match table_function_input_type(argument, storage, txid, arena, columns)? {
                        Some(ColType::Array(element)) => {
                            table_function_array_element_type(storage, txid, element)?
                        }
                        Some(ColType::Int2Vector) => (ColType::Int2, None),
                        Some(ColType::OidVector) => (ColType::Oid, None),
                        Some(ColType::Multirange(kind)) => (ColType::Range(kind), None),
                        _ => {
                            return Err(sql_err!(
                                sqlstate::DATATYPE_MISMATCH,
                                "UNNEST requires an array, vector or multirange input"
                            ));
                        }
                    };
                let type_mod = match argument {
                    Expr::Cast { type_mod, .. } | Expr::BoundLiteral { type_mod, .. } => *type_mod,
                    _ => -1,
                };
                // A single array's element column takes the table alias, as a
                // scalar function's column does; several stay `unnest`.
                default_cols[index] = table_function_column(
                    SqlName::parse(if args.len() == 1 { name } else { "unnest" })?,
                    ctype,
                    user_type,
                    type_mod,
                    if ctype.is_collatable() {
                        let catalog = super::storage_catalog(storage, arena, txid);
                        crate::sql::eval::described_expression_collation(
                            argument,
                            columns,
                            Some(&catalog),
                        )?
                        .0
                    } else {
                        crate::sql::ast::Collation::None
                    },
                );
            }
            args.len()
        }
    } else {
        let single_type = if is_gs {
            let arguments = tref.func_args.unwrap_or(&[]);
            let mut start = None;
            let mut has_numeric = false;
            let mut has_int8 = false;
            for (index, argument) in arguments.iter().enumerate() {
                let ctype = table_function_input_type(argument, storage, txid, arena, columns)?;
                if index == 0 {
                    start = ctype;
                }
                has_numeric |= ctype == Some(ColType::Numeric);
                has_int8 |= ctype == Some(ColType::Int8);
            }
            crate::sql::eval::generate_series_result_type(start, has_numeric, has_int8)
        } else if is_gsub {
            ColType::Int4
        } else if is_partition_ancestors {
            ColType::Regclass
        } else if is_snapshot_xip {
            if tref.table.eq_ignore_ascii_case("txid_snapshot_xip") {
                ColType::Int8
            } else {
                ColType::Xid8
            }
        } else if is_re || is_parse_ident {
            ColType::Array(crate::sql::types::ArrElem::Text)
        } else if is_keys || is_rstt || is_stt {
            ColType::Text
        } else if is_elems {
            if tref.table.eq_ignore_ascii_case("json_array_elements") {
                ColType::Json
            } else if tref.table.eq_ignore_ascii_case("jsonb_array_elements") {
                ColType::Jsonb
            } else {
                ColType::Text
            }
        } else if is_jsonpath_query {
            if !(2..=4).contains(&tref.func_args.unwrap_or(&[]).len()) {
                return Err(srf_signature_error(tref.table));
            }
            ColType::Jsonb
        } else {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "table function {} has no supported declared output type",
                tref.table
            ));
        };
        // A single-column function's default column name is `value` for
        // array_elements, its OUT parameter's name for pg_partition_ancestors,
        // else the (aliased) function name.
        default_cols[0] = table_function_column(
            SqlName::parse(if is_elems {
                "value"
            } else if is_partition_ancestors {
                "relid"
            } else {
                name
            })?,
            single_type,
            None,
            -1,
            if single_type.is_collatable() {
                crate::sql::ast::Collation::Default
            } else {
                crate::sql::ast::Collation::None
            },
        );
        1
    };
    // `WITH ORDINALITY` appends a `bigint` ordinality column.
    let n_out = if tref.with_ordinality {
        n_default + 1
    } else {
        n_default
    };
    // Column aliases rename the columns positionally; too many is an error.
    if let Some(aliases) = tref.col_alias
        && aliases.len() > n_out
    {
        return Err(super::scope::derived_alias_mismatch(name, n_out, aliases));
    }
    let mut columns = [ColumnMeta::EMPTY; MAX_COLUMNS];
    for (i, default) in default_cols[..n_default].iter().enumerate() {
        let col_name = tref
            .col_alias
            .and_then(|a| a.get(i).copied())
            .map(SqlName::parse)
            .transpose()?
            .unwrap_or(default.name);
        columns[i] = ColumnMeta {
            name: col_name,
            ..*default
        };
    }
    if tref.with_ordinality {
        let col_name = tref
            .col_alias
            .and_then(|a| a.get(n_default).copied())
            .map(SqlName::parse)
            .transpose()?
            .unwrap_or(SqlName::parse("ordinality")?);
        columns[n_default] = ColumnMeta {
            name: col_name,
            ctype: ColType::Int8,
            ..ColumnMeta::EMPTY
        };
    }
    let def = RelationDefinition {
        schema: SqlName::EMPTY,
        name: SqlName::parse(name)?,
        columns: &columns[..n_out],
        n_columns: n_out,
    };
    super::scope::retain_query_definition(def, arena)
}

fn rows_from_def_outer<'a, C: ColumnLookup<'a>>(
    tref: &'a TableRef<'a>,
    functions: &'a [TableRef<'a>],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
) -> Result<RelationDefinition<'a>, SqlError> {
    if functions.is_empty() {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "ROWS FROM must contain at least one function"
        ));
    }
    let mut output = [ColumnMeta::EMPTY; MAX_COLUMNS];
    let mut count = 0usize;
    for function in functions {
        let definition = table_func_def_outer(function, storage, txid, arena, params, columns)?;
        if count + definition.n_columns > MAX_COLUMNS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "ROWS FROM output exceeds configured column capacity"
            ));
        }
        output[count..count + definition.n_columns].copy_from_slice(definition.columns());
        count += definition.n_columns;
    }
    if tref.with_ordinality {
        if count == MAX_COLUMNS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "ROWS FROM output exceeds configured column capacity"
            ));
        }
        output[count] = ColumnMeta {
            name: SqlName::parse("ordinality")?,
            ctype: ColType::Int8,
            ..ColumnMeta::EMPTY
        };
        count += 1;
    }
    if let Some(aliases) = tref.col_alias {
        if aliases.len() > count {
            return Err(sql_err!(
                sqlstate::INVALID_COLUMN_REFERENCE,
                "table has {} columns available but {} columns specified",
                count,
                aliases.len()
            ));
        }
        for (column, alias) in output.iter_mut().zip(aliases) {
            column.name = SqlName::parse(alias)?;
        }
    }
    let definition = RelationDefinition {
        schema: SqlName::EMPTY,
        name: SqlName::parse(tref.alias.unwrap_or(""))?,
        columns: &output[..count],
        n_columns: count,
    };
    super::scope::retain_query_definition(definition, arena)
}

/// Whether `name` is one of the two-column `json_each` set-returning functions.
pub(super) fn is_json_each_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("json_each")
        || name.eq_ignore_ascii_case("jsonb_each")
        || name.eq_ignore_ascii_case("json_each_text")
        || name.eq_ignore_ascii_case("jsonb_each_text")
}

/// `ParseFuncOrColumn`'s error for a FROM function whose name selects no
/// function, several, or a procedure, positioned at the name.
fn table_function_selection_error<'a>(
    tref: &TableRef<'_>,
    input_oids: &[i32],
    failure: crate::storage::RoutineCallSelection,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    columns: &dyn ColumnLookup<'a>,
) -> SqlError {
    let catalog = super::storage_catalog(storage, arena, txid);
    let mut qualified = StackStr::<128>::new();
    let name = match tref.schema {
        Some(schema) => {
            if core::fmt::Write::write_fmt(&mut qualified, format_args!("{schema}.{}", tref.table))
                .is_err()
            {
                return arena_full();
            }
            qualified.as_str()
        }
        None => tref.table,
    };
    let error = crate::sql::exec::function_lookup_error(
        name,
        &input_oids[..table_function_input_count(tref)],
        tref.func_argument_names,
        match failure {
            crate::storage::RoutineCallSelection::Absent => {
                crate::sql::exec::FunctionLookupFailure::Missing
            }
            crate::storage::RoutineCallSelection::Ambiguous => {
                crate::sql::exec::FunctionLookupFailure::Ambiguous
            }
            _ => crate::sql::exec::FunctionLookupFailure::IsProcedure,
        },
        &crate::sql::eval::RuntimeColumnTypes {
            row: columns,
            catalog: Some(&catalog),
        },
    );
    let error = match failure {
        crate::storage::RoutineCallSelection::Absent => {
            crate::sql::error_position::missing_function(error)
        }
        crate::storage::RoutineCallSelection::Ambiguous => {
            crate::sql::error_position::ambiguous_function(error)
        }
        _ => error,
    };
    crate::sql::error_position::at_source_position(error, tref.func_source_position)
}

fn table_function_input_count(tref: &TableRef<'_>) -> usize {
    let args = tref.func_args.expect("table function carries arguments");
    if matches!(
        args.last(),
        Some(Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__json_record_columns",
            ..
        })
    ) {
        args.len() - 1
    } else {
        args.len()
    }
}

pub(super) fn select_table_func_routine<'a, C: ColumnLookup<'a>>(
    tref: &'a TableRef<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    columns: &C,
    eval_hooks: Option<&EvalHooks<'_, 'a>>,
) -> Result<
    (
        crate::storage::RoutineCallSelection,
        [i32; crate::storage::MAX_ROUTINE_ARGUMENTS],
    ),
    SqlError,
> {
    use core::fmt::Write as _;
    let args = tref.func_args.expect("table function carries arguments");
    let args = &args[..table_function_input_count(tref)];
    if args.len() > crate::storage::MAX_ROUTINE_ARGUMENTS {
        return Err(sql_err!(
            sqlstate::TOO_MANY_ARGUMENTS,
            "table function has too many arguments"
        ));
    }
    let catalog = super::storage_catalog(storage, arena, txid);
    let hooks = crate::sql::eval::EvalHooks {
        catalog: Some(&catalog),
        ..eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS)
    };
    let mut argument_type_oids = [0_i32; crate::storage::MAX_ROUTINE_ARGUMENTS];
    for (slot, argument) in args.iter().enumerate() {
        let statically_known =
            match crate::sql::eval::expression_type_identity(argument, columns, &hooks)? {
                crate::sql::eval::ExpressionTypeIdentity::Known(oid) => Some(oid),
                crate::sql::eval::ExpressionTypeIdentity::Unresolved => None,
            };
        // An unresolved literal or protocol parameter remains UNKNOWN while
        // selecting the routine overload. Evaluating it here both converts a
        // string literal to the implementation Text datum too early and can
        // evaluate volatile table-function arguments twice.
        argument_type_oids[slot] = statically_known.unwrap_or(crate::sql::types::oid::UNKNOWN);
    }
    let mut qualified = StackStr::<128>::new();
    let name = if let Some(schema) = tref.schema {
        write!(qualified, "{schema}.{}", tref.table).map_err(|_| arena_full())?;
        qualified.as_str()
    } else {
        tref.table
    };
    let selection = if let Some(oid) = super::input_progress::selected_target()? {
        storage.routine_slot_by_oid(oid, txid).map_or(
            crate::storage::RoutineCallSelection::Absent,
            crate::storage::RoutineCallSelection::Stored,
        )
    } else {
        storage.select_routine_call(
            name,
            tref.func_argument_names,
            &argument_type_oids[..args.len()],
            tref.func_variadic,
            txid,
            crate::storage::RoutineCallKind::Function,
        )
    };
    if let crate::storage::RoutineCallSelection::Absent
    | crate::storage::RoutineCallSelection::Ambiguous
    | crate::storage::RoutineCallSelection::WrongKind { .. } = selection
    {
        return Err(table_function_selection_error(
            tref,
            &argument_type_oids,
            selection,
            storage,
            txid,
            arena,
            columns,
        ));
    }
    Ok((selection, argument_type_oids))
}

/// PostgreSQL converts an untyped literal argument of a built-in function in
/// `FROM` to the selected overload's parameter type while it analyses the
/// query, so a statement that reads no row (a declared cursor) still fails
/// at the literal.
pub(super) fn validate_builtin_literal_arguments(
    tref: &TableRef<'_>,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    let calls = match tref.rows_from {
        Some(calls) => calls,
        None => core::slice::from_ref(tref),
    };
    for call in calls {
        let Some(written) = call.func_args else {
            continue;
        };
        if sql_table_constructor(call)
            || !written
                .iter()
                .any(|argument| matches!(argument, Expr::Str(_)))
        {
            continue;
        }
        // A failed selection is reported where the call is planned.
        let Ok((crate::storage::RoutineCallSelection::Builtin { oid, .. }, _)) =
            select_table_func_routine(
                call,
                storage,
                txid,
                arena,
                &crate::sql::eval::NoColumns,
                None,
            )
        else {
            continue;
        };
        let count = table_function_input_count(call);
        let bound = crate::sql::eval::bind_builtin_arguments(
            oid,
            &written[..count],
            call.func_argument_names,
            call.func_variadic,
            arena,
        )?;
        let coerced = crate::sql::eval::coerce_unknown_builtin_arguments(
            oid,
            bound,
            call.func_variadic,
            arena,
        )?;
        for argument in coerced {
            if let Expr::Cast {
                operand: Expr::Str(text),
                type_name,
                ..
            } = argument
                && let Some(target) = ColType::from_sql_name(type_name)
            {
                crate::sql::catalog::validate_literal_input(
                    storage,
                    txid,
                    text,
                    target.oid(),
                    arena,
                )
                .map_err(|error| crate::sql::error_position::at_subject(error, text))?;
            }
        }
    }
    Ok(())
}

fn capture_table_func_routine(
    tref: &TableRef<'_>,
    storage: &Storage,
    txid: u32,
    slot: usize,
    argument_type_oids: &[i32],
    arena: &Arena,
) -> Result<RoutineDef, SqlError> {
    let args = tref.func_args.expect("table function carries arguments");
    let args = &args[..table_function_input_count(tref)];
    storage.require_routine_execute(slot, txid)?;
    let (oid, mapping) = storage
        .routine_call_mapping(
            slot,
            tref.func_argument_names,
            args.len(),
            tref.func_variadic,
            txid,
        )
        .ok_or_else(|| srf_signature_error(tref.table))?;
    if let Some(error) = super::trigger_function_source_error(storage, slot, tref.table, txid) {
        return Err(error);
    }
    let routine = storage
        .function_for_captured_call(
            oid,
            tref.func_argument_names,
            &argument_type_oids[..args.len()],
            tref.func_variadic,
            txid,
        )
        .ok_or_else(|| srf_signature_error(tref.table))?;
    // An untyped literal converts to its parameter's type while the call is
    // analysed, so its input fails at the literal.
    for (call_index, argument) in args.iter().enumerate() {
        let Expr::Str(text) = argument else {
            continue;
        };
        if argument_type_oids[call_index] != crate::sql::types::oid::UNKNOWN {
            continue;
        }
        let Some(parameter) = routine.arguments().get(usize::from(mapping[call_index])) else {
            continue;
        };
        if let Some(target) = storage.routine_type_oid(parameter.ctype, parameter.user_type, txid) {
            crate::sql::catalog::validate_literal_input(storage, txid, text, target, arena)
                .map_err(|error| crate::sql::error_position::at_subject(error, text))?;
        }
    }
    bind_column_definitions(tref, routine, storage, txid)
}

/// `unnest` of one array returns its element type, never `record`, so it
/// takes no column definition list; PostgreSQL rejects one before looking
/// the function up. An unqualified `unnest` of several arrays is rejected
/// while parsing.
fn reject_unnest_column_definitions(tref: &TableRef<'_>) -> Result<(), SqlError> {
    let name = tref.table.rsplit('.').next().unwrap_or(tref.table);
    if !name.eq_ignore_ascii_case("unnest") || tref.func_args.is_none_or(|args| args.len() != 2) {
        return Ok(());
    }
    let Some(Expr::Call {
        source_position, ..
    }) = column_definition_list(tref)
    else {
        return Ok(());
    };
    Err(crate::sql::error_position::at_source_position(
        sql_err!(
            sqlstate::SYNTAX_ERROR,
            "a column definition list is only allowed for functions returning \"record\""
        ),
        *source_position,
    ))
}

/// The column definition list a function in FROM was written with: the
/// `__json_record_columns` call the parser keeps as its last argument.
/// Whether a function in FROM carries a column definition list.
pub(crate) fn column_definition_list_present(tref: &TableRef<'_>) -> bool {
    column_definition_list(tref).is_some()
}

fn column_definition_list<'a>(tref: &TableRef<'a>) -> Option<&'a Expr<'a>> {
    match tref.func_args?.last()? {
        definitions @ Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__json_record_columns",
            ..
        } => Some(definitions),
        _ => None,
    }
}

/// Checks a stored function's column definition list as PostgreSQL's
/// `addRangeTableEntryForFunction` does, and makes a list's columns the
/// result columns of a function returning `record`, which its body's rows
/// must then match.
fn bind_column_definitions(
    tref: &TableRef<'_>,
    mut routine: RoutineDef,
    storage: &Storage,
    txid: u32,
) -> Result<RoutineDef, SqlError> {
    let definitions = column_definition_list(tref);
    // A function returning `record` (or `SETOF record`) without OUT
    // parameters takes its columns from the list.
    let record = match routine.kind {
        crate::storage::RoutineKind::RecordFunction { .. } => true,
        crate::storage::RoutineKind::Function { result }
        | crate::storage::RoutineKind::SetFunction { result } => {
            result.ctype == ColType::Record && result.user_type.is_none()
        }
        _ => false,
    };
    let syntax = |message: &'static str| sql_err!(sqlstate::SYNTAX_ERROR, "{}", message);
    let Some(list) = definitions else {
        if record && routine.result_column_count == 0 {
            return Err(crate::sql::error_position::at_source_position(
                syntax("a column definition list is required for functions returning \"record\""),
                tref.func_source_position,
            ));
        }
        return Ok(routine);
    };
    let Expr::Call {
        args: entries,
        source_position,
        ..
    } = list
    else {
        unreachable!("column definition list is a call");
    };
    if !record || routine.result_column_count != 0 {
        let message = if routine.result_column_count != 0 {
            "a column definition list is redundant for a function with OUT parameters"
        } else {
            "a column definition list is only allowed for functions returning \"record\""
        };
        return Err(crate::sql::error_position::at_source_position(
            syntax(message),
            *source_position,
        ));
    }
    if entries.len() > routine.result_columns.len() {
        return Err(sql_err!(
            sqlstate::TOO_MANY_COLUMNS,
            "column definition lists can have at most {} entries",
            routine.result_columns.len()
        ));
    }
    for (index, entry) in entries.iter().enumerate() {
        let Expr::Call {
            name: "__json_record_column",
            args: [Expr::Str(name), Expr::Str(type_name), Expr::Int(_)],
            ..
        } = entry
        else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid column definition list entry"
            ));
        };
        if routine.result_columns[..index]
            .iter()
            .any(|column| column.name.as_str() == *name)
        {
            return Err(sql_err!(
                sqlstate::DUPLICATE_COLUMN,
                "column name \"{}\" specified more than once",
                name
            ));
        }
        let resolved = crate::sql::exec::resolve_routine_type(storage, txid, type_name)?;
        routine.result_columns[index] = crate::storage::RoutineArgumentDef {
            name: SqlName::parse(name)?,
            ctype: resolved.ctype,
            user_type: resolved.user_type,
        };
    }
    routine.result_column_count = entries.len();
    routine.kind = crate::storage::RoutineKind::RecordFunction {
        set_returning: routine.kind.is_set_returning(),
    };
    Ok(routine)
}

fn routine_composite_result(
    routine: &RoutineDef,
    storage: &Storage,
    txid: u32,
) -> Result<Option<crate::storage::TypeCreation>, SqlError> {
    let oid = storage
        .routine_function_result_oid(routine, txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "routine result type does not exist"
            )
        })?;
    Ok(match crate::storage::NamedTypeKind::from_oid(oid) {
        Some((crate::storage::NamedTypeKind::Composite, creation, false)) => Some(creation),
        _ => None,
    })
}

struct TableFunctionRows<'a> {
    // SELECT keeps each named row as a value; FROM exposes its fields.
    encoded: &'a [&'a [u8]],
    composite: Option<crate::storage::TypeCreation>,
}

/// A scalar call in FROM produces one row, even for a null result. Anonymous
/// OUT records expose their fields here; named composites are expanded later.
/// The one row a scalar function in `FROM` gives.
fn scalar_function_row<'a>(
    routine: &RoutineDef,
    value: Datum<'a>,
    arena: &'a Arena,
) -> Result<&'a [&'a [u8]], SqlError> {
    let encoded = if let Some(columns) = routine.record_result_columns() {
        if columns.len() > MAX_COLUMNS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "table function output exceeds configured column capacity"
            ));
        }
        let values = arena
            .alloc_slice_with(columns.len(), |_| Datum::Null)
            .map_err(|_| arena_full())?;
        match value {
            Datum::Record(fields) if fields.len() == columns.len() => {
                for (output, field) in values.iter_mut().zip(fields) {
                    *output = field.value;
                }
            }
            Datum::Null => {}
            _ => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "scalar function result changed its declared OUT shape"
                ));
            }
        }
        crate::sql::exec::encode_projected_pub(values, arena)?
    } else {
        crate::sql::exec::encode_projected_pub(&[value], arena)?
    };
    arena
        .alloc_slice_copy(&[encoded])
        .map(|rows| &*rows)
        .map_err(|_| arena_full())
}

/// Evaluates a table function's arguments against `columns` — an
/// outer row, for a `LATERAL func(outer.col)`.
#[allow(clippy::too_many_arguments)]
/// Where a table function is called. PostgreSQL's planner may inline a SQL
/// function only as the single function of a FROM item without `WITH
/// ORDINALITY`, which changes the context its errors report.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TableFunctionSite {
    FromItem,
    Other,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn table_func_rows_outer<'a, C: ColumnLookup<'a>>(
    tref: &'a TableRef<'a>,
    site: TableFunctionSite,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
    eval_hooks: Option<&EvalHooks<'_, 'a>>,
    invocations: Option<&super::RoutineInvocationState>,
    statement_arena: Option<&'a Arena>,
) -> Result<&'a [&'a [u8]], SqlError> {
    let produced = table_func_base_rows_outer(
        tref,
        if tref.with_ordinality {
            TableFunctionSite::Other
        } else {
            site
        },
        storage,
        txid,
        arena,
        params,
        columns,
        eval_hooks,
        invocations,
        statement_arena,
    )?;
    let rows = if let Some(creation) = produced.composite {
        // Release this declaration reader before materializing individual values.
        let width = {
            let definition = storage
                .row_type_definition(creation, txid)?
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "composite result type does not exist"
                    )
                })?;
            definition.active_field_count()
        };
        if width > MAX_COLUMNS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "table function output exceeds configured column capacity"
            ));
        }
        let catalog = super::storage_catalog(storage, arena, txid);
        let rows = arena
            .alloc_slice_with(produced.encoded.len(), |_| &[] as &[u8])
            .map_err(|_| arena_full())?;
        let values = arena
            .alloc_slice_with(width, |_| Datum::Null)
            .map_err(|_| arena_full())?;
        for (out, encoded) in rows.iter_mut().zip(produced.encoded) {
            let mut value = crate::sql::exec::decode_projected_col_record(encoded, 0, arena)?;
            if let Datum::CompositeText {
                slot,
                physical_fields,
                text,
            } = value
            {
                value = crate::sql::eval::CatalogAccess::materialize_composite(
                    &catalog,
                    slot,
                    physical_fields,
                    text,
                    arena,
                )?;
            }
            values.fill(Datum::Null);
            match value {
                Datum::Composite { slot, fields } if slot == creation && fields.len() == width => {
                    for (out, field) in values.iter_mut().zip(fields) {
                        *out = field.value;
                    }
                }
                Datum::Null => {}
                _ => {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "table function composite result changed its declared shape"
                    ));
                }
            }
            *out = crate::sql::exec::encode_projected_pub(values, arena)?;
        }
        &*rows
    } else {
        produced.encoded
    };
    if !tref.with_ordinality {
        return Ok(rows);
    }
    let def = table_func_def_outer(tref, storage, txid, arena, params, columns)?;
    let base_columns = def.n_columns - 1;
    const EMPTY: &[u8] = &[];
    let wrapped = arena
        .alloc_slice_with(rows.len(), |_| EMPTY)
        .map_err(|_| arena_full())?;
    let values = arena
        .alloc_slice_with(base_columns + 1, |_| Datum::Null)
        .map_err(|_| arena_full())?;
    for (index, row) in rows.iter().enumerate() {
        for (column, slot) in values[..base_columns].iter_mut().enumerate() {
            *slot = crate::sql::exec::decode_projected_col_record(row, column, arena)?;
        }
        values[base_columns] = Datum::Int8((index + 1) as i64);
        wrapped[index] = crate::sql::exec::encode_projected_pub(values, arena)?;
    }
    Ok(&*wrapped)
}

#[allow(clippy::too_many_arguments)]
fn table_func_base_rows_outer<'a, C: ColumnLookup<'a>>(
    tref: &'a TableRef<'a>,
    site: TableFunctionSite,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
    eval_hooks: Option<&EvalHooks<'_, 'a>>,
    invocations: Option<&super::RoutineInvocationState>,
    statement_arena: Option<&'a Arena>,
) -> Result<TableFunctionRows<'a>, SqlError> {
    let argument_catalog = super::storage_catalog(storage, arena, txid);
    let argument_hooks = EvalHooks {
        catalog: eval_hooks
            .and_then(|hooks| hooks.catalog)
            .or(Some(&argument_catalog)),
        ..eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS)
    };
    // FROM arguments require the same catalog-aware casts as SELECT values.
    let eval_hooks = Some(&argument_hooks);
    if let Some(functions) = tref.rows_from {
        return rows_from_base_rows_outer(
            functions,
            site,
            storage,
            txid,
            arena,
            params,
            columns,
            eval_hooks,
            invocations,
            statement_arena,
        )
        .map(|encoded| TableFunctionRows {
            encoded,
            composite: None,
        });
    }
    let mut composite = None;
    let encoded = super::input_progress::call(arena, || -> Result<&'a [&'a [u8]], SqlError> {
        let written_args = tref.func_args.expect("table function carries arguments");
        let (selected, builtin_oid) = if sql_table_constructor(tref) {
            (None, None)
        } else {
            let (selection, input_oids) =
                select_table_func_routine(tref, storage, txid, arena, columns, eval_hooks)?;
            match selection {
                crate::storage::RoutineCallSelection::Stored(slot) => (
                    Some((
                        slot,
                        capture_table_func_routine(
                            tref,
                            storage,
                            txid,
                            slot,
                            &input_oids[..table_function_input_count(tref)],
                            arena,
                        )?,
                    )),
                    None,
                ),
                crate::storage::RoutineCallSelection::Builtin { oid, .. } => (None, Some(oid)),
                failure @ (crate::storage::RoutineCallSelection::Ambiguous
                | crate::storage::RoutineCallSelection::WrongKind { .. }) => {
                    return Err(table_function_selection_error(
                        tref,
                        &input_oids,
                        failure,
                        storage,
                        txid,
                        arena,
                        columns,
                    ));
                }
                crate::storage::RoutineCallSelection::Absent => {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "function {}(...) does not exist",
                        tref.table
                    ));
                }
            }
        };
        let args = if let Some(oid) = builtin_oid {
            let count = table_function_input_count(tref);
            let bound = crate::sql::eval::bind_builtin_arguments(
                oid,
                &written_args[..count],
                tref.func_argument_names,
                tref.func_variadic,
                arena,
            )?;
            let bound = crate::sql::eval::coerce_unknown_builtin_arguments(
                oid,
                bound,
                tref.func_variadic,
                arena,
            )?;

            if count != written_args.len() {
                let combined = arena
                    .alloc_slice_with(bound.len() + 1, |index| {
                        if index < bound.len() {
                            bound[index]
                        } else {
                            written_args[count]
                        }
                    })
                    .map_err(|_| arena_full())?;
                &*combined
            } else {
                bound
            }
        } else if selected.is_some() {
            // A stored function's column definition list is not an input.
            &written_args[..table_function_input_count(tref)]
        } else {
            written_args
        };
        let effective_variadic = tref.func_variadic
            && builtin_oid.is_none_or(|oid| {
                crate::sql::catalog::builtin_callable_by_oid(oid)
                    .expect("selected builtin declaration")
                    .variadic_element
                    .is_some()
            });
        let eval_argument = |argument| {
            let _inputs = super::input_progress::enter();
            crate::sql::eval::eval_full(argument, arena, params, columns, &argument_hooks)
        };
        if selected.is_none() {
            if tref.table == "_pg_expandarray" {
                let call = arena
                    .alloc(Expr::Call {
                        kind: crate::sql::ast::CallKind::Routine,
                        name: "information_schema._pg_expandarray",
                        bound_oid: None,
                        bound_strict: None,
                        source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                        args,
                        argument_names: &[],
                        variadic: effective_variadic,
                        star: false,
                        distinct: false,
                        order_by: &[],
                        over: None,
                        filter: None,
                    })
                    .map_err(|_| arena_full())?;
                return with_bound_srf_inputs(
                    &argument_catalog,
                    call,
                    arena,
                    params,
                    columns,
                    &argument_hooks,
                    |bound, inputs| {
                        let count = srf_count(
                            &argument_catalog,
                            bound,
                            arena,
                            inputs,
                            columns,
                            &argument_hooks,
                        )?;
                        let rows = arena
                            .alloc_slice_with(count, |_| &[][..])
                            .map_err(|_| arena_full())?;
                        for (offset, output) in rows.iter_mut().enumerate() {
                            let hooks = EvalHooks {
                                srf_index: Some(offset + 1),
                                ..argument_hooks
                            };
                            let Datum::Record(fields) =
                                eval_full(bound, arena, inputs, columns, &hooks)?
                            else {
                                return Err(sql_err!(
                                    sqlstate::INTERNAL_ERROR,
                                    "array expansion did not produce its declared record"
                                ));
                            };
                            *output = crate::sql::exec::encode_projected_pub(
                                &[fields[0].value, fields[1].value],
                                arena,
                            )?;
                        }
                        Ok(&*rows)
                    },
                );
            }
            if is_event_trigger_introspection(tref.table) {
                return event_trigger_rows(tref.table, args, storage, txid, arena);
            }
            if let Some(versions) = available_extensions_function(tref.table) {
                require_no_arguments(tref.table, args)?;
                let values = crate::sql::catalog::available_extension_function_rows(
                    storage, txid, versions, arena,
                )?;
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(values.len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (output, values) in rows.iter_mut().zip(values) {
                    *output = crate::sql::exec::encode_projected_pub(values, arena)?;
                }
                return Ok(rows);
            }
            if tref.table.eq_ignore_ascii_case("pg_listening_channels") {
                require_no_arguments(tref.table, args)?;
                let pid = storage.current_connection_id();
                let count = storage.listening_channel_count(pid);
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(count, |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (index, output) in rows.iter_mut().enumerate() {
                    let channel = storage.listening_channel_at(pid, index).ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "listening-channel registry changed during scan"
                        )
                    })?;
                    let channel = arena
                        .alloc_str(channel.as_str())
                        .map_err(|_| arena_full())?;
                    *output =
                        crate::sql::exec::encode_projected_pub(&[Datum::Text(channel)], arena)?;
                }
                return Ok(rows);
            }
            if tref.table.eq_ignore_ascii_case("pg_cursor") {
                require_no_arguments(tref.table, args)?;
                return crate::sql::cursor::with_active(|pool| {
                    let count = pool.map_or(0, crate::sql::cursor::CursorPool::len);
                    const EMPTY: &[u8] = &[];
                    let rows = arena
                        .alloc_slice_with(count, |_| EMPTY)
                        .map_err(|_| arena_full())?;
                    if let Some(pool) = pool {
                        let mut index = 0usize;
                        let mut error = None;
                        pool.visit(|cursor| {
                            if error.is_some() {
                                return;
                            }
                            let values = [
                                Datum::Text(cursor.name),
                                Datum::Text(cursor.statement),
                                Datum::Bool(cursor.holdable),
                                Datum::Bool(cursor.binary),
                                Datum::Bool(cursor.scrollable),
                                Datum::Timestamptz(cursor.created_at),
                            ];
                            match crate::sql::exec::encode_projected_pub(&values, arena) {
                                Ok(encoded) => {
                                    rows[index] = encoded;
                                    index += 1;
                                }
                                Err(found) => error = Some(found),
                            }
                        });
                        if let Some(error) = error {
                            return Err(error);
                        }
                    }
                    Ok(&*rows)
                });
            }
            if tref.table.eq_ignore_ascii_case("parse_ident") {
                if !(1..=2).contains(&args.len()) || effective_variadic {
                    return Err(srf_signature_error(tref.table));
                }
                let hooks = eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS);
                let value = crate::sql::eval::funcs::string::dispatch(
                    tref.table, args, false, false, arena, params, columns, &hooks,
                )
                .ok_or_else(|| srf_signature_error(tref.table))??;
                let encoded = crate::sql::exec::encode_projected_pub(&[value], arena)?;
                return arena
                    .alloc_slice_with(1, |_| encoded)
                    .map(|rows| &*rows)
                    .map_err(|_| arena_full());
            }
            if tref.table.eq_ignore_ascii_case("pg_input_error_info") {
                if args.len() != 2 || effective_variadic {
                    return Err(srf_signature_error(tref.table));
                }
                let input = match eval_argument(args[0])? {
                    Datum::Text(value) | Datum::Bpchar(value) => value,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let type_name = match eval_argument(args[1])? {
                    Datum::Text(value) | Datum::Bpchar(value) => value,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let catalog = super::storage_catalog(storage, arena, txid);
                let hooks = EvalHooks {
                    catalog: Some(&catalog),
                    ..eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS)
                };
                let error = crate::sql::eval::input_error(input, type_name, arena, &hooks)?;
                let values = if let Some(error) = error {
                    [
                        Datum::Text(error.message),
                        error.detail.map_or(Datum::Null, Datum::Text),
                        error.hint.map_or(Datum::Null, Datum::Text),
                        Datum::Text(
                            arena
                                .alloc_str(error.sqlstate.as_str())
                                .map_err(|_| arena_full())?,
                        ),
                    ]
                } else {
                    [Datum::Null; 4]
                };
                let encoded = crate::sql::exec::encode_projected_pub(&values, arena)?;
                return arena
                    .alloc_slice_with(1, |_| encoded)
                    .map(|rows| &*rows)
                    .map_err(|_| arena_full());
            }
            if is_object_address_record_function(tref.table) {
                let catalog = super::storage_catalog(storage, arena, txid);
                let hooks = EvalHooks {
                    catalog: Some(&catalog),
                    ..eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS)
                };
                let value = crate::sql::eval::funcs::system::dispatch(
                    tref.table, args, false, arena, params, columns, &hooks,
                )
                .ok_or_else(|| srf_signature_error(tref.table))??;
                let field_count = if tref.table.eq_ignore_ascii_case("pg_identify_object") {
                    4
                } else {
                    3
                };
                let mut values = [Datum::Null; 4];
                match value {
                    Datum::Record(fields) => {
                        if fields.len() != field_count {
                            return Err(sql_err!(
                                sqlstate::INTERNAL_ERROR,
                                "catalog object function returned an invalid record"
                            ));
                        }
                        for (output, field) in values.iter_mut().zip(fields) {
                            *output = field.value;
                        }
                    }
                    Datum::Null => {}
                    _ => {
                        return Err(sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "catalog object function returned a non-record value"
                        ));
                    }
                }
                let encoded =
                    crate::sql::exec::encode_projected_pub(&values[..field_count], arena)?;
                return arena
                    .alloc_slice_with(1, |_| encoded)
                    .map(|rows| &*rows)
                    .map_err(|_| arena_full());
            }
            if tref.table.eq_ignore_ascii_case("pg_partition_tree") {
                if args.len() != 1 {
                    return Err(srf_signature_error(tref.table));
                }
                let tree = partition_tree_rows(eval_argument(args[0])?, storage, txid, arena)?;
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(tree.len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (row, values) in rows.iter_mut().zip(tree) {
                    *row = crate::sql::exec::encode_projected_pub(values, arena)?;
                }
                return Ok(&*rows);
            }
            if tref.table.eq_ignore_ascii_case("pg_partition_ancestors") {
                if args.len() != 1 {
                    return Err(srf_signature_error(tref.table));
                }
                let values =
                    partition_ancestor_values(eval_argument(args[0])?, storage, txid, arena)?;
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(values.len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (row, value) in rows.iter_mut().zip(values) {
                    *row = crate::sql::exec::encode_projected_pub(
                        core::slice::from_ref(value),
                        arena,
                    )?;
                }
                return Ok(&*rows);
            }
            if tref.table.eq_ignore_ascii_case("pg_snapshot_xip")
                || tref.table.eq_ignore_ascii_case("txid_snapshot_xip")
            {
                if args.len() != 1 {
                    return Err(srf_signature_error(tref.table));
                }
                let legacy = tref.table.eq_ignore_ascii_case("txid_snapshot_xip");
                let snapshot = match eval_argument(args[0])? {
                    Datum::Snapshot {
                        value,
                        legacy: actual,
                    } if actual == legacy => value,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(tref.table)),
                };
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(snapshot.xip().len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (row, transaction_id) in rows.iter_mut().zip(snapshot.xip()) {
                    let value = if legacy {
                        Datum::Int8(i64::try_from(transaction_id).map_err(|_| {
                            sql_err!(sqlstate::NUMERIC_OUT_OF_RANGE, "bigint out of range")
                        })?)
                    } else {
                        Datum::Xid8(transaction_id)
                    };
                    *row = crate::sql::exec::encode_projected_pub(&[value], arena)?;
                }
                return Ok(&*rows);
            }
            if tref.table.eq_ignore_ascii_case("json_table") {
                let catalog = super::storage_catalog(storage, arena, txid);
                let hooks = EvalHooks {
                    catalog: Some(&catalog),
                    ..eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS)
                };
                return json_table_rows(args, arena, params, columns, &hooks);
            }
            if tref.table.eq_ignore_ascii_case("xmltable") {
                let catalog = super::storage_catalog(storage, arena, txid);
                let hooks = EvalHooks {
                    catalog: Some(&catalog),
                    ..eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS)
                };
                return xml_table_rows(args, arena, params, columns, &hooks);
            }
            if matches!(
                tref.table,
                "json_populate_record"
                    | "jsonb_populate_record"
                    | "json_populate_recordset"
                    | "jsonb_populate_recordset"
            ) {
                let catalog = super::storage_catalog(storage, arena, txid);
                let hooks = EvalHooks {
                    catalog: Some(&catalog),
                    ..eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS)
                };
                return populate_record_rows(tref.table, args, arena, params, columns, &hooks);
            }
            if matches!(
                tref.table,
                "json_to_record" | "jsonb_to_record" | "json_to_recordset" | "jsonb_to_recordset"
            ) {
                let catalog = super::storage_catalog(storage, arena, txid);
                let hooks = EvalHooks {
                    catalog: Some(&catalog),
                    ..eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS)
                };
                return json_to_record_rows(
                    tref.table, args, storage, txid, arena, params, columns, &hooks,
                );
            }
            if is_logical_slot_record_function(tref.table) {
                let hooks = eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS);
                let value = crate::sql::logical_replication::dispatch(
                    tref.table, args, false, arena, params, columns, &hooks,
                )
                .ok_or_else(|| srf_signature_error(tref.table))??;
                let values = match value {
                    Datum::Record(fields) if fields.len() == 2 => {
                        [fields[0].value, fields[1].value]
                    }
                    Datum::Null => [Datum::Null, Datum::Null],
                    _ => {
                        return Err(sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "logical slot function returned an invalid record"
                        ));
                    }
                };
                let encoded = crate::sql::exec::encode_projected_pub(&values, arena)?;
                let rows = arena
                    .alloc_slice_with(1, |_| encoded)
                    .map_err(|_| arena_full())?;
                return Ok(&*rows);
            }
            if tref.table.eq_ignore_ascii_case("pg_get_publication_tables") {
                let evaluated = evaluate_publication_arguments_with(
                    args,
                    effective_variadic,
                    arena,
                    eval_argument,
                )?;
                return publication_table_rows(storage, txid, arena, evaluated);
            }
            if tref.table.eq_ignore_ascii_case("ts_stat") {
                if !(1..=2).contains(&args.len()) {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "function ts_stat(...) does not exist"
                    ));
                }
                let source = match eval_argument(args[0])? {
                    Datum::Null => return Ok(&[]),
                    Datum::Text(source) | Datum::Bpchar(source) => source,
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let mut selected_weights = 0b1111u8;
                if args.len() == 2 {
                    let weights = match eval_argument(args[1])? {
                        Datum::Null => return Ok(&[]),
                        Datum::Text(weights) | Datum::Bpchar(weights) => weights,
                        _ => return Err(srf_signature_error(tref.table)),
                    };
                    selected_weights = 0;
                    for weight in weights.bytes() {
                        selected_weights |= match weight {
                            b'A' => 1 << 3,
                            b'B' => 1 << 2,
                            b'C' => 1 << 1,
                            b'D' => 1,
                            _ => {
                                return Err(sql_err!(
                                    sqlstate::INVALID_PARAMETER_VALUE,
                                    "unrecognized weight: \"{}\"",
                                    weight as char
                                ));
                            }
                        };
                    }
                }
                let query = crate::sql::parser::parse_query(source, arena)?;
                let routine_query = super::RoutineQuery::Select(query);
                #[derive(Clone, Copy)]
                struct Statistic<'a> {
                    word: &'a str,
                    documents: i32,
                    entries: i32,
                }
                let mut statistics: crate::mem::arena::ArenaList<'_, Statistic<'_>> =
                    crate::mem::arena::ArenaList::new(arena);
                super::execute_routine_query(
                    &routine_query,
                    storage,
                    txid,
                    arena,
                    &[],
                    false,
                    &mut |row| {
                        if row.len() != 1 {
                            return Err(sql_err!(
                                sqlstate::DATATYPE_MISMATCH,
                                "ts_stat query must return one tsvector column"
                            ));
                        }
                        let vector = match row[0] {
                            Datum::Null => return Ok(()),
                            Datum::TsVector(vector) => vector,
                            _ => {
                                return Err(sql_err!(
                                    sqlstate::DATATYPE_MISMATCH,
                                    "ts_stat query must return one tsvector column"
                                ));
                            }
                        };
                        let parsed = crate::sql::full_text::parse_vector(vector.as_str(), arena)?;
                        for lexeme_index in 0..parsed.lexeme_count() {
                            let (word, positions) =
                                parsed.lexeme(lexeme_index).expect("vector index");
                            let occurrences = if positions.is_empty() {
                                i32::from(selected_weights & 1 != 0)
                            } else {
                                positions
                                    .iter()
                                    .filter(|position| {
                                        selected_weights & (1 << position.weight) != 0
                                    })
                                    .count() as i32
                            };
                            if occurrences == 0 {
                                continue;
                            }
                            let slot = match statistics
                                .borrowed_slice()
                                .iter()
                                .position(|candidate| candidate.word == word)
                            {
                                Some(slot) => slot,
                                None => {
                                    statistics
                                        .push(Statistic {
                                            word: arena
                                                .alloc_str(word)
                                                .map_err(|_| arena_full())?,
                                            documents: 0,
                                            entries: 0,
                                        })
                                        .map_err(|_| arena_full())?;
                                    statistics.len() - 1
                                }
                            };
                            let statistic =
                                &mut statistics.as_mut_slice().map_err(|_| arena_full())?[slot];
                            statistic.documents = statistic.documents.saturating_add(1);
                            statistic.entries = statistic.entries.saturating_add(occurrences);
                        }
                        Ok(())
                    },
                )?;
                statistics
                    .as_mut_slice()
                    .map_err(|_| arena_full())?
                    .sort_unstable_by(|left, right| right.word.cmp(left.word));
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(statistics.len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (statistic, row) in statistics.as_slice().iter().zip(rows.iter_mut()) {
                    *row = crate::sql::exec::encode_projected_pub(
                        &[
                            Datum::Text(statistic.word),
                            Datum::Int4(statistic.documents),
                            Datum::Int4(statistic.entries),
                        ],
                        arena,
                    )?;
                }
                return Ok(&*rows);
            }
            if tref.table.eq_ignore_ascii_case("ts_debug") {
                if !(1..=2).contains(&args.len()) {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "function ts_debug(...) does not exist"
                    ));
                }
                let catalog = super::storage_catalog(storage, arena, txid);
                let (configuration, document_index) = if args.len() == 2 {
                    (eval_argument(args[0])?, 1)
                } else {
                    let setting = crate::sql::eval::funcs::system::session_setting(
                        "default_text_search_config",
                    )
                    .unwrap_or_else(|| StackStr::from_str("pg_catalog.english"));
                    (
                        Datum::Text(
                            arena
                                .alloc_str(setting.as_str())
                                .map_err(|_| arena_full())?,
                        ),
                        0,
                    )
                };
                let configuration_oid = match configuration {
                    Datum::Null => return Ok(&[]),
                    Datum::RegObject {
                        type_oid,
                        referenced_oid,
                        ..
                    } if type_oid == crate::sql::types::oid::REGCONFIG => referenced_oid,
                    Datum::Text(name) | Datum::Bpchar(name) => {
                        let (schema, name) =
                            name.rsplit_once('.')
                                .map_or((None, name), |(schema, name)| {
                                    (Some(schema.trim_matches('"')), name.trim_matches('"'))
                                });
                        crate::sql::eval::CatalogAccess::resolve_text_search_configuration(
                            &catalog, schema, name,
                        )
                        .ok_or_else(|| {
                            sql_err!(
                                sqlstate::UNDEFINED_OBJECT,
                                "text search configuration does not exist"
                            )
                        })?
                    }
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let configuration_slot = storage
                    .text_search_slot_by_oid(
                        crate::sql::ast::TextSearchObjectKind::Configuration,
                        configuration_oid,
                        txid,
                    )
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_OBJECT,
                            "text search configuration does not exist"
                        )
                    })?;
                let crate::storage::TextSearchDefinition::Configuration { mappings, .. } = storage
                    .text_search_object(configuration_slot)
                    .definition_for(txid)
                else {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "invalid text-search configuration catalog entry"
                    ));
                };
                let document = match eval_argument(args[document_index])? {
                    Datum::Null => return Ok(&[]),
                    Datum::Text(document) | Datum::Bpchar(document) => document,
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let tokens = crate::sql::full_text::parse_document(document, arena)?;
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(tokens.len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (token, row) in tokens.iter().zip(rows.iter_mut()) {
                    let token_index = usize::from(token.kind.saturating_sub(1));
                    let mapping_count = usize::from(mappings.counts[token_index]);
                    let mut dictionaries =
                        [Datum::Null; crate::storage::TEXT_SEARCH_DICTIONARIES_PER_TOKEN];
                    let mut selected = Datum::Null;
                    let mut lexemes = Datum::Null;
                    for (index, dictionary_oid) in mappings.dictionaries[token_index]
                        [..mapping_count]
                        .iter()
                        .enumerate()
                    {
                        let dictionary_name =
                            crate::sql::eval::CatalogAccess::text_search_dictionary_name(
                                &catalog,
                                *dictionary_oid,
                            )
                            .ok_or_else(|| {
                                sql_err!(
                                    sqlstate::INTERNAL_ERROR,
                                    "text-search mapping dictionary is missing"
                                )
                            })?;
                        let dictionary_name = arena
                            .alloc_str(dictionary_name.as_str())
                            .map_err(|_| arena_full())?;
                        let dictionary = Datum::RegObject {
                            type_oid: crate::sql::types::oid::REGDICTIONARY,
                            referenced_oid: *dictionary_oid,
                            name: dictionary_name,
                        };
                        dictionaries[index] = dictionary;
                        match crate::sql::eval::CatalogAccess::lexize_text_search_dictionary(
                            &catalog,
                            *dictionary_oid,
                            token.text,
                            arena,
                        )? {
                            crate::sql::full_text::TextSearchLexeme::Unmapped => {}
                            crate::sql::full_text::TextSearchLexeme::StopWord => {
                                selected = dictionary;
                                lexemes = Datum::Array {
                                    element: crate::sql::types::ArrElem::Text,
                                    raw: crate::sql::array::build(&[], arena)?,
                                };
                                break;
                            }
                            crate::sql::full_text::TextSearchLexeme::Lexeme(value) => {
                                selected = dictionary;
                                lexemes = Datum::Array {
                                    element: crate::sql::types::ArrElem::Text,
                                    raw: crate::sql::array::build(&[Datum::Text(value)], arena)?,
                                };
                                break;
                            }
                        }
                    }
                    let (alias, description) = crate::sql::full_text::TOKEN_TYPES[token_index];
                    let values = [
                        Datum::Text(alias),
                        Datum::Text(description),
                        Datum::Text(token.text),
                        Datum::Array {
                            element: crate::sql::types::ArrElem::Regdictionary,
                            raw: crate::sql::array::build(&dictionaries[..mapping_count], arena)?,
                        },
                        selected,
                        lexemes,
                    ];
                    *row = crate::sql::exec::encode_projected_pub(&values, arena)?;
                }
                return Ok(&*rows);
            }
            if tref.table.eq_ignore_ascii_case("ts_parse")
                || tref.table.eq_ignore_ascii_case("ts_token_type")
            {
                let expected = if tref.table.eq_ignore_ascii_case("ts_parse") {
                    2
                } else {
                    1
                };
                if args.len() != expected {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "function {}(...) does not exist",
                        tref.table
                    ));
                }
                let parser = eval_argument(args[0])?;
                let parser_slot = match parser {
                    Datum::Null => return Ok(&[]),
                    Datum::Oid(oid) => storage.text_search_slot_by_oid(
                        crate::sql::ast::TextSearchObjectKind::Parser,
                        i32::try_from(oid).map_err(|_| srf_signature_error(tref.table))?,
                        txid,
                    ),
                    Datum::Int4(oid) => storage.text_search_slot_by_oid(
                        crate::sql::ast::TextSearchObjectKind::Parser,
                        oid,
                        txid,
                    ),
                    Datum::Text(name) | Datum::Bpchar(name) => {
                        let (schema, name) =
                            name.rsplit_once('.')
                                .map_or((None, name), |(schema, name)| {
                                    (Some(schema.trim_matches('"')), name.trim_matches('"'))
                                });
                        storage.text_search_slot_on_path(
                            crate::sql::ast::TextSearchObjectKind::Parser,
                            schema,
                            name,
                            txid,
                        )
                    }
                    _ => return Err(srf_signature_error(tref.table)),
                }
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "text search parser does not exist"
                    )
                })?;
                let _definition = storage.text_search_object(parser_slot).definition_for(txid);
                const EMPTY: &[u8] = &[];
                if tref.table.eq_ignore_ascii_case("ts_token_type") {
                    let rows = arena
                        .alloc_slice_with(crate::sql::full_text::TOKEN_TYPES.len(), |_| EMPTY)
                        .map_err(|_| arena_full())?;
                    for (index, row) in rows.iter_mut().enumerate() {
                        let (alias, description) = crate::sql::full_text::TOKEN_TYPES[index];
                        *row = crate::sql::exec::encode_projected_pub(
                            &[
                                Datum::Int4((index + 1) as i32),
                                Datum::Text(alias),
                                Datum::Text(description),
                            ],
                            arena,
                        )?;
                    }
                    return Ok(&*rows);
                }
                let document = match eval_argument(args[1])? {
                    Datum::Null => return Ok(&[]),
                    Datum::Text(document) | Datum::Bpchar(document) => document,
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let tokens = crate::sql::full_text::parse_document(document, arena)?;
                let rows = arena
                    .alloc_slice_with(tokens.len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (token, row) in tokens.iter().zip(rows.iter_mut()) {
                    *row = crate::sql::exec::encode_projected_pub(
                        &[Datum::Int4(i32::from(token.kind)), Datum::Text(token.text)],
                        arena,
                    )?;
                }
                return Ok(&*rows);
            }
            if tref.table.eq_ignore_ascii_case("pg_get_sequence_data") {
                if args.len() != 1 {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "pg_get_sequence_data(...) argument count"
                    ));
                }
                let Some(oid) = crate::sql::eval::sequence_data_oid(eval_argument(args[0])?)?
                else {
                    return Ok(&[]);
                };
                let Some((last_value, is_called)) =
                    crate::sql::catalog::sequence_state_by_oid(storage, oid, txid)
                else {
                    return Ok(&[]);
                };
                let encoded = crate::sql::exec::encode_projected_pub(
                    &[Datum::Int8(last_value), Datum::Bool(is_called)],
                    arena,
                )?;
                return arena
                    .alloc_slice_copy(&[encoded])
                    .map(|rows| &*rows)
                    .map_err(|_| arena_full());
            }
            if tref.table.eq_ignore_ascii_case("aclexplode") {
                if args.len() != 1 {
                    return Err(srf_signature_error(tref.table));
                }
                let catalog = super::storage_catalog(storage, arena, txid);
                let hooks = EvalHooks {
                    catalog: Some(&catalog),
                    ..eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS)
                };
                let raw = match eval_full(args[0], arena, params, columns, &hooks)? {
                    Datum::Array {
                        element: crate::sql::types::ArrElem::AclItem,
                        raw,
                    } => raw,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let count = crate::sql::acl::explode_count(raw)?;
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(count, |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (index, slot) in rows.iter_mut().enumerate() {
                    let value = crate::sql::acl::explode_at(raw, index, &catalog, arena)?
                        .expect("ACL count fixes every expansion index");
                    *slot = crate::sql::exec::encode_projected_pub(
                        &[
                            Datum::Oid(value.grantor),
                            Datum::Oid(value.grantee),
                            Datum::Text(value.privilege),
                            Datum::Bool(value.grantable),
                        ],
                        arena,
                    )?;
                }
                return Ok(&*rows);
            }
            // pg_options_to_table(text[]): split each `name=value` option into the
            // two catalog columns used by pg_dump for FDW and per-column options.
            if tref.table.eq_ignore_ascii_case("pg_options_to_table") {
                if args.len() != 1 {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "pg_options_to_table(...) argument count"
                    ));
                }
                let raw = match eval_argument(args[0])? {
                    Datum::Array {
                        element: crate::sql::types::ArrElem::Text,
                        raw,
                    } => raw,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let count = crate::sql::array::len(raw);
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(count, |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (slot, source) in rows.iter_mut().zip(crate::sql::array::elements(
                    raw,
                    crate::sql::types::ArrElem::Text,
                )) {
                    let option = match source {
                        Datum::Text(option) => option,
                        Datum::Null => {
                            return Err(sql_err!(
                                sqlstate::NULL_VALUE_NOT_ALLOWED,
                                "null array element not allowed in this context"
                            ));
                        }
                        _ => return Err(srf_signature_error(tref.table)),
                    };
                    let (name, value) = match option.split_once('=') {
                        Some((name, value)) => (Datum::Text(name), Datum::Text(value)),
                        None => (Datum::Text(option), Datum::Null),
                    };
                    *slot = crate::sql::exec::encode_projected_pub(&[name, value], arena)?;
                }
                return Ok(&*rows);
            }
            // json_each / jsonb_each[_text]: one (key, value) row per object member.
            if is_json_each_name(tref.table) {
                let jsonb = tref.table.eq_ignore_ascii_case("jsonb_each")
                    || tref.table.eq_ignore_ascii_case("jsonb_each_text");
                let document = eval_argument(args[0])?;
                crate::sql::eval::funcs::json::check_json_family(tref.table, &document)?;
                let text = match crate::sql::eval::text_view(document) {
                    Datum::Json { text, .. } => text,
                    Datum::Text(s) => s,
                    Datum::Null => return Ok(&[]),
                    _ => {
                        return Err(crate::sql::json::each_error(
                            tref.table,
                            jsonb,
                            crate::sql::json::Kind::Scalar,
                        ));
                    }
                };
                let pairs = crate::sql::eval::json_each_pairs(tref.table, text, arena)?;
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(pairs.len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (slot, (key, value)) in rows.iter_mut().zip(pairs.iter()) {
                    *slot =
                        crate::sql::exec::encode_projected_pub(&[Datum::Text(key), *value], arena)?;
                }
                return Ok(&*rows);
            }
            // string_to_table(string, delimiter [, null_string]): one text row per
            // piece. A NULL delimiter splits into characters and a piece equal to
            // null_string is NULL, both as `string_to_array` has it — the split rule
            // itself is shared, so the two cannot drift apart.
            if tref.table.eq_ignore_ascii_case("string_to_table") {
                if !(2..=3).contains(&args.len()) {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "function string_to_table(...) with {} arguments does not exist",
                        args.len()
                    ));
                }
                let evaluate = |i: usize| eval_argument(args[i]).map(crate::sql::eval::text_view);
                let source = match evaluate(0)? {
                    Datum::Text(s) => s,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let delimiter = match evaluate(1)? {
                    Datum::Text(d) => Some(d),
                    Datum::Null => None,
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let null_string = if args.len() == 3 {
                    match evaluate(2)? {
                        Datum::Text(t) => Some(t),
                        Datum::Null => None,
                        _ => return Err(srf_signature_error(tref.table)),
                    }
                } else {
                    None
                };
                let n = crate::sql::eval::count_split_pieces(source, delimiter)?;
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(n, |_| EMPTY)
                    .map_err(|_| arena_full())?;
                crate::sql::eval::for_each_split_piece(source, delimiter, |piece, index| {
                    let value = if null_string == Some(piece) {
                        Datum::Null
                    } else {
                        Datum::Text(piece)
                    };
                    rows[index] = crate::sql::exec::encode_projected_pub(&[value], arena)?;
                    Ok(())
                })?;
                return Ok(&*rows);
            }
            // regexp_split_to_table(string, pattern [, flags]): one text row per piece.
            if tref.table == "regexp_split_to_table" {
                if !(2..=3).contains(&args.len()) {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "regexp_split_to_table(...) argument count"
                    ));
                }
                let (src, pat) = match (
                    crate::sql::eval::text_view(eval_argument(args[0])?),
                    crate::sql::eval::text_view(eval_argument(args[1])?),
                ) {
                    (Datum::Text(s), Datum::Text(p)) => (s, p),
                    (Datum::Null, _) | (_, Datum::Null) => return Ok(&[]),
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let parsed = if args.len() == 3 {
                    match crate::sql::eval::text_view(eval_argument(args[2])?) {
                        Datum::Text(f) => crate::sql::eval::regexp_options(f)?,
                        Datum::Null => return Ok(&[]),
                        _ => return Err(srf_signature_error(tref.table)),
                    }
                } else {
                    crate::sql::eval::regexp_options("")?
                };
                if parsed.global {
                    return Err(sql_err!(
                        sqlstate::INVALID_PARAMETER_VALUE,
                        "regexp_split_to_table() does not support the \"global\" option"
                    ));
                }
                let n = crate::sql::eval::regex_split_count_pub(src, pat, parsed.options)?;
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(n, |_| EMPTY)
                    .map_err(|_| arena_full())?;
                crate::sql::eval::for_each_regex_split(
                    src,
                    pat,
                    parsed.options,
                    |piece, index| {
                        rows[index] =
                            crate::sql::exec::encode_projected_pub(&[Datum::Text(piece)], arena)?;
                        Ok(())
                    },
                )?;
                return Ok(&*rows);
            }
            // generate_subscripts(array, dim [, reverse]): declared indices along one
            // dimension, including non-default lower bounds.
            if tref.table.eq_ignore_ascii_case("generate_subscripts") {
                if !(2..=3).contains(&args.len()) {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "generate_subscripts(...) argument count"
                    ));
                }
                let input = match crate::sql::eval::text_view(eval_argument(args[0])?) {
                    Datum::Null => return Ok(&[]),
                    value => crate::sql::array::Input::from_datum(value)
                        .ok_or_else(|| srf_signature_error(tref.table))?,
                };
                let dim = match crate::sql::eval::text_view(eval_argument(args[1])?) {
                    Datum::Int4(v) => v as i64,
                    Datum::Int8(v) => v,
                    Datum::Null => return Ok(&[]),
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let reverse = if args.len() == 3 {
                    match eval_argument(args[2])? {
                        Datum::Bool(reverse) => reverse,
                        Datum::Null => return Ok(&[]),
                        _ => return Err(srf_signature_error(tref.table)),
                    }
                } else {
                    false
                };
                let dimension = usize::try_from(dim).ok().and_then(|dim| dim.checked_sub(1));
                let Some((count, lower, upper)) = (match dimension {
                    Some(dimension) => input.bounds(dimension)?,
                    None => None,
                }) else {
                    return Ok(&[]);
                };
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(count, |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (i, slot) in rows.iter_mut().enumerate() {
                    let offset = i32::try_from(i).expect("array dimension fits i32");
                    let subscript = if reverse {
                        upper - offset
                    } else {
                        lower + offset
                    };
                    *slot =
                        crate::sql::exec::encode_projected_pub(&[Datum::Int4(subscript)], arena)?;
                }
                return Ok(&*rows);
            }
            // regexp_matches(string, pattern [, flags]): one row per match, each a
            // text[] of the capture groups (or the whole match when there are no groups).
            if tref.table == "regexp_matches" {
                if !(2..=3).contains(&args.len()) {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "regexp_matches(...) argument count"
                    ));
                }
                let string = crate::sql::eval::text_view(eval_argument(args[0])?);
                let pattern = crate::sql::eval::text_view(eval_argument(args[1])?);
                let (string, pattern) = match (string, pattern) {
                    (Datum::Text(string), Datum::Text(pattern)) => (string, pattern),
                    (Datum::Null, _) | (_, Datum::Null) => return Ok(&[]),
                    _ => return Err(srf_signature_error(tref.table)),
                };
                let flags = if args.len() == 3 {
                    match crate::sql::eval::text_view(eval_argument(args[2])?) {
                        Datum::Text(f) => f,
                        Datum::Null => return Ok(&[]),
                        _ => return Err(srf_signature_error(tref.table)),
                    }
                } else {
                    ""
                };
                let parsed = crate::sql::eval::regexp_options(flags)?;
                // Collect each match's encoded text[] row.
                let mut rows: ArenaList<'a, &'a [u8]> = ArenaList::new(arena);
                let mut spans = [(-1i64, -1i64); crate::sql::regex::MAX_GROUPS];
                let mut from = 0usize;
                while let Some(((mstart, mend), ng)) =
                    crate::sql::regex::find_captures_with_options(
                        pattern,
                        string,
                        from,
                        parsed.options,
                        &mut spans,
                    )?
                {
                    let arr = crate::sql::eval::regexp_match_array(
                        string,
                        (mstart, mend),
                        &spans[..ng],
                        arena,
                    )?;
                    rows.push(crate::sql::exec::encode_projected_pub(&[arr], arena)?)
                        .map_err(|_| arena_full())?;
                    if !parsed.global {
                        break;
                    }
                    let Some(next) = crate::sql::regex::next_match_from(string, mstart, mend)
                    else {
                        break;
                    };
                    from = next;
                }
                return Ok(rows.as_slice());
            }
            // jsonb_object_keys(obj) / json_object_keys(obj): one text row per key.
            if tref.table.eq_ignore_ascii_case("jsonb_object_keys")
                || tref.table.eq_ignore_ascii_case("json_object_keys")
            {
                let jsonb = tref.table.eq_ignore_ascii_case("jsonb_object_keys");
                let document = eval_argument(args[0])?;
                crate::sql::eval::funcs::json::check_json_family(tref.table, &document)?;
                let text = match crate::sql::eval::text_view(document) {
                    Datum::Json { text, .. } => text,
                    Datum::Text(s) => s,
                    Datum::Null => return Ok(&[]),
                    _ => {
                        return Err(crate::sql::json::object_keys_error(
                            tref.table,
                            crate::sql::json::Kind::Scalar,
                        ));
                    }
                };
                let kind = crate::sql::json::container_kind(text)?;
                if kind != crate::sql::json::Kind::Object {
                    return Err(crate::sql::json::object_keys_error(tref.table, kind));
                }
                const EMPTY: &[u8] = &[];
                // jsonb: normalized/sorted keys; json: source order with duplicates.
                if jsonb {
                    let crate::sql::json::Json::Object(members) =
                        crate::sql::json::parse(text, arena)?
                    else {
                        return Err(crate::sql::json::object_keys_error(tref.table, kind));
                    };
                    let rows = arena
                        .alloc_slice_with(members.len(), |_| EMPTY)
                        .map_err(|_| arena_full())?;
                    for (slot, (key, _)) in rows.iter_mut().zip(members.iter()) {
                        *slot = crate::sql::exec::encode_projected_pub(&[Datum::Text(key)], arena)?;
                    }
                    return Ok(&*rows);
                }
                let members = crate::sql::json::object_members_source(text, arena)?;
                let rows = arena
                    .alloc_slice_with(members.len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (slot, (key, _)) in rows.iter_mut().zip(members.iter()) {
                    *slot = crate::sql::exec::encode_projected_pub(&[Datum::Text(key)], arena)?;
                }
                return Ok(&*rows);
            }
            if tref.table.eq_ignore_ascii_case("jsonb_path_query")
                || tref.table.eq_ignore_ascii_case("jsonb_path_query_tz")
            {
                if !(2..=4).contains(&args.len()) {
                    return Err(srf_signature_error(tref.table));
                }
                let target = eval_argument(args[0])?;
                let path = eval_argument(args[1])?;
                let variables = if args.len() >= 3 {
                    Some(eval_argument(args[2])?)
                } else {
                    None
                };
                let silent = if args.len() == 4 {
                    Some(eval_argument(args[3])?)
                } else {
                    None
                };
                let Some(values) = crate::sql::eval::funcs::json::path_query_values(
                    target,
                    path,
                    variables,
                    silent,
                    tref.table.ends_with("_tz"),
                    arena,
                )?
                else {
                    return Ok(&[]);
                };
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(values.len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (slot, value) in rows.iter_mut().zip(values) {
                    let datum = Datum::Json {
                        text: crate::sql::eval::json_to_text_pub(value, arena)?,
                        jsonb: true,
                    };
                    *slot = crate::sql::exec::encode_projected_pub(&[datum], arena)?;
                }
                return Ok(&*rows);
            }
            // jsonb_array_elements / json_array_elements[_text]: one row per element.
            if tref.table.eq_ignore_ascii_case("jsonb_array_elements")
                || tref.table.eq_ignore_ascii_case("json_array_elements")
                || tref.table.eq_ignore_ascii_case("jsonb_array_elements_text")
                || tref.table.eq_ignore_ascii_case("json_array_elements_text")
            {
                let jsonb = tref.table.eq_ignore_ascii_case("jsonb_array_elements")
                    || tref.table.eq_ignore_ascii_case("jsonb_array_elements_text");
                let as_text = tref.table.eq_ignore_ascii_case("jsonb_array_elements_text")
                    || tref.table.eq_ignore_ascii_case("json_array_elements_text");
                let document = eval_argument(args[0])?;
                crate::sql::eval::funcs::json::check_json_family(tref.table, &document)?;
                let text = match crate::sql::eval::text_view(document) {
                    Datum::Json { text, .. } => text,
                    Datum::Text(s) => s,
                    Datum::Null => return Ok(&[]),
                    _ => {
                        return Err(crate::sql::json::array_elements_error(
                            tref.table,
                            jsonb,
                            crate::sql::json::Kind::Scalar,
                        ));
                    }
                };
                let kind = crate::sql::json::container_kind(text)?;
                if kind != crate::sql::json::Kind::Array {
                    return Err(crate::sql::json::array_elements_error(
                        tref.table, jsonb, kind,
                    ));
                }
                const EMPTY: &[u8] = &[];
                if jsonb {
                    let crate::sql::json::Json::Array(items) =
                        crate::sql::json::parse(text, arena)?
                    else {
                        return Err(crate::sql::json::array_elements_error(
                            tref.table, jsonb, kind,
                        ));
                    };
                    let rows = arena
                        .alloc_slice_with(items.len(), |_| EMPTY)
                        .map_err(|_| arena_full())?;
                    for (slot, element) in rows.iter_mut().zip(items.iter()) {
                        let datum = if as_text {
                            match *element {
                                crate::sql::json::Json::Str(s) => Datum::Text(s),
                                crate::sql::json::Json::Null => Datum::Null,
                                _ => {
                                    Datum::Text(crate::sql::eval::json_to_text_pub(element, arena)?)
                                }
                            }
                        } else {
                            Datum::Json {
                                text: crate::sql::eval::json_to_text_pub(element, arena)?,
                                jsonb,
                            }
                        };
                        *slot = crate::sql::exec::encode_projected_pub(&[datum], arena)?;
                    }
                    return Ok(&*rows);
                }
                // json: each element's verbatim source text.
                let items = crate::sql::json::array_elements_source(text, as_text, arena)?;
                let rows = arena
                    .alloc_slice_with(items.len(), |_| EMPTY)
                    .map_err(|_| arena_full())?;
                for (slot, element) in rows.iter_mut().zip(items.iter()) {
                    let datum = if as_text {
                        match crate::sql::json::parse(element, arena)? {
                            crate::sql::json::Json::Str(s) => Datum::Text(s),
                            crate::sql::json::Json::Null => Datum::Null,
                            _ => Datum::Text(element),
                        }
                    } else {
                        Datum::Json {
                            text: element,
                            jsonb,
                        }
                    };
                    *slot = crate::sql::exec::encode_projected_pub(&[datum], arena)?;
                }
                return Ok(&*rows);
            }
            // PostgreSQL's FROM-only multi-argument UNNEST advances all arrays in
            // lockstep and NULL-pads the shorter inputs. A NULL array is empty; it
            // does not suppress rows produced by another argument.
            if tref.table.eq_ignore_ascii_case("unnest") {
                if args.is_empty() {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "function unnest() does not exist"
                    ));
                }
                if args.len() > MAX_COLUMNS {
                    return Err(sql_err!(
                        sqlstate::PROGRAM_LIMIT_EXCEEDED,
                        "UNNEST output exceeds configured column capacity"
                    ));
                }
                let mut arrays = [Datum::Null; MAX_COLUMNS];
                for (slot, argument) in arrays.iter_mut().zip(args) {
                    *slot = crate::sql::eval::text_view(eval_argument(argument)?);
                }
                if args.len() == 1
                    && let Datum::TsVector(vector) = arrays[0]
                {
                    let parsed = crate::sql::full_text::parse_vector(vector.as_str(), arena)?;
                    const EMPTY: &[u8] = &[];
                    let rows = arena
                        .alloc_slice_with(parsed.lexeme_count(), |_| EMPTY)
                        .map_err(|_| arena_full())?;
                    for (index, row) in rows.iter_mut().enumerate() {
                        let values = tsvector_unnest_values(&parsed, index, arena)?;
                        *row = crate::sql::exec::encode_projected_pub(&values, arena)?;
                    }
                    return Ok(&*rows);
                }
                let mut count = 0usize;
                for value in &arrays[..args.len()] {
                    match *value {
                        Datum::Array { raw, .. } => count = count.max(crate::sql::array::len(raw)),
                        value @ (Datum::Int2Vector { .. } | Datum::OidVector { .. }) => {
                            count = count.max(
                                crate::sql::array::Input::from_datum(value)
                                    .expect("catalog vector")
                                    .element_count(),
                            );
                        }
                        Datum::Multirange { text, .. } => {
                            count = count.max(crate::sql::range::component_count(text)?);
                        }
                        Datum::Null => {}
                        _ => {
                            return Err(sql_err!(
                                sqlstate::UNDEFINED_FUNCTION,
                                "unnest requires an array or multirange argument"
                            ));
                        }
                    }
                }
                const EMPTY: &[u8] = &[];
                let rows = arena
                    .alloc_slice_with(count, |_| EMPTY)
                    .map_err(|_| arena_full())?;
                let mut element_iters: [Option<crate::sql::array::Elements<'_>>; MAX_COLUMNS] =
                    std::array::from_fn(|_| None);
                for (column, value) in arrays[..args.len()].iter().enumerate() {
                    if let Datum::Array { element, raw } = *value {
                        element_iters[column] = Some(crate::sql::array::elements(raw, element));
                    }
                }
                for (row_index, row) in rows.iter_mut().enumerate() {
                    let mut values = [Datum::Null; MAX_COLUMNS];
                    for (column, array) in arrays[..args.len()].iter().enumerate() {
                        values[column] = match *array {
                            Datum::Array { .. } => element_iters[column]
                                .as_mut()
                                .and_then(Iterator::next)
                                .unwrap_or(Datum::Null),
                            value @ (Datum::Int2Vector { .. } | Datum::OidVector { .. }) => {
                                crate::sql::array::Input::from_datum(value)
                                    .expect("catalog vector")
                                    .get(row_index)
                                    .unwrap_or(Datum::Null)
                            }
                            Datum::Multirange { text, kind } => {
                                if let Some(component) =
                                    crate::sql::range::component_at(text, row_index)?
                                {
                                    Datum::Range {
                                        text: component,
                                        kind,
                                    }
                                } else {
                                    Datum::Null
                                }
                            }
                            Datum::Null => Datum::Null,
                            _ => {
                                return Err(sql_err!(
                                    sqlstate::INTERNAL_ERROR,
                                    "validated UNNEST input changed type"
                                ));
                            }
                        };
                    }
                    *row = crate::sql::exec::encode_projected_pub(&values[..args.len()], arena)?;
                }
                return Ok(&*rows);
            }
        }
        if let Some((routine_slot, mut declaration)) = selected {
            // The selected definition is temporary; only actual SQL text and
            // output names may become part of arena-owned results.
            let routine = &mut declaration;
            let catalog = super::StorageCatalog {
                storage,
                routine_workspace: arena,
                txid,
                invocations,
                statement_arena,
            };
            let hooks = crate::sql::eval::EvalHooks {
                catalog: Some(&catalog),
                ..eval_hooks.copied().unwrap_or(crate::sql::eval::NO_HOOKS)
            };
            crate::sql::exec::reject_native_routine_call(routine, txid)?;
            let mapping = routine
                .call_input_mapping(tref.func_argument_names, args.len(), tref.func_variadic)
                .expect("resolved table routine call has a valid argument mapping");
            let mut argument_type_oids =
                [crate::sql::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
            for (output, argument) in argument_type_oids.iter_mut().zip(args) {
                *output = crate::sql::eval::expression_type_identity(argument, columns, &hooks)?
                    .routine_argument_oid();
            }
            let Some(routine_params) = catalog.prepare_routine_inputs(
                routine_slot,
                routine,
                super::RoutineCallInputs {
                    arguments: args,
                    argument_type_oids: &argument_type_oids[..args.len()],
                    argument_collation: &|argument| {
                        crate::sql::eval::routine_argument_collation(
                            argument,
                            columns,
                            hooks.catalog,
                        )
                    },
                    mapping: &mapping,
                    variadic: tref.func_variadic,
                    context: super::RoutineInputContext::Table,
                },
                &mut |argument| {
                    let value =
                        crate::sql::eval::eval_full(argument, arena, params, columns, &hooks)?;
                    let encoded = crate::sql::exec::encode_projected_pub(&[value], arena)?;
                    crate::sql::exec::decode_projected_col_record(encoded, 0, arena)
                },
                arena,
            )?
            else {
                if !routine.kind.is_set_returning() {
                    composite = routine_composite_result(routine, storage, txid)?;
                    return scalar_function_row(routine, Datum::Null, arena);
                }
                return Ok(&[]);
            };
            let input_collation = routine_params.input_collation;
            let routine_params = routine_params.values;
            composite = routine_composite_result(routine, storage, txid)?;
            if let crate::storage::RoutineLanguage::Native(native) = routine.language
                && routine.kind.is_set_returning()
            {
                return crate::sql::foreign::native_rows(
                    storage,
                    txid,
                    native,
                    &routine_params[..routine.argument_count],
                    arena,
                );
            }
            if !routine.kind.is_set_returning() {
                let value = catalog
                    .execute_routine(
                        routine_slot,
                        routine,
                        &routine_params[..routine.argument_count],
                        input_collation,
                        crate::sql::eval::RoutineCallAccess::Caller,
                        tref.func_source_position
                            .get()
                            .map(super::InvocationSite::Expression),
                        arena,
                    )?
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "scalar function produced no result"
                        )
                    })?;
                return scalar_function_row(routine, value, arena);
            }
            let _input_body = super::input_progress::enter_body();
            let table_columns = routine.table_columns();
            let scalar_result = routine.kind.function_result();
            let _formal_scope = crate::sql::exec::enter_routine_parameter_types(
                routine.arguments(),
                hooks.catalog,
                input_collation,
            )?;
            let owner = crate::storage::SessionIdentity::bound(
                storage.capture_role_slot(routine.ownership.owner_to(txid).into(), txid)?,
            );
            let _security = routine
                .attributes
                .security_definer
                .then(|| crate::sql::eval::funcs::system::enter_current_user(owner));
            let _config = (!routine.configs().is_empty())
                .then(|| {
                    crate::sql::guc::enter_active_routine_configs(storage, txid, routine.configs())
                })
                .transpose()?;
            // The planner may first try to inline the call.
            let inlining = site == TableFunctionSite::FromItem
                && crate::sql::planner_inputs::inline::attempts_set_returning_inlining(
                    routine, args, storage, txid,
                );
            if invocations.is_some()
                || super::with_active_routine_invocations(|context| context.is_some())
                || routine.language == crate::storage::RoutineLanguage::PlPgSql
            {
                let resolve = |invocations: &super::RoutineInvocationState,
                               statement_arena: &Arena| {
                    invocations
                        .resolve_rows(
                            routine,
                            &routine_params[..routine.argument_count],
                            statement_arena,
                            tref.func_source_position.get(),
                            input_collation,
                            inlining,
                        )?
                        .ok_or_else(|| {
                            sql_err!(
                                sqlstate::INTERNAL_ERROR,
                                "pending PL/pgSQL table routine did not suspend query execution"
                            )
                        })
                };
                return match (invocations, statement_arena) {
                    (Some(invocations), Some(statement_arena)) => {
                        resolve(invocations, statement_arena)?.rows(statement_arena, arena)
                    }
                    (None, None) => super::with_active_routine_invocations(|context| {
                        let (invocations, statement_arena) = context.ok_or_else(|| {
                            sql_err!(
                                sqlstate::FEATURE_NOT_SUPPORTED,
                                "PL/pgSQL table functions require a resumable query executor"
                            )
                        })?;
                        // An inherited callback owner cannot lend bytes beyond
                        // its scope. This query owns its independent row image.
                        resolve(invocations, statement_arena)?.copied_rows(statement_arena, arena)
                    }),
                    _ => Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "routine invocation state is missing its statement arena"
                    )),
                };
            }
            let dependencies =
                storage.snapshot_routine_dependencies_for(routine_slot, txid, arena)?;
            let inputs = if routine.body_kind == crate::storage::RoutineBodyKind::String {
                &[][..]
            } else {
                dependencies
                    .type_inputs()
                    .detached_bindings(crate::storage::StoredInputSection::RoutineBody, arena)?
            };
            let body = arena
                .alloc_str(routine.body.as_str())
                .map_err(|_| arena_full())?;
            let name = arena
                .alloc_str(routine.name.as_str())
                .map_err(|_| arena_full())?;
            // PostgreSQL parses the whole body `during startup`, then prepares
            // each statement as the call reaches it, unless the planner first
            // tries to inline the call: it then parses the body and analyses
            // a single statement `during inlining`, and runs a single `SELECT`
            // as part of the calling query.
            let attempt = if inlining {
                crate::sql::error_context::SqlFunctionInlining::Inlining
            } else {
                crate::sql::error_context::SqlFunctionInlining::Executed
            };
            let startup = crate::sql::error_context::SqlFunctionFrame {
                name,
                body,
                statement: core::cell::Cell::new(0),
                inlining: attempt,
            };
            let program = startup.run(|| {
                super::parse_stored_routine_function_program(
                    routine.body_kind,
                    body,
                    arena,
                    super::RoutineResultContract::stored(storage, txid, routine, arena)?,
                    name,
                    routine.arguments(),
                    inputs,
                    |parser| {
                        super::validate_stored_type_inputs(
                            parser,
                            storage,
                            txid,
                            dependencies.view(),
                        )
                    },
                    |statement| super::expand_outer_table_stars(statement, storage, txid, arena),
                )
            })?;
            let check_final_statement = || -> Result<(), SqlError> {
                super::super::exec::check_called_sql_routine_result(
                    storage,
                    txid,
                    &program,
                    routine.kind,
                    super::super::exec::record_columns(
                        routine.table_columns().unwrap_or(&[]),
                        routine.parameters(),
                        arena,
                    )?,
                    routine.arguments(),
                    super::RoutineResultContract::stored(storage, txid, routine, arena)?,
                    super::stored_routine_path(storage, routine, txid)
                        .map(|path| (path, dependencies.view())),
                    arena,
                )
            };
            let single = program.preceding.is_empty();
            if single {
                let checking = crate::sql::error_context::SqlFunctionFrame {
                    name,
                    body,
                    statement: core::cell::Cell::new(1),
                    inlining: attempt,
                };
                checking.run_program(&program, check_final_statement)?;
            }
            let inlined = inlining
                && single
                && matches!(program.result, super::RoutineFunctionResult::Query(_));
            let frame = crate::sql::error_context::SqlFunctionFrame {
                name,
                body,
                statement: core::cell::Cell::new(1),
                inlining: if inlined {
                    crate::sql::error_context::SqlFunctionInlining::Inlined
                } else {
                    crate::sql::error_context::SqlFunctionInlining::Executed
                },
            };
            let access = super::routine_program_access(&program);
            let sequences = hooks.sequences;
            if access == super::RoutineProgramAccess::Engine
                || (access == super::RoutineProgramAccess::Sequences && sequences.is_none())
            {
                let resolve = |invocations: &super::RoutineInvocationState,
                               statement_arena: &Arena| {
                    invocations
                        .resolve_rows(
                            routine,
                            &routine_params[..routine.argument_count],
                            statement_arena,
                            tref.func_source_position.get(),
                            input_collation,
                            inlining,
                        )?
                        .ok_or_else(|| {
                            sql_err!(
                                sqlstate::INTERNAL_ERROR,
                                "pending SQL table routine did not suspend query execution"
                            )
                        })
                };
                return match (invocations, statement_arena) {
                    (Some(invocations), Some(statement_arena)) => {
                        resolve(invocations, statement_arena)?.rows(statement_arena, arena)
                    }
                    (None, None) => super::with_active_routine_invocations(|context| {
                        let (invocations, statement_arena) = context.ok_or_else(|| match access {
                            super::RoutineProgramAccess::Sequences => sql_err!(
                                sqlstate::FEATURE_NOT_SUPPORTED,
                                "SQL sequence table functions require an active statement session"
                            ),
                            super::RoutineProgramAccess::Engine => sql_err!(
                                sqlstate::FEATURE_NOT_SUPPORTED,
                                "data-modifying SQL table functions require a resumable query executor"
                            ),
                            super::RoutineProgramAccess::ReadOnly => {
                                unreachable!("read-only table routines execute directly")
                            }
                        })?;
                        // An inherited callback owner cannot lend bytes beyond
                        // its scope. This query owns its independent row image.
                        resolve(invocations, statement_arena)?.copied_rows(statement_arena, arena)
                    }),
                    _ => Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "routine invocation state is missing its statement arena"
                    )),
                };
            }
            return frame.run_program(&program, || -> Result<&'a [&'a [u8]], SqlError> {
                for (index, query) in program.preceding.iter().enumerate() {
                    frame.statement.set(index + 1);
                    let super::RoutinePrelude::Statement(statement) = query else {
                        let super::RoutinePrelude::Forbidden(statement) = query else {
                            unreachable!("routine prelude has two variants");
                        };
                        return Err(super::routine_forbidden_statement_error(statement));
                    };
                    let query = match statement {
                        crate::sql::ast::Stmt::Select(query) => super::RoutineQuery::Select(query),
                        crate::sql::ast::Stmt::SetQuery(query) => super::RoutineQuery::Set(query),
                        _ => unreachable!("mutable table routine was classified before execution"),
                    };
                    super::execute_bound_routine_query(
                        &query,
                        storage,
                        routine_slot,
                        routine,
                        txid,
                        arena,
                        &routine_params[..routine.argument_count],
                        false,
                        sequences,
                        &mut |_| Ok(()),
                    )?;
                }
                frame.statement.set(program.preceding.len() + 1);
                if !program.preceding.is_empty() {
                    check_final_statement()?;
                }
                let result_query = match program.result {
                    super::RoutineFunctionResult::Empty => return Ok(&[]),
                    super::RoutineFunctionResult::Query(query) => query,
                    super::RoutineFunctionResult::Void(statement) => match statement {
                        crate::sql::ast::Stmt::Select(query) => arena
                            .alloc(super::RoutineQuery::Select(query))
                            .map_err(|_| arena_full())?,
                        crate::sql::ast::Stmt::SetQuery(query) => arena
                            .alloc(super::RoutineQuery::Set(query))
                            .map_err(|_| arena_full())?,
                        _ => unreachable!("mutable table routine was classified before execution"),
                    },
                    _ => unreachable!("mutable table routine was classified before execution"),
                };
                if scalar_result == Some(ColType::Void) {
                    super::execute_bound_routine_query(
                        result_query,
                        storage,
                        routine_slot,
                        routine,
                        txid,
                        arena,
                        &routine_params[..routine.argument_count],
                        false,
                        sequences,
                        &mut |_| Ok(()),
                    )?;
                    return Ok(&[]);
                }
                const EMPTY: &[u8] = &[];
                let mut rows: *mut &[u8] = core::ptr::null_mut();
                let mut len = 0usize;
                let mut cap = 0usize;
                super::execute_bound_routine_query(
                    result_query,
                    storage,
                    routine_slot,
                    routine,
                    txid,
                    arena,
                    &routine_params[..routine.argument_count],
                    false,
                    sequences,
                    // A routine's detached results are formed anew.
                    &mut |values| {
                        let expected_columns = table_columns.map_or(1, <[_]>::len);
                        if values.len() != expected_columns {
                            return Err(super::routine_result_width_mismatch(
                                super::RoutineResultContract::stored(
                                    storage, txid, routine, arena,
                                )?
                                .name(),
                                table_columns.is_none(),
                                values.len(),
                                expected_columns,
                            ));
                        }
                        let encoded = if let Some(output) = table_columns {
                            let mut cast = [Datum::Null; MAX_COLUMNS];
                            for (slot, column) in output.iter().enumerate() {
                                cast[slot] = crate::sql::eval::cast_to(
                                    crate::sql::exec::detach_routine_datum(values[slot], arena)?,
                                    column.ctype,
                                    arena,
                                )?;
                            }
                            crate::sql::exec::encode_projected_pub(&cast[..output.len()], arena)?
                        } else {
                            let value = crate::sql::exec::detach_routine_datum(values[0], arena)?;
                            let value = crate::sql::eval::cast_to(
                                value,
                                scalar_result.expect("set routine result"),
                                arena,
                            )?;
                            crate::sql::exec::encode_projected_pub(&[value], arena)?
                        };
                        if len == cap {
                            let new_cap = if cap == 0 { 8 } else { cap * 2 };
                            let fresh = arena
                                .alloc_slice_with(new_cap, |_| EMPTY)
                                .map_err(|_| arena_full())?;
                            if len > 0 {
                                let prior = unsafe { core::slice::from_raw_parts(rows, len) };
                                fresh[..len].copy_from_slice(prior);
                            }
                            rows = fresh.as_mut_ptr();
                            cap = new_cap;
                        }
                        unsafe { rows.add(len).write(encoded) };
                        len += 1;
                        Ok(())
                    },
                )?;
                Ok(if len == 0 {
                    &[]
                } else {
                    unsafe { core::slice::from_raw_parts(rows, len) }
                })
            });
        }
        if args.len() != 2 && args.len() != 3 {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "generate_series expects 2 or 3 arguments"
            ));
        }
        // Temporal series: a date/timestamp start with an interval step.
        let start_val = crate::sql::eval::text_view(eval_argument(args[0])?);
        let stop_raw = eval_argument(args[1])?;
        let step_raw = if args.len() == 3 {
            eval_argument(args[2])?
        } else {
            Datum::Int4(1)
        };
        if let Some((base, kind)) = crate::sql::eval::timestamp_series_start(&start_val)? {
            if args.len() != 3 {
                return Err(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "generate_series over timestamps requires a step"
                ));
            }
            // Coerce bare string literals for the stop and step (function resolution).
            let stop_val = crate::sql::eval::cast_to(
                crate::sql::eval::text_view(stop_raw),
                kind.coltype(),
                arena,
            )?;
            let step_val = crate::sql::eval::cast_to(
                crate::sql::eval::text_view(step_raw),
                ColType::Interval,
                arena,
            )?;
            let (Some((stop_micros, _)), Datum::Interval(step_iv)) = (
                crate::sql::eval::timestamp_series_start(&stop_val)?,
                step_val,
            ) else {
                return Ok(&[]);
            };
            let count = crate::sql::eval::timestamp_series_count(base, stop_micros, step_iv)?;
            const EMPTY: &[u8] = &[];
            let rows = arena
                .alloc_slice_with(count, |_| EMPTY)
                .map_err(|_| arena_full())?;
            let mut v = base;
            for slot in rows.iter_mut() {
                *slot = crate::sql::exec::encode_projected_pub(&[kind.datum(v)], arena)?;
                v = crate::sql::datetime::add_interval(v, step_iv);
            }
            return Ok(&*rows);
        }
        if start_val.is_null() {
            return Ok(&[]);
        }
        if matches!(start_val, Datum::Numeric(_))
            || matches!(stop_raw, Datum::Numeric(_))
            || matches!(step_raw, Datum::Numeric(_))
        {
            if stop_raw.is_null() || step_raw.is_null() {
                return Ok(&[]);
            }
            let (Datum::Numeric(start), Datum::Numeric(stop), Datum::Numeric(step)) = (
                crate::sql::eval::cast_to(start_val, ColType::Numeric, arena)?,
                crate::sql::eval::cast_to(stop_raw, ColType::Numeric, arena)?,
                crate::sql::eval::cast_to(step_raw, ColType::Numeric, arena)?,
            ) else {
                return Ok(&[]);
            };
            let count = crate::sql::eval::numeric_series_count(start, stop, step, arena)?;
            const EMPTY: &[u8] = &[];
            let rows = arena
                .alloc_slice_with(count, |_| EMPTY)
                .map_err(|_| arena_full())?;
            for (index, slot) in rows.iter_mut().enumerate() {
                let value =
                    crate::sql::eval::numeric_series_at(start, stop, step, index + 1, arena)?
                        .expect("numeric series count and value share one boundary");
                *slot = crate::sql::exec::encode_projected_pub(&[Datum::Numeric(value)], arena)?;
            }
            return Ok(&*rows);
        }
        let as_i64 = |value: Datum<'a>| match value {
            Datum::Int4(value) => Ok(Some(value as i64)),
            Datum::Int8(value) => Ok(Some(value)),
            Datum::Null => Ok(None),
            _ => Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "generate_series requires integer arguments"
            )),
        };
        let Some(start) = as_i64(start_val)? else {
            return Ok(&[]);
        };
        let Some(stop) = as_i64(stop_raw)? else {
            return Ok(&[]);
        };
        let step = if args.len() == 3 {
            let Some(step) = as_i64(step_raw)? else {
                return Ok(&[]);
            };
            step
        } else {
            1
        };
        let wide = matches!(start_val, Datum::Int8(_))
            || matches!(stop_raw, Datum::Int8(_))
            || matches!(step_raw, Datum::Int8(_));
        let mut series = super::generator::RowGenerator::integer(start, stop, step, wide)?;
        let count = usize::try_from(series.known_remaining().expect("integer series count"))
            .map_err(|_| arena_full())?;
        const EMPTY: &[u8] = &[];
        let rows = arena
            .alloc_slice_with(count, |_| EMPTY)
            .map_err(|_| arena_full())?;
        for slot in rows.iter_mut() {
            let mut value = [Datum::Null];
            assert!(series.next_row(arena, &mut value)?, "integer series count");
            *slot = crate::sql::exec::encode_projected_pub(&value, arena)?;
        }
        Ok(&*rows)
    })?;
    Ok(TableFunctionRows { encoded, composite })
}

#[allow(clippy::too_many_arguments)]
fn json_to_record_rows<'a, C: ColumnLookup<'a>>(
    name: &str,
    args: &[&'a Expr<'a>],
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<&'a [&'a [u8]], SqlError> {
    if args.len() != 2 {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "a column definition list is required for functions returning record"
        ));
    }
    let recordset = name.ends_with("recordset");
    let document = eval_full(args[0], arena, params, columns, hooks)?;
    crate::sql::eval::funcs::json::check_json_family(name, &document)?;
    let source = match document {
        Datum::Json { text, .. } | Datum::Text(text) => text,
        Datum::Null if recordset => return Ok(&[]),
        Datum::Null => {
            let Expr::Call {
                name: "__json_record_columns",
                args: definitions,
                ..
            } = args[1]
            else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "invalid JSON record definition"
                ));
            };
            let values = arena
                .alloc_slice_with(definitions.len(), |_| Datum::Null)
                .map_err(|_| arena_full())?;
            let encoded = crate::sql::exec::encode_projected_pub(values, arena)?;
            return arena
                .alloc_slice_copy(&[encoded])
                .map(|rows| &*rows)
                .map_err(|_| arena_full());
        }
        other => {
            return Err(crate::sql::eval::function_argument_mismatch(name, &other));
        }
    };
    let parsed = crate::sql::json::parse(source, arena)?;
    let items = if recordset {
        let crate::sql::json::Json::Array(items) = parsed else {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "cannot call json_to_recordset on a non-array"
            ));
        };
        items
    } else {
        arena
            .alloc_slice_copy(&[parsed])
            .map_err(|_| arena_full())?
    };
    let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name: "__json_record_columns",
        args: definitions,
        ..
    } = args[1]
    else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "invalid JSON record definition"
        ));
    };
    const EMPTY: &[u8] = &[];
    let rows = arena
        .alloc_slice_with(items.len(), |_| EMPTY)
        .map_err(|_| arena_full())?;
    for (row_slot, item) in rows.iter_mut().zip(items) {
        let crate::sql::json::Json::Object(members) = item else {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "cannot call populate_record on a scalar"
            ));
        };
        let values = arena
            .alloc_slice_with(definitions.len(), |_| Datum::Null)
            .map_err(|_| arena_full())?;
        for (value, definition) in values.iter_mut().zip(*definitions) {
            let Expr::Call {
                name: "__json_record_column",
                args:
                    [
                        Expr::Str(column_name),
                        Expr::Str(type_name),
                        Expr::Int(type_mod),
                    ],
                ..
            } = definition
            else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "invalid JSON record column definition"
                ));
            };
            let Some((_, member)) = members.iter().find(|(name, _)| *name == *column_name) else {
                continue;
            };
            let resolved = crate::sql::exec::resolve_routine_type(storage, txid, type_name)?;
            let type_oid = storage
                .routine_type_oid(resolved.ctype, resolved.user_type, txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "record column type is absent from the catalog"
                    )
                })?;
            *value = crate::sql::eval::funcs::json::json_value_to_type(
                *member,
                type_oid,
                i32::try_from(*type_mod).map_err(|_| {
                    sql_err!(sqlstate::INTERNAL_ERROR, "invalid record type modifier")
                })?,
                Datum::Null,
                arena,
                hooks,
            )?;
        }
        *row_slot = crate::sql::exec::encode_projected_pub(values, arena)?;
    }
    Ok(&*rows)
}

fn populate_record_rows<'a, C: ColumnLookup<'a>>(
    name: &str,
    args: &[&'a Expr<'a>],
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<&'a [&'a [u8]], SqlError> {
    let valid_arity = if name.eq_ignore_ascii_case("json_populate_record")
        || name.eq_ignore_ascii_case("json_populate_recordset")
    {
        matches!(args.len(), 2 | 3)
    } else {
        args.len() == 2
    };
    if !valid_arity {
        return Err(srf_signature_error(name));
    }
    let base = eval_full(args[0], arena, params, columns, hooks)?;
    let source = eval_full(args[1], arena, params, columns, hooks)?;
    if let Some(option) = args.get(2) {
        crate::sql::eval::cast_to(
            eval_full(option, arena, params, columns, hooks)?,
            ColType::Bool,
            arena,
        )?;
    }
    let source = match source {
        Datum::Json { text, .. } | Datum::Text(text) => text,
        Datum::Null => return Ok(&[]),
        other => {
            return Err(crate::sql::eval::function_argument_mismatch(name, &other));
        }
    };
    let parsed = crate::sql::json::parse(source, arena)?;
    let recordset = name.ends_with("recordset");
    let items = if recordset {
        let crate::sql::json::Json::Array(items) = parsed else {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "cannot call populate_recordset on a non-array"
            ));
        };
        items
    } else {
        arena
            .alloc_slice_copy(&[parsed])
            .map_err(|_| arena_full())?
    };
    const EMPTY: &[u8] = &[];
    let rows = arena
        .alloc_slice_with(items.len(), |_| EMPTY)
        .map_err(|_| arena_full())?;
    for (row_slot, item) in rows.iter_mut().zip(items) {
        let record = crate::sql::eval::funcs::json::populate_record_from_json(
            args[0], base, *item, arena, columns, hooks,
        )?;
        let fields = match record {
            Datum::Composite { fields, .. } | Datum::Record(fields) => fields,
            Datum::Null => continue,
            _ => unreachable!("populate_record returns a composite"),
        };
        let values = arena
            .alloc_slice_with(fields.len(), |_| Datum::Null)
            .map_err(|_| arena_full())?;
        for (value, field) in values.iter_mut().zip(fields) {
            *value = field.value;
        }
        *row_slot = crate::sql::exec::encode_projected_pub(values, arena)?;
    }
    Ok(&*rows)
}

fn xml_table_rows<'a, C: ColumnLookup<'a>>(
    args: &[&'a Expr<'a>],
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<&'a [&'a [u8]], SqlError> {
    if args.len() != 4 {
        return Err(srf_signature_error("xmltable"));
    }
    let row_path = eval_full(args[0], arena, params, columns, hooks)?;
    let document = eval_full(args[1], arena, params, columns, hooks)?;
    if row_path.is_null() || document.is_null() {
        return Ok(&[]);
    }
    let row_path = crate::sql::eval::cast_to_text(row_path, arena)?;
    let document = match document {
        Datum::Xml(text) => text,
        other => {
            return Err(sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "XMLTABLE document must be xml, got {:?}",
                other
            ));
        }
    };
    let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name: "__xml_namespaces",
        args: namespace_specs,
        ..
    } = *args[3]
    else {
        return Err(srf_signature_error("xmltable"));
    };
    if !namespace_specs.len().is_multiple_of(2) {
        return Err(srf_signature_error("xmltable"));
    }
    let mut namespaces: ArenaList<'a, (&'a str, &'a str)> = ArenaList::new(arena);
    for pair in namespace_specs.as_chunks::<2>().0 {
        let uri = eval_full(pair[0], arena, params, columns, hooks)?;
        if uri.is_null() {
            return Err(sql_err!(
                sqlstate::NULL_VALUE_NOT_ALLOWED,
                "null XML namespace URI"
            ));
        }
        let uri = crate::sql::eval::cast_to_text(uri, arena)?;
        let Expr::Str(prefix) = pair[1] else {
            return Err(srf_signature_error("xmltable"));
        };
        if namespaces
            .as_slice()
            .iter()
            .any(|(existing, _)| existing == prefix)
        {
            return Err(sql_err!(
                sqlstate::DUPLICATE_ALIAS,
                "duplicate XML namespace prefix \"{}\"",
                prefix
            ));
        }
        namespaces.push((prefix, uri)).map_err(|_| arena_full())?;
    }
    let row_path =
        crate::sql::xml::rewrite_namespaces(row_path, document, namespaces.as_slice(), arena)?;
    let roots = crate::sql::xml::xpath(row_path, document, arena)?;
    let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name: "__xml_table_columns",
        args: specifications,
        ..
    } = *args[2]
    else {
        return Err(srf_signature_error("xmltable"));
    };
    let mut encoded = ArenaList::new(arena);
    for (ordinal, root) in roots.iter().enumerate() {
        let Datum::Xml(context) = root else {
            continue;
        };
        let mut values = [Datum::Null; MAX_COLUMNS];
        for (column, specification) in specifications.iter().enumerate() {
            let Expr::Call { name, args, .. } = specification else {
                return Err(srf_signature_error("xmltable"));
            };
            if *name == "__xml_table_ordinality" {
                values[column] = Datum::Int8((ordinal + 1) as i64);
                continue;
            }
            if *name != "__xml_table_column" || args.len() != 6 {
                return Err(srf_signature_error("xmltable"));
            }
            let (
                Expr::Str(column_name),
                Expr::Str(type_name),
                Expr::Int(type_mod),
                Expr::Bool(not_null),
            ) = (args[0], args[1], args[2], args[5])
            else {
                return Err(srf_signature_error("xmltable"));
            };
            let path = eval_full(args[3], arena, params, columns, hooks)?;
            let path = if path.is_null() {
                column_name
            } else {
                crate::sql::eval::cast_to_text(path, arena)?
            };
            let path =
                crate::sql::xml::rewrite_namespaces(path, document, namespaces.as_slice(), arena)?;
            let selected = crate::sql::xml::xpath_relative(path, context, arena)?;
            let target_is_xml = ColType::from_sql_name(type_name) == Some(ColType::Xml);
            let mut value = if selected.is_empty() {
                if matches!(args[4], Expr::Null) {
                    Datum::Null
                } else {
                    eval_full(args[4], arena, params, columns, hooks)?
                }
            } else if target_is_xml {
                let text = arena
                    .alloc_str_display(XmlTableConcat(selected))
                    .map_err(|_| arena_full())?;
                Datum::Xml(text)
            } else {
                if selected.len() != 1 {
                    return Err(sql_err!(
                        sqlstate::CARDINALITY_VIOLATION,
                        "more than one value returned by XMLTABLE column path"
                    ));
                }
                let Datum::Xml(fragment) = selected[0] else {
                    unreachable!()
                };
                Datum::Text(crate::sql::xml::string_value(fragment, arena)?)
            };
            if !value.is_null() {
                value = crate::sql::eval::funcs::json::sql_json_cast(
                    value,
                    type_name,
                    *type_mod as i32,
                    arena,
                    hooks,
                )?;
            }
            if *not_null && value.is_null() {
                return Err(sql_err!(
                    sqlstate::NOT_NULL_VIOLATION,
                    "null value in column \"{}\" violates not-null constraint",
                    column_name
                ));
            }
            values[column] = value;
        }
        encoded
            .push(crate::sql::exec::encode_projected_pub(
                &values[..specifications.len()],
                arena,
            )?)
            .map_err(|_| arena_full())?;
    }
    Ok(encoded.as_slice())
}

struct XmlTableConcat<'a>(&'a [Datum<'a>]);
impl core::fmt::Display for XmlTableConcat<'_> {
    fn fmt(&self, output: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for value in self.0 {
            if let Datum::Xml(text) = value {
                output.write_str(text)?;
            }
        }
        Ok(())
    }
}

fn json_table_rows<'a, C: ColumnLookup<'a>>(
    args: &[&'a Expr<'a>],
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<&'a [&'a [u8]], SqlError> {
    if args.len() != 6 {
        return Err(srf_signature_error("json_table"));
    }
    let context = eval_full(args[0], arena, params, columns, hooks)?;
    if context.is_null() {
        return Ok(&[]);
    }
    // Context conversion errors are outside JSON_TABLE's ON ERROR boundary.
    let context = match context {
        Datum::Json { text, .. } => Datum::Json { text, jsonb: true },
        Datum::Text(text) | Datum::Bpchar(text) => {
            crate::sql::eval::cast_to(Datum::Text(text), ColType::Jsonb, arena)?
        }
        other => crate::sql::eval::cast_to(other, ColType::Jsonb, arena)?,
    };
    let path = eval_full(args[1], arena, params, columns, hooks)?;
    let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name: "__json_table_passing",
        args: passing,
        ..
    } = args[3]
    else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "invalid JSON_TABLE passing specification"
        ));
    };
    let variables = crate::sql::eval::funcs::json::sql_json_passing(
        "json_table",
        passing,
        0,
        arena,
        params,
        columns,
        hooks,
    )?
    .map(|text| Datum::Json { text, jsonb: true });
    let Expr::Str(on_error) = args[5] else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "invalid JSON_TABLE error behavior"
        ));
    };
    let roots = match crate::sql::eval::funcs::json::path_query_values(
        context, path, variables, None, false, arena,
    ) {
        Ok(Some(values)) => values,
        Ok(None) => return Ok(&[]),
        Err(_) if *on_error == "empty" => return Ok(&[]),
        Err(error) => return Err(error),
    };
    let Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name: "__json_table_columns",
        args: specifications,
        ..
    } = args[4]
    else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "invalid JSON_TABLE column specification"
        ));
    };
    let mut encoded = ArenaList::new(arena);
    let output_columns = json_table_specifications_width(specifications)?;
    for (index, root) in roots.iter().enumerate() {
        let values = [Datum::Null; MAX_COLUMNS];
        json_table_emit_level(
            *root,
            index + 1,
            specifications,
            0,
            output_columns,
            values,
            variables,
            arena,
            params,
            columns,
            hooks,
            &mut encoded,
        )?;
    }
    Ok(encoded.as_slice())
}

#[allow(clippy::too_many_arguments)]
fn json_table_emit_level<'a, C: ColumnLookup<'a>>(
    current: crate::sql::json::Json<'a>,
    ordinal: usize,
    specifications: &[&'a Expr<'a>],
    start_column: usize,
    output_columns: usize,
    mut values: [Datum<'a>; MAX_COLUMNS],
    variables: Option<Datum<'a>>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
    hooks: &EvalHooks<'_, 'a>,
    encoded: &mut ArenaList<'a, &'a [u8]>,
) -> Result<usize, SqlError> {
    let mut column = start_column;
    let mut nested: ArenaList<'a, (&'a Expr<'a>, usize)> = ArenaList::new(arena);
    for specification in specifications {
        let Expr::Call { name, args, .. } = specification else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid JSON_TABLE column specification"
            ));
        };
        match *name {
            "__json_table_ordinality" => {
                values[column] = Datum::Int8(i64::try_from(ordinal).map_err(|_| {
                    sql_err!(sqlstate::NUMERIC_OUT_OF_RANGE, "ordinality exceeds bigint")
                })?);
                column += 1;
            }
            "__json_table_value" | "__json_table_exists" => {
                values[column] = json_table_column_value(
                    current, name, args, variables, arena, params, columns, hooks,
                )?;
                column += 1;
            }
            "__json_table_nested" => {
                let width = json_table_spec_width(specification)?;
                nested
                    .push((*specification, column))
                    .map_err(|_| arena_full())?;
                column += width;
            }
            _ => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "invalid JSON_TABLE column kind"
                ));
            }
        }
    }
    if nested.is_empty() {
        encoded
            .push(crate::sql::exec::encode_projected_pub(
                &values[..output_columns],
                arena,
            )?)
            .map_err(|_| arena_full())?;
        return Ok(column - start_column);
    }

    for (nested_specification, nested_start) in nested.as_slice() {
        let Expr::Call { args, .. } = nested_specification else {
            unreachable!("nested specification is a call")
        };
        let path = eval_full(args[0], arena, params, columns, hooks)?;
        let current_text = crate::sql::eval::json_to_text_pub(&current, arena)?;
        let children = crate::sql::eval::funcs::json::path_query_values(
            Datum::Json {
                text: current_text,
                jsonb: true,
            },
            path,
            variables,
            None,
            false,
            arena,
        )?
        .unwrap_or(&[]);
        let Expr::Call {
            kind: crate::sql::ast::CallKind::SqlSyntax,
            name: "__json_table_columns",
            args: child_specifications,
            ..
        } = args[2]
        else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid JSON_TABLE nested columns"
            ));
        };
        if children.is_empty() {
            encoded
                .push(crate::sql::exec::encode_projected_pub(
                    &values[..output_columns],
                    arena,
                )?)
                .map_err(|_| arena_full())?;
        } else {
            for (child_index, child) in children.iter().enumerate() {
                json_table_emit_level(
                    *child,
                    child_index + 1,
                    child_specifications,
                    *nested_start,
                    output_columns,
                    values,
                    variables,
                    arena,
                    params,
                    columns,
                    hooks,
                    encoded,
                )?;
            }
        }
    }
    Ok(column - start_column)
}

fn json_table_spec_width(specification: &Expr<'_>) -> Result<usize, SqlError> {
    let Expr::Call { name, args, .. } = specification else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "invalid JSON_TABLE column"
        ));
    };
    if *name != "__json_table_nested" {
        return Ok(1);
    }
    let Some(Expr::Call {
        kind: crate::sql::ast::CallKind::SqlSyntax,
        name: "__json_table_columns",
        args: children,
        ..
    }) = args.get(2).copied()
    else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "invalid JSON_TABLE nested columns"
        ));
    };
    let mut width = 0usize;
    for child in *children {
        width = width
            .checked_add(json_table_spec_width(child)?)
            .ok_or_else(|| sql_err!(sqlstate::PROGRAM_LIMIT_EXCEEDED, "JSON_TABLE is too wide"))?;
    }
    Ok(width)
}

fn json_table_specifications_width(specifications: &[&Expr<'_>]) -> Result<usize, SqlError> {
    let mut width = 0usize;
    for specification in specifications {
        width = width
            .checked_add(json_table_spec_width(specification)?)
            .ok_or_else(|| sql_err!(sqlstate::PROGRAM_LIMIT_EXCEEDED, "JSON_TABLE is too wide"))?;
    }
    if width > MAX_COLUMNS {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "JSON_TABLE output exceeds configured column capacity"
        ));
    }
    Ok(width)
}

#[allow(clippy::too_many_arguments)]
fn json_table_column_value<'a, C: ColumnLookup<'a>>(
    current: crate::sql::json::Json<'a>,
    kind: &str,
    args: &[&'a Expr<'a>],
    variables: Option<Datum<'a>>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let (Some(Expr::Str(type_name)), Some(Expr::Int(type_mod))) =
        (args.get(1).copied(), args.get(2).copied())
    else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "invalid JSON_TABLE column type"
        ));
    };
    let type_mod = i32::try_from(*type_mod)
        .map_err(|_| sql_err!(sqlstate::INTERNAL_ERROR, "invalid JSON_TABLE type modifier"))?;
    let path = eval_full(args[3], arena, params, columns, hooks)?;
    let current_text = crate::sql::eval::json_to_text_pub(&current, arena)?;
    let queried = crate::sql::eval::funcs::json::path_query_values(
        Datum::Json {
            text: current_text,
            jsonb: true,
        },
        path,
        variables,
        None,
        false,
        arena,
    );
    if kind == "__json_table_exists" {
        let Expr::Str(behavior) = args[4] else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid JSON_TABLE EXISTS behavior"
            ));
        };
        let value = match queried {
            Ok(Some(values)) => Datum::Bool(!values.is_empty()),
            Ok(None) => Datum::Null,
            Err(error) => match *behavior {
                "true" => Datum::Bool(true),
                "false" => Datum::Bool(false),
                "unknown" => Datum::Null,
                _ => return Err(error),
            },
        };
        return crate::sql::eval::funcs::json::sql_json_cast(
            value, type_name, type_mod, arena, hooks,
        );
    }

    let [
        _,
        _,
        _,
        _,
        Expr::Str(format),
        Expr::Str(wrapper),
        Expr::Str(quotes),
        empty_default,
        error_default,
        Expr::Str(empty_code),
        Expr::Str(error_code),
    ] = args
    else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "invalid JSON_TABLE value specification"
        ));
    };
    let convert = |values: &'a [crate::sql::json::Json<'a>]| -> Result<Datum<'a>, SqlError> {
        if values.is_empty() {
            return json_table_behavior(
                empty_code,
                empty_default,
                sql_err!(sqlstate::DATA_EXCEPTION, "no SQL/JSON item"),
                type_name,
                type_mod,
                arena,
                params,
                columns,
                hooks,
            );
        }
        // `transformJsonTableColumn`: a written FORMAT, WRAPPER or QUOTES
        // clause, or a non-scalar type, reads the value as `JSON_QUERY`.
        let query_semantics = *format == "json"
            || *wrapper != "unspecified"
            || *quotes != "unspecified"
            || ColType::from_sql_name(type_name).is_some_and(|ctype| {
                matches!(ctype, ColType::Json | ColType::Jsonb | ColType::Array(_))
            })
            || hooks
                .catalog
                .is_some_and(|catalog| catalog.is_composite_type_name(type_name));
        let raw = if query_semantics {
            json_table_query_datum(values, wrapper, quotes, arena)?
        } else {
            if values.len() != 1 {
                return Err(sql_err!(
                    sqlstate::CARDINALITY_VIOLATION,
                    "JSON path expression yielded multiple values"
                ));
            }
            match values[0] {
                crate::sql::json::Json::Null => Datum::Null,
                crate::sql::json::Json::Str(value) => Datum::Text(value),
                crate::sql::json::Json::Bool(value) => Datum::Bool(value),
                crate::sql::json::Json::Number(value) => Datum::Text(value),
                _ => {
                    return Err(sql_err!(
                        sqlstate::INVALID_PARAMETER_VALUE,
                        "JSON path expression yielded a non-scalar value"
                    ));
                }
            }
        };
        crate::sql::eval::funcs::json::sql_json_cast(raw, type_name, type_mod, arena, hooks)
    };
    match queried {
        Ok(Some(values)) => match convert(values) {
            Ok(value) => Ok(value),
            Err(error) => json_table_behavior(
                error_code,
                error_default,
                error,
                type_name,
                type_mod,
                arena,
                params,
                columns,
                hooks,
            ),
        },
        Ok(None) => Ok(Datum::Null),
        Err(error) => json_table_behavior(
            error_code,
            error_default,
            error,
            type_name,
            type_mod,
            arena,
            params,
            columns,
            hooks,
        ),
    }
}

fn json_table_query_datum<'a>(
    values: &'a [crate::sql::json::Json<'a>],
    wrapper: &str,
    quotes: &str,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    use core::fmt::Write as _;
    let wrap = wrapper == "unconditional"
        || (wrapper == "conditional"
            && (values.len() != 1
                || !matches!(
                    values[0],
                    crate::sql::json::Json::Array(_) | crate::sql::json::Json::Object(_)
                )));
    if !wrap && values.len() != 1 {
        return Err(sql_err!(
            sqlstate::CARDINALITY_VIOLATION,
            "JSON path expression yielded multiple values"
        ));
    }
    if !wrap
        && quotes == "omit"
        && let crate::sql::json::Json::Str(value) = values[0]
    {
        return Ok(Datum::Text(value));
    }
    let mut text = ArenaString::new(arena);
    if wrap {
        text.write_char('[').map_err(|_| arena_full())?;
        for (index, value) in values.iter().enumerate() {
            if index > 0 {
                text.write_str(", ").map_err(|_| arena_full())?;
            }
            value.write(&mut text).map_err(|_| arena_full())?;
        }
        text.write_char(']').map_err(|_| arena_full())?;
    } else {
        values[0].write(&mut text).map_err(|_| arena_full())?;
    }
    Ok(Datum::Json {
        text: text.as_str(),
        jsonb: true,
    })
}

#[allow(clippy::too_many_arguments)]
fn json_table_behavior<'a, C: ColumnLookup<'a>>(
    behavior: &str,
    default: &'a Expr<'a>,
    original: SqlError,
    type_name: &str,
    type_mod: i32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let value = match behavior {
        "null" => return Ok(Datum::Null),
        "array" => Datum::Json {
            text: "[]",
            jsonb: true,
        },
        "object" => Datum::Json {
            text: "{}",
            jsonb: true,
        },
        "default" => eval_full(default, arena, params, columns, hooks)?,
        _ => return Err(original),
    };
    crate::sql::eval::funcs::json::sql_json_cast(value, type_name, type_mod, arena, hooks)
}

#[allow(clippy::too_many_arguments)]
fn rows_from_base_rows_outer<'a, C: ColumnLookup<'a>>(
    functions: &'a [TableRef<'a>],
    site: TableFunctionSite,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    columns: &C,
    eval_hooks: Option<&EvalHooks<'_, 'a>>,
    invocations: Option<&super::RoutineInvocationState>,
    statement_arena: Option<&'a Arena>,
) -> Result<&'a [&'a [u8]], SqlError> {
    const EMPTY_ROWS: &[&[u8]] = &[];
    let rows_by_function = arena
        .alloc_slice_with(functions.len(), |_| EMPTY_ROWS)
        .map_err(|_| arena_full())?;
    let widths = arena
        .alloc_slice_with(functions.len(), |_| 0usize)
        .map_err(|_| arena_full())?;
    let mut row_count = 0usize;
    let mut total_width = 0usize;
    for (index, function) in functions.iter().enumerate() {
        let definition = table_func_def_outer(function, storage, txid, arena, params, columns)?;
        widths[index] = definition.n_columns;
        total_width = total_width
            .checked_add(definition.n_columns)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "ROWS FROM output exceeds configured column capacity"
                )
            })?;
        if total_width > MAX_COLUMNS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "ROWS FROM output exceeds configured column capacity"
            ));
        }
        rows_by_function[index] = table_func_rows_outer(
            function,
            if functions.len() == 1 {
                site
            } else {
                TableFunctionSite::Other
            },
            storage,
            txid,
            arena,
            params,
            columns,
            eval_hooks,
            invocations,
            statement_arena,
        )?;
        row_count = row_count.max(rows_by_function[index].len());
    }
    const EMPTY: &[u8] = &[];
    let rows = arena
        .alloc_slice_with(row_count, |_| EMPTY)
        .map_err(|_| arena_full())?;
    for (row_index, encoded) in rows.iter_mut().enumerate() {
        let mut values = [Datum::Null; MAX_COLUMNS];
        let mut output_column = 0usize;
        for function_index in 0..functions.len() {
            let width = widths[function_index];
            if let Some(row) = rows_by_function[function_index].get(row_index) {
                for column in 0..width {
                    values[output_column + column] =
                        crate::sql::exec::decode_projected_col_record(row, column, arena)?;
                }
            }
            output_column += width;
        }
        *encoded = crate::sql::exec::encode_projected_pub(&values[..total_width], arena)?;
    }
    Ok(&*rows)
}

/// `pg_partition_ancestors(regclass)` for a regclass-coercible argument.
fn partition_ancestor_values<'a>(
    relation: Datum<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a [Datum<'a>], SqlError> {
    let catalog = super::storage_catalog(storage, arena, txid);
    let relation =
        crate::sql::eval::regobject_cast(relation, ColType::Regclass, Some(&catalog), arena)?;
    let Some(oid) = relation.catalog_oid() else {
        return Ok(&[]);
    };
    crate::sql::catalog::partition_ancestors(storage, txid, oid as i32, arena)
}

/// `pg_partition_tree`'s OUT columns.
const PARTITION_TREE_COLUMNS: [(&str, ColType); 4] = [
    ("relid", ColType::Regclass),
    ("parentrelid", ColType::Regclass),
    ("isleaf", ColType::Bool),
    ("level", ColType::Int4),
];

/// `pg_partition_tree(regclass)` for a regclass-coercible argument.
fn partition_tree_rows<'a>(
    relation: Datum<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a [[Datum<'a>; 4]], SqlError> {
    let catalog = super::storage_catalog(storage, arena, txid);
    let relation =
        crate::sql::eval::regobject_cast(relation, ColType::Regclass, Some(&catalog), arena)?;
    let Some(oid) = relation.catalog_oid() else {
        return Ok(&[]);
    };
    crate::sql::catalog::partition_tree(storage, txid, oid as i32, arena)
}
