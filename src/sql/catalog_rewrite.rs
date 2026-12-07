//! Private retained rule bodies share pg_rewrite's selected tuple and lifetime.
//! They are removed before a catalog table reaches SQL name resolution.
//! Source: https://github.com/postgres/postgres/blob/REL_18_6/src/backend/utils/adt/ruleutils.c

use super::view_rows::{boolean, character, integer, string};
use super::{Arena, Datum, Materialization, SqlError, Storage, SynthTable, arena_full};
use crate::sql::catalog_snapshot::{CatalogScan, selected_image};
use crate::sql::eval::{PrivilegeRelation, sqlstate};
use crate::storage::{CatalogRowImage, RuleDef};
use crate::{sql_err, util::StackStr};
use core::{fmt::Write, num::NonZeroU32};

const PUBLIC_COLUMNS: usize = 9;
const VIEW_DEFINITION: usize = 9;
const RULE_BODY: usize = 10;
/// Every column of a retained rule row: the public ones, then the bodies.
const RETAINED_COLUMNS: usize = 11;

/// `ev_qual` or `ev_action` source, which catalog reads bind as a condition
/// expression or an action query list (empty for `NOTHING`); no condition is
/// PostgreSQL's empty node.
fn rule_node<'a>(
    source: Option<&dyn core::fmt::Display>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let Some(source) = source else {
        return super::text(crate::sql::catalog_node::EMPTY, arena);
    };
    arena
        .alloc_str_display(format_args!("{source}"))
        .map(Datum::Text)
        .map_err(|_| arena_full())
}

/// The actions of a rule, each ending its statement as a query list does.
struct ActionList<'s, I: Iterator<Item = &'s str> + Clone>(I);

impl<'s, I: Iterator<Item = &'s str> + Clone> core::fmt::Display for ActionList<'s, I> {
    fn fmt(&self, output: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        for (index, action) in self.0.clone().enumerate() {
            if index != 0 {
                output.write_str("; ")?;
            }
            output.write_str(action)?;
        }
        Ok(())
    }
}
pub(super) const PRIVATE_COLUMNS: &[(&str, crate::sql::types::ColType)] = &[
    ("_pos3ql_view_definition", crate::sql::types::ColType::Text),
    (
        "_pos3ql_rule_body",
        crate::sql::types::ColType::Array(crate::sql::types::ArrElem::Text),
    ),
];

fn rule_row<'a>(
    storage: &Storage,
    rule: RuleDef,
    transaction: u32,
    bodies: bool,
    arena: &'a Arena,
) -> Result<&'a [Datum<'a>], SqlError> {
    let definition = rule.definition_for(transaction);
    let view_query = match definition.target {
        crate::storage::RuleTarget::View(slot) if definition.name.as_str() == "_RETURN" => {
            Some(storage.snapshot_view_query(usize::from(slot), transaction, arena)?)
        }
        _ => None,
    };
    let condition = definition.condition_sql();
    let qual = rule_node(
        condition
            .as_ref()
            .map(|condition| condition as &dyn core::fmt::Display),
        arena,
    )?;
    let actions = ActionList(definition.action_sql());
    let action = match &view_query {
        Some(query) => rule_node(Some(&query.sql.as_str()), arena)?,
        // `NOTHING` is one action PostgreSQL stores as a query doing nothing.
        None => rule_node(Some(&actions), arena)?,
    };
    let relation = match definition.target {
        crate::storage::RuleTarget::Table(slot) => {
            super::user_table_oid(storage, usize::from(slot))
        }
        crate::storage::RuleTarget::View(slot) => super::view_oid(storage, usize::from(slot)),
    };
    let view = match &view_query {
        Some(query) if bodies => arena
            .alloc_str_display(format_args!("{};", query.sql.as_str()))
            .map(Datum::Text)
            .map_err(|_| arena_full())?,
        _ => Datum::Null,
    };
    let body = if bodies {
        let values = arena
            .alloc_slice_with(usize::from(definition.action_count) + 1, |_| Datum::Null)
            .map_err(|_| arena_full())?;
        values[0] = match definition.condition_sql() {
            Some(condition) => super::text(condition, arena)?,
            None => Datum::Null,
        };
        for (value, action) in values[1..].iter_mut().zip(definition.action_sql()) {
            *value = super::text(action, arena)?;
        }
        Datum::Array {
            element: crate::sql::types::ArrElem::Text,
            raw: crate::sql::array::build(values, arena)?,
        }
    } else {
        Datum::Null
    };
    super::row(
        &[
            Datum::Oid(rule.oid() as u32),
            super::text(definition.name.as_str(), arena)?,
            Datum::Oid(relation as u32),
            Datum::Char(definition.event.catalog_code()),
            Datum::Char(definition.enabled.code()),
            Datum::Bool(matches!(
                definition.mode,
                crate::storage::RewriteMode::Instead
            )),
            qual,
            action,
            Datum::Oid(2618),
            view,
            body,
        ][..if bodies {
            RETAINED_COLUMNS
        } else {
            PUBLIC_COLUMNS
        }],
        arena,
    )
}

/// A materialized view's `_RETURN` rule: unconditional, `INSTEAD`, with the
/// view's query as its one action. Like PostgreSQL, it cannot be disabled or
/// dropped on its own.
fn matview_rule_row<'a>(
    storage: &Storage,
    matview: crate::storage::MatviewDef,
    bodies: bool,
    arena: &'a Arena,
) -> Result<&'a [Datum<'a>], SqlError> {
    let body = if bodies {
        let values = arena
            .alloc_slice_with(2, |_| Datum::Null)
            .map_err(|_| arena_full())?;
        values[1] = super::text(matview.sql.as_str(), arena)?;
        Datum::Array {
            element: crate::sql::types::ArrElem::Text,
            raw: crate::sql::array::build(values, arena)?,
        }
    } else {
        Datum::Null
    };
    super::row(
        &[
            Datum::Oid(matview.rule_oid() as u32),
            super::text("_RETURN", arena)?,
            Datum::Oid(super::user_table_oid(storage, usize::from(matview.backing_table)) as u32),
            Datum::Char(crate::storage::RewriteEvent::Select.catalog_code()),
            Datum::Char(b'O'),
            Datum::Bool(true),
            rule_node(None, arena)?,
            rule_node(Some(&matview.sql.as_str()), arena)?,
            Datum::Oid(2618),
            Datum::Null,
            body,
        ][..if bodies {
            RETAINED_COLUMNS
        } else {
            PUBLIC_COLUMNS
        }],
        arena,
    )
}

/// A rule PostgreSQL creates on a `pg_catalog` or `information_schema`
/// relation.
fn builtin_rule_row<'a>(
    rule: &super::BuiltinRule,
    arena: &'a Arena,
) -> Result<&'a [Datum<'a>], SqlError> {
    let action = match (rule.name, rule.action) {
        ("_RETURN", _) => {
            let query = super::builtin_view_query(rule.relation).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "built-in view {} has no query",
                    rule.relation
                )
            })?;
            rule_node(Some(&query), arena)?
        }
        (_, action) => rule_node(Some(&action.unwrap_or("")), arena)?,
    };
    super::row(
        &[
            Datum::Oid(rule.oid as u32),
            super::text(rule.name, arena)?,
            Datum::Oid(rule.relation as u32),
            Datum::Char(rule.event),
            Datum::Char(b'O'),
            Datum::Bool(rule.instead),
            rule_node(
                rule.condition
                    .as_ref()
                    .map(|condition| condition as &dyn core::fmt::Display),
                arena,
            )?,
            action,
            Datum::Oid(2618),
        ],
        arena,
    )
}

pub(super) fn current<'a>(
    storage: &Storage,
    transaction: u32,
    purpose: Materialization<'_>,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let bodies = matches!(purpose, Materialization::History(_));
    let hidden = if bodies { PRIVATE_COLUMNS } else { &[] };
    let (definition, hidden_columns) =
        super::materialize_with_hidden(super::schema::require("pg_rewrite", false), hidden, arena)?;
    // The built-in rules never change, so history keeps only created ones.
    let builtins: &[super::BuiltinRule] = if bodies { &[] } else { super::builtin_rules() };
    let rules = storage.rules_visible_to(transaction).count();
    let output = super::catalog_rows(
        arena,
        builtins.len() + rules + storage.matviews_visible_to(transaction).count(),
    )?;
    for (target, rule) in output.iter_mut().zip(builtins) {
        *target = builtin_rule_row(rule, arena)?;
    }
    let output_rules = &mut output[builtins.len()..];
    for (target, (_, rule)) in output_rules
        .iter_mut()
        .zip(storage.rules_visible_to(transaction))
    {
        *target = rule_row(storage, rule, transaction, bodies, arena)?;
    }
    for (target, (_, matview)) in output_rules[rules..]
        .iter_mut()
        .zip(storage.matviews_visible_to(transaction))
    {
        *target = matview_rule_row(storage, matview, bodies, arena)?;
    }
    Ok(SynthTable {
        def: definition,
        rows: output,
        hidden_columns,
    })
}

pub(super) fn selected<'a>(
    storage: &Storage,
    transaction: u32,
    scan: CatalogScan,
    arena: &'a Arena,
) -> Result<SynthTable<'a>, SqlError> {
    let retained = super::select_catalog_rows(
        storage,
        Some("pg_catalog"),
        "pg_rewrite",
        transaction,
        scan,
        arena,
        |at| {
            current(
                storage,
                at,
                Materialization::History(crate::sql::catalog_snapshot::TableSelection::All),
                arena,
            )
        },
    )?;
    let (definition, hidden_columns) =
        super::materialize_with_hidden(super::schema::require("pg_rewrite", false), &[], arena)?;
    let builtins = super::builtin_rules();
    let rows = super::catalog_rows(arena, builtins.len() + retained.rows.len())?;
    for (target, rule) in rows.iter_mut().zip(builtins) {
        *target = builtin_rule_row(rule, arena)?;
    }
    for (target, retained) in rows[builtins.len()..].iter_mut().zip(retained.rows) {
        *target = &retained[..PUBLIC_COLUMNS];
    }
    super::expressions::current(
        storage,
        transaction,
        SynthTable {
            def: definition,
            rows,
            hidden_columns,
        },
        arena,
    )
}

fn selected_rule<'a>(
    storage: &Storage,
    transaction: u32,
    oid: i32,
    arena: &'a Arena,
) -> Result<Option<&'a [Datum<'a>]>, SqlError> {
    let current_row = |at| {
        if let Some(slot) = storage.matview_slot_by_rule_oid(oid, at) {
            return matview_rule_row(storage, storage.matview_for(slot, at), true, arena).map(Some);
        }
        storage
            .rule_slot_by_oid(oid, at)
            .map(|slot| rule_row(storage, storage.rule(slot), at, true, arena))
            .transpose()
    };
    if storage.commit_snapshot() == u64::MAX {
        return current_row(transaction);
    }
    let relation = super::super::catalog_snapshot_keys::RELATIONS
        .iter()
        .find(|relation| relation.name == "pg_rewrite")
        .expect("rewrite catalog identity");
    let history = storage.catalog_rows_matching(relation.identity(storage.current_database_oid()), storage.commit_snapshot(),
        |key| Ok(matches!(crate::sql::exec::decode_projected_col_record(key, 0, arena)?, Datum::Oid(candidate) if candidate == oid as u32)), arena)?;
    if history.is_empty() {
        return current_row(transaction);
    }
    let key = crate::sql::exec::encode_projected_pub(&[Datum::Oid(oid as u32)], arena)?;
    let image = |at| -> Result<Option<CatalogRowImage<'a>>, SqlError> {
        current_row(at)?
            .map(|values| {
                Ok(CatalogRowImage {
                    bytes: crate::sql::exec::encode_projected_pub(values, arena)?,
                    count: NonZeroU32::new(1).unwrap(),
                    root: super::catalog_row_state(storage, at, "pg_rewrite", key)?.root,
                })
            })
            .transpose()
    };
    let committed = image(0)?;
    let private = if transaction == 0 {
        committed
    } else {
        image(transaction)?
    };
    let chosen = selected_image(
        relation.key,
        key,
        committed,
        private,
        history.first().copied(),
        super::catalog_row_state(storage, transaction, "pg_rewrite", key)?,
        CatalogScan::Index,
    )?;
    let mut rows = chosen.into_iter().flatten();
    let Some(chosen) = rows.next() else {
        return Ok(None);
    };
    // PostgreSQL's SPI lookup returns a definition only for exactly one tuple.
    if rows.next().is_some() {
        return Ok(None);
    }
    if chosen.bytes.get(..2) != Some((RETAINED_COLUMNS as u16).to_le_bytes().as_slice()) {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "retained rewrite body has an invalid shape"
        ));
    }
    let mut failed = None;
    let values = arena
        .alloc_slice_with(
            RETAINED_COLUMNS,
            |at| match crate::sql::exec::decode_projected_col_record(chosen.bytes, at, arena) {
                Ok(value) => value,
                Err(error) => {
                    failed = Some(error);
                    Datum::Null
                }
            },
        )
        .map_err(|_| arena_full())?;
    if let Some(error) = failed {
        return Err(error);
    }
    Ok(Some(values))
}

pub(super) fn view_definition<'a>(
    storage: &Storage,
    transaction: u32,
    oid: i32,
    arena: &'a Arena,
) -> Result<Option<&'a str>, SqlError> {
    let slot = super::view_slot_by_oid(storage, transaction, oid);
    if slot.is_none() {
        let retained = super::select_catalog_rows(
            storage,
            Some("pg_catalog"),
            "pg_rewrite",
            transaction,
            CatalogScan::Index,
            arena,
            |at| {
                current(
                    storage,
                    at,
                    Materialization::History(crate::sql::catalog_snapshot::TableSelection::All),
                    arena,
                )
            },
        )?;
        let mut matching = retained.rows.iter().copied().filter(|values| {
            values[2] == Datum::Oid(oid as u32) && values[1] == Datum::Text("_RETURN")
        });
        let Some(values) = matching.next() else {
            return Ok(None);
        };
        if matching.next().is_some() {
            return Ok(None);
        }
        return match values[VIEW_DEFINITION] {
            Datum::Null => Ok(None),
            _ => Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "cache lookup failed for relation {}",
                oid
            )),
        };
    }
    let rule_slot = storage.view_return_rule(slot.expect("visible view was resolved"));
    if rule_slot >= storage.rule_count() {
        return Ok(None);
    }
    let Some(values) = selected_rule(storage, transaction, storage.rule(rule_slot).oid(), arena)?
    else {
        return Ok(None);
    };
    if integer(values[2])? != oid || values[1] != Datum::Text("_RETURN") {
        return Ok(None);
    }
    match values[VIEW_DEFINITION] {
        Datum::Null => Ok(None),
        value => string(value).map(Some),
    }
}

/// `pg_get_ruledef` of a rule PostgreSQL creates on a built-in relation,
/// which pretty output names without its schema when the search path finds
/// it.
fn builtin_rule_definition<'a>(
    storage: &Storage,
    transaction: u32,
    rule: &super::BuiltinRule,
    pretty: bool,
    arena: &'a Arena,
) -> Result<&'a str, SqlError> {
    let (namespace, relation) = super::builtin_relation_name(rule.relation).ok_or_else(|| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "cache lookup failed for relation {}",
            rule.relation
        )
    })?;
    let unqualified = pretty
        && super::relation_oid_for_name(storage, transaction, None, relation)
            .matches_oid(rule.relation);
    let schema = crate::stack_format!(64, "{namespace}.");
    let schema = if unqualified { "" } else { schema.as_str() };
    if let (Some(definition), Some(pretty_definition)) = (rule.definition, rule.pretty_definition) {
        if !pretty {
            return Ok(definition);
        }
        if unqualified {
            return Ok(pretty_definition);
        }
        let target = crate::stack_format!(128, " TO {relation}");
        let (prefix, rest) = pretty_definition
            .split_once(target.as_str())
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "built-in rule {} has no target",
                    rule.name
                )
            })?;
        return arena
            .alloc_str_display(format_args!("{prefix} TO {schema}{relation}{rest}"))
            .map_err(|_| arena_full());
    }
    let query = super::view_def_text_pretty(
        storage,
        transaction,
        rule.relation,
        super::deparse::ViewLayout {
            pretty,
            wrap_column: 0,
        },
        arena,
    )?
    .ok_or_else(|| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "built-in view {} has no query",
            rule.relation
        )
    })?;
    arena
        .alloc_str_display(format_args!(
            "CREATE RULE \"_RETURN\" AS\n    ON SELECT TO {schema}{relation} DO INSTEAD {query}"
        ))
        .map_err(|_| arena_full())
}

pub(super) fn rule_definition<'a>(
    storage: &Storage,
    transaction: u32,
    oid: i32,
    pretty: bool,
    arena: &'a Arena,
) -> Result<Option<&'a str>, SqlError> {
    if let Some(rule) = super::builtin_rule(oid) {
        return builtin_rule_definition(storage, transaction, rule, pretty, arena).map(Some);
    }
    let Some(values) = selected_rule(storage, transaction, oid, arena)? else {
        return Ok(None);
    };
    let relation_oid = integer(values[2])?;
    let (schema, relation) = match crate::sql::query::privilege_relation(
        storage,
        transaction,
        PrivilegeRelation::Oid(relation_oid),
    )? {
        Some(crate::storage::ResolvedRelation::Table(slot)) => {
            let definition = storage.table_def(slot, transaction);
            (definition.schema, definition.name)
        }
        Some(crate::storage::ResolvedRelation::View(slot)) => {
            let view = storage.view(slot);
            (view.schema_for(transaction), view.name_for(transaction))
        }
        _ => {
            return Err(sql_err!(
                sqlstate::UNDEFINED_TABLE,
                "could not open relation with OID {}",
                relation_oid
            ));
        }
    };
    let unqualified = pretty
        && super::relation_oid_for_name(storage, transaction, None, relation.as_str())
            .matches_oid(relation_oid);
    let name = string(values[1])?;
    let event = match character(values[3])? {
        b'1' => "SELECT",
        b'2' => "UPDATE",
        b'3' => "INSERT",
        b'4' => "DELETE",
        _ => {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "invalid retained rewrite event"
            ));
        }
    };
    // A view's `_RETURN` action is its query, printed as `pg_get_viewdef`
    // prints it (with its leading space, hence PostgreSQL's `INSTEAD  SELECT`).
    if name == "_RETURN" && event == "SELECT" {
        let mut target = StackStr::<264>::new();
        if !unqualified {
            super::write_identifier(&mut target, schema.as_str());
            let _ = target.write_char('.');
        }
        super::write_identifier(&mut target, relation.as_str());
        let query = super::view_def_text_pretty(
            storage,
            transaction,
            relation_oid,
            super::deparse::ViewLayout {
                pretty,
                wrap_column: 0,
            },
            arena,
        )?
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "cache lookup failed for relation {}",
                relation_oid
            )
        })?;
        return arena
            .alloc_str_display(format_args!(
                "CREATE RULE \"_RETURN\" AS\n    ON SELECT TO {} DO INSTEAD {query}",
                target.as_str()
            ))
            .map(Some)
            .map_err(|_| arena_full());
    }
    let Datum::Array { raw, element } = values[RULE_BODY] else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "invalid retained rewrite body"
        ));
    };
    if crate::sql::array::len(raw) == 0 {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "retained rewrite body has no condition field"
        ));
    }
    let mut body = crate::sql::array::elements(raw, element);
    let condition = body.next().expect("body condition was counted");
    let actions = crate::sql::array::len(raw) - 1;
    // The rule relation's columns, which its `OLD` and `NEW` rows read.
    let relation_table = match crate::sql::query::privilege_relation(
        storage,
        transaction,
        PrivilegeRelation::Oid(relation_oid),
    )? {
        Some(crate::storage::ResolvedRelation::Table(slot)) => {
            Some(storage.table_def(slot, transaction))
        }
        _ => None,
    };
    let rule_columns = match relation_table.as_deref() {
        Some(table) => super::deparse::Columns::Table(table),
        None => match super::view_slot_by_oid(storage, transaction, relation_oid) {
            Some(slot) => {
                let view = storage.view(slot);
                let columns = view.columns_for(transaction);
                let names = columns.names();
                let types = columns.types();
                let derived = arena
                    .alloc_slice_with(names.len(), |_| super::deparse::Column {
                        name: "",
                        type_oid: None,
                        merged: None,
                        type_mod: -1,
                    })
                    .map_err(|_| arena_full())?;
                for (index, target) in derived.iter_mut().enumerate() {
                    target.name = arena
                        .alloc_str(names[index].as_str())
                        .map_err(|_| arena_full())?;
                    target.type_oid = types.get(index).map(|column| column.oid());
                }
                super::deparse::Columns::Derived(derived)
            }
            None => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "cache lookup failed for relation {}",
                    relation_oid
                ));
            }
        },
    };
    // Each action as PostgreSQL deparses it.
    let mut deparsed_actions = [""; crate::storage::MAX_RULE_ACTIONS];
    for (slot, action) in deparsed_actions.iter_mut().zip(body) {
        let source = string(action)?;
        *slot = super::deparse::rule_action_definition(
            storage,
            transaction,
            rule_columns,
            source,
            pretty,
            arena,
        )?
        .ok_or_else(|| undeparsable_rule(name))?;
    }
    let mut output = StackStr::<{ crate::storage::RULE_SQL_MAX + 512 }>::new();
    let _ = output.write_str("CREATE RULE ");
    super::write_identifier(&mut output, name);
    let _ = write!(output, " AS\n    ON {event} TO ");
    if !unqualified {
        super::write_identifier(&mut output, schema.as_str());
        let _ = output.write_char('.');
    }
    super::write_identifier(&mut output, relation.as_str());
    match condition {
        Datum::Null => {}
        value => {
            // `NEW` and `OLD` name the rule relation's row in the condition.
            let source = string(value)?;
            let joined = [
                super::deparse::Joined::rule_columns("new", rule_columns),
                super::deparse::Joined::rule_columns("old", rule_columns),
            ];
            let deparsed = super::deparse::deparse(
                &super::deparse::Context {
                    storage,
                    txid: transaction,
                    arena,
                    dependencies: None,
                    table: relation_table
                        .as_deref()
                        .map(|table| table as &dyn crate::sql::catalog::deparse::DeparseTable),
                    parameters: &[],
                    joined: &joined,
                    pretty,
                    qualify: false,
                    domain_value: None,
                    sublinks: None,
                    references: None,
                    folded: false,
                    order_targets: None,
                    bare: None,
                },
                source,
                super::deparse::Destination::Condition,
                arena,
            )?
            .ok_or_else(|| undeparsable_rule(name))?;
            let _ = write!(output, "\n   WHERE {deparsed}");
        }
    }
    let _ = write!(
        output,
        " DO {}",
        if boolean(values[5])? { "INSTEAD " } else { "" }
    );
    // `appendContextKeyword` drops trailing spaces before a line break.
    let write_action = |output: &mut StackStr<{ crate::storage::RULE_SQL_MAX + 512 }>,
                        index: usize| {
        let text = deparsed_actions[index];
        if text.starts_with('\n') {
            let kept = output.as_str().trim_end_matches(' ').len();
            output.truncate(kept);
        }
        let _ = output.write_str(text);
    };
    if actions == 0 {
        let _ = output.write_str("NOTHING;");
    } else if actions == 1 {
        write_action(&mut output, 0);
        let _ = output.write_char(';');
    } else {
        let _ = output.write_char('(');
        for index in 0..actions {
            write_action(&mut output, index);
            let _ = output.write_str(";\n");
        }
        let _ = output.write_str(");");
    }
    if output.is_truncated() {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "formatted rewrite rule exceeds static output capacity"
        ));
    }
    arena
        .alloc_str(output.as_str())
        .map(Some)
        .map_err(|_| arena_full())
}

/// A rule whose action or condition the deparser cannot print. Printing its
/// stored text instead would show names and forms PostgreSQL does not.
fn undeparsable_rule(name: &str) -> SqlError {
    sql_err!(
        sqlstate::FEATURE_NOT_SUPPORTED,
        "deparsing rewrite rule \"{}\" is not supported",
        name
    )
}
