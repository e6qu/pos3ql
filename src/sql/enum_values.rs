//! Resolve durable enum and sequence identities in selected catalog images.

pub(crate) mod checks;

use crate::mem::arena::Arena;
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql::types::Datum;
use crate::sql_err;
use crate::storage::Storage;

pub(crate) fn resolve<'a>(
    value: Datum<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let Datum::Enum {
        slot,
        member,
        label,
        ..
    } = value
    else {
        return Ok(value);
    };
    let corrupt = || {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "stored enum member has no catalog identity"
        )
    };
    let definition = storage
        .read_enum_definition(
            crate::storage::TypeDefinitionTarget::by_creation(
                storage,
                crate::storage::NamedTypeKind::Enum,
                slot,
            )?,
            txid,
        )?
        .ok_or_else(corrupt)?;
    if !definition.visible_to(txid) {
        return Err(corrupt());
    }
    let index = match member {
        Some(index) => index.ordinal() as usize,
        None => definition
            .members()
            .position(|candidate| {
                candidate
                    .legacy_label
                    .is_some_and(|legacy| legacy.as_str() == label)
            })
            .ok_or_else(corrupt)?,
    };
    let selected = definition.members().nth(index).ok_or_else(corrupt)?;
    let current_label = if selected.label.as_str() == label {
        label
    } else {
        arena.alloc_str(selected.label.as_str()).map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "enum value exceeds the statement arena"
            )
        })?
    };
    Ok(Datum::Enum {
        slot,
        member: Some(
            crate::sql::types::EnumMemberId::from_ordinal(index as u32)
                .expect("validated enum member ordinal"),
        ),
        sort: selected.sort,
        label: current_label,
    })
}

/// `enum_in`'s error, naming the type as `format_type_be` does: qualified
/// unless its schema's search path finds it.
pub(crate) fn invalid_input(
    storage: &Storage,
    txid: u32,
    creation: crate::storage::TypeCreation,
    label: &str,
) -> SqlError {
    let name = crate::sql::catalog::user_type_name_fixed(
        storage,
        txid,
        crate::sql::types::oid::enum_oid(creation),
    );
    match name {
        Ok(Some(name)) => sql_err!(
            sqlstate::INVALID_TEXT_REPRESENTATION,
            "invalid input value for enum {}: \"{}\"",
            name.as_str(),
            label
        ),
        Ok(None) => sql_err!(sqlstate::INTERNAL_ERROR, "enum type has no catalog name"),
        Err(error) => error,
    }
}

pub(crate) fn sort(value: Datum<'_>, storage: &Storage, txid: u32) -> Result<f64, SqlError> {
    let Datum::Enum {
        slot,
        member,
        label,
        ..
    } = value
    else {
        unreachable!()
    };
    let corrupt = || {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "stored enum member has no catalog identity"
        )
    };
    let definition = storage
        .read_enum_definition(
            crate::storage::TypeDefinitionTarget::by_creation(
                storage,
                crate::storage::NamedTypeKind::Enum,
                slot,
            )?,
            txid,
        )?
        .ok_or_else(corrupt)?;
    let member = match member {
        Some(index) => definition.members().nth(index.ordinal() as usize),
        None => definition.members().find(|member| {
            member
                .legacy_label
                .is_some_and(|legacy| legacy.as_str() == label)
        }),
    };
    member.map(|member| member.sort).ok_or_else(corrupt)
}

/// The `pg_enum` OID of the label `value` holds, which `hashenum` hashes.
pub(crate) fn member_oid(value: &Datum<'_>, storage: &Storage, txid: u32) -> Result<u32, SqlError> {
    let Datum::Enum {
        slot,
        member,
        label,
        ..
    } = *value
    else {
        unreachable!("member_oid of a value that is not an enum")
    };
    let corrupt = || {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "stored enum member has no catalog identity"
        )
    };
    let definition = storage
        .read_enum_definition(
            crate::storage::TypeDefinitionTarget::by_creation(
                storage,
                crate::storage::NamedTypeKind::Enum,
                slot,
            )?,
            txid,
        )?
        .ok_or_else(corrupt)?;
    let selected = match member {
        Some(index) => definition.members().nth(index.ordinal() as usize),
        None => definition.members().find(|member| {
            member
                .legacy_label
                .is_some_and(|legacy| legacy.as_str() == label)
        }),
    };
    let identity = selected
        .and_then(|member| member.identity)
        .ok_or_else(corrupt)?;
    Ok(identity.oid() as u32)
}

// The prefix is not SQL. Only catalog writers create this durable grammar;
// client comments cannot forge a binding.
const QUERY_HEADER: &str = "pos3ql-bound-query-v1\n";

pub(crate) fn is_bound_query(source: &str) -> bool {
    source.starts_with(QUERY_HEADER)
}

pub(crate) fn query_binding_source(source: &str) -> Result<&str, SqlError> {
    if let Some(body) = source.strip_prefix(QUERY_HEADER) {
        return Ok(body);
    }
    if source.starts_with("pos3ql-bound-query-") {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "unsupported stored query encoding"
        ));
    }
    Ok(source)
}

#[derive(Clone, Copy)]
struct QueryToken<'a> {
    token: super::lexer::Tok<'a>,
    start: usize,
    end: usize,
}

fn query_tokens<'a>(source: &'a str, arena: &'a Arena) -> Result<&'a [QueryToken<'a>], SqlError> {
    use super::lexer::{Lexer, Tok};
    let lexical = |error: super::lexer::LexError| {
        sql_err!(
            error.kind.sqlstate(),
            "invalid stored SQL at byte {}: {}",
            error.at,
            error.message
        )
    };
    let mut lexer = Lexer::new(source, arena);
    let mut count = 0;
    while lexer.next_token().map_err(lexical)? != Tok::Eof {
        count += 1;
    }
    let tokens = arena
        .alloc_slice_with(count, |_| QueryToken {
            token: Tok::Eof,
            start: 0,
            end: 0,
        })
        .map_err(|_| super::query::arena_full_pub())?;
    let mut lexer = Lexer::new(source, arena);
    for token in tokens.iter_mut() {
        token.token = lexer.next_token().map_err(lexical)?;
        token.start = lexer.token_start();
        token.end = lexer.token_end();
    }
    Ok(tokens)
}

fn string_parameter_positions<'a>(
    tokens: &[QueryToken<'_>],
    offset: usize,
    arena: &'a Arena,
) -> Result<&'a [usize], SqlError> {
    let count = tokens
        .iter()
        .filter(|token| matches!(token.token, super::lexer::Tok::Str(_)))
        .count();
    let positions = arena
        .alloc_slice_with(count, |_| 0)
        .map_err(|_| super::query::arena_full_pub())?;
    let mut index = 0;
    for token in tokens {
        if matches!(token.token, super::lexer::Tok::Str(_)) {
            positions[index] = token.start.checked_add(offset).ok_or_else(|| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "stored literal position is too large"
                )
            })?;
            index += 1;
        }
    }
    Ok(positions)
}

fn write_name<const N: usize>(output: &mut crate::util::StackStr<N>, name: &str) {
    use core::fmt::Write;
    let _ = output.write_char('"');
    for character in name.chars() {
        if character == '"' {
            let _ = output.write_char('"');
        }
        let _ = output.write_char(character);
    }
    let _ = output.write_char('"');
}

/// Keeps the written spacing between tokens. A comment becomes a space, so
/// only this writer's markers can appear between bound tokens.
fn write_gap<const N: usize>(output: &mut crate::util::StackStr<N>, gap: &str) {
    use core::fmt::Write;
    let _ = output.write_str(if gap.chars().all(char::is_whitespace) {
        gap
    } else {
        " "
    });
}

/// The binding of a literal `label` that analysis typed as `oid`: the
/// dependency on its enum type, added when missing, and the member it names,
/// with the type's name for the cast a bound literal is written with.
fn enum_binding(
    oid: i32,
    label: &str,
    storage: &Storage,
    txid: u32,
    dependencies: &mut crate::storage::StoredQueryDependencies,
    legacy: bool,
) -> Result<
    Option<(
        usize,
        usize,
        crate::storage::SqlName,
        crate::storage::SqlName,
    )>,
    SqlError,
> {
    use crate::storage::{DependencyClass, StoredQueryDependency};
    let Some((crate::storage::NamedTypeKind::Enum, creation, false)) =
        crate::storage::NamedTypeKind::from_oid(oid)
    else {
        return Ok(None);
    };
    let result = storage
        .routine_result_for_oid(oid, txid)
        .ok_or_else(|| sql_err!(sqlstate::UNDEFINED_OBJECT, "enum type does not exist"))?;
    let reference =
        crate::storage::TypeReference::from_bound_name(result.user_type.ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "enum type has no source identity"
            )
        })?)?;
    let slot = usize::from(reference.catalog_slot());
    let definition = storage
        .read_enum_definition(crate::storage::TypeDefinitionTarget::Bound(reference), txid)?
        .ok_or_else(|| sql_err!(sqlstate::UNDEFINED_OBJECT, "enum type does not exist"))?;
    let member = definition
        .members()
        .position(|member| {
            if legacy {
                member.legacy_label.is_some_and(|old| old.as_str() == label)
            } else {
                member.label.as_str() == label
            }
        })
        .ok_or_else(|| invalid_input(storage, txid, definition.creation(), label))?;
    if !legacy {
        super::exec::ensure_enum_value_is_safe(storage, creation, label, txid)?;
    }
    let existing = dependencies.view().entries().iter().position(|dependency| {
        dependency.class == DependencyClass::Enum
            && dependency.identity == crate::storage::StoredDependencyIdentity::Type(reference)
    });
    let dependency = match existing {
        Some(index) => index,
        None => {
            let index = dependencies.view().entries().len();
            dependencies.push(StoredQueryDependency {
                class: DependencyClass::Enum,
                slot: slot as u16,
                identity: crate::storage::StoredDependencyIdentity::Type(reference),
                referenced_columns: crate::storage::ColumnSet::EMPTY,
                written_columns: crate::storage::ColumnSet::EMPTY,
                schema: definition.schema,
                name: definition.name,
                referenced_schema: definition.schema,
                referenced_name: definition.name,
            })?;
            index
        }
    };
    let referenced = dependencies.view().entries()[dependency];
    Ok(Some((
        dependency,
        member,
        referenced.referenced_schema,
        referenced.referenced_name,
    )))
}

pub(crate) fn bind_query<const N: usize>(
    source: &str,
    storage: &Storage,
    txid: u32,
    path: crate::storage::PathContext,
    dependencies: &mut crate::storage::StoredQueryDependencies,
    legacy: bool,
    arena: &Arena,
) -> Result<crate::util::StackStr<N>, SqlError> {
    use super::lexer::Tok;
    use core::fmt::Write;
    let tokens = query_tokens(source, arena)?;
    let count = tokens
        .iter()
        .filter(|token| matches!(token.token, Tok::Str(_)))
        .count();
    if count == 0 || !storage.has_visible_enums(txid) {
        return Ok(crate::util::StackStr::from_str(source));
    }
    let positions = string_parameter_positions(tokens, 0, arena)?;
    let query_source = arena
        .alloc_str(source)
        .map_err(|_| super::query::arena_full_pub())?;
    let select = super::parser::parse_query_with_string_parameters(query_source, arena, positions)?;
    let oids = arena
        .alloc_slice_with(count, |_| super::types::oid::UNKNOWN)
        .map_err(|_| super::query::arena_full_pub())?;
    let captured_types = |name: &str| super::query::captured_type_oid(name, dependencies.view());
    super::param_types::infer_declared(
        storage,
        &super::ast::Stmt::Select(*select),
        txid,
        oids,
        Some(&captured_types),
        arena,
    );
    let select =
        super::query::expand_stored_query(select, storage, txid, path, dependencies.view(), arena)?;
    let _ = super::param_types::infer(
        storage,
        &super::ast::Stmt::Select(*select),
        txid,
        arena,
        oids,
    );
    let mut output = crate::util::StackStr::<N>::new();
    let _ = output.write_str(QUERY_HEADER);
    let mut parameter = 0;
    let mut any_binding = false;
    let mut previous = 0;
    for (index, token) in tokens.iter().enumerate() {
        write_gap(&mut output, &source[previous..token.start]);
        previous = token.end;
        let mut binding = None;
        if let Tok::Str(label) = token.token {
            let oid = oids[parameter];
            parameter += 1;
            binding = enum_binding(oid, label, storage, txid, dependencies, legacy)?;
            any_binding |= binding.is_some();
        }
        if let Some((dependency, member, _, _)) = binding {
            let _ = write!(output, "/*p3e:{dependency}:{member}*/");
        }
        let _ = output.write_str(&source[token.start..token.end]);
        // A literal the query did not cast itself is cast to the type it was
        // resolved to, so the respelled member keeps that type.
        let cast = tokens
            .get(index + 1)
            .is_some_and(|next| next.token == Tok::Op("::"));
        if let Some((_, _, schema, name)) = binding.filter(|_| !cast) {
            let _ = output.write_str("::");
            if !schema.as_str().is_empty() {
                write_name(&mut output, schema.as_str());
                let _ = output.write_char('.');
            }
            write_name(&mut output, name.as_str());
        }
    }
    write_gap(&mut output, &source[previous..]);
    if !any_binding {
        return Ok(crate::util::StackStr::from_str(source));
    }
    if output.is_truncated() {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "stored enum binding exceeds {} bytes",
            N
        ));
    }
    let inputs = dependencies
        .type_inputs()
        .detached_bindings(crate::storage::StoredInputSection::Query, arena)?;
    if !inputs.is_empty() {
        let encoded_source = query_binding_source(output.as_str())?;
        let inputs = super::type_inputs::rebase(
            source,
            encoded_source,
            super::parser::StoredSqlKind::Statements,
            inputs,
            |name| {
                Ok(super::query::captured_type_oid(name, dependencies.view())
                    .or_else(|| super::type_inputs::target_oid(storage, txid, name)))
            },
            arena,
        )?;
        let root = storage.capture_stored_type_inputs(
            &[crate::storage::StoredInputSource {
                section: crate::storage::StoredInputSection::Query,
                sql: encoded_source,
                bindings: inputs,
            }],
            dependencies.view(),
        )?;
        dependencies.set_type_inputs(root);
    }
    Ok(output)
}

/// An SQL-standard routine body with each enum literal bound to the member
/// it names, as stored view queries bind theirs: a `/*p3e:dependency:member*/`
/// marker before the literal, which names the enum through a dependency
/// added to `dependencies`. Renaming the member respells the literal
/// ([`rename_bound_member`]). Comments become spaces, so only this
/// writer's markers appear in a stored body.
#[allow(clippy::too_many_arguments)]
pub(crate) fn bind_routine_body<const N: usize>(
    body_kind: crate::storage::RoutineBodyKind,
    body: &str,
    routine_name: &str,
    arguments: &[crate::storage::RoutineArgumentDef],
    storage: &Storage,
    txid: u32,
    dependencies: &mut crate::storage::StoredQueryDependencies,
    arena: &Arena,
) -> Result<crate::util::StackStr<N>, SqlError> {
    use super::lexer::Tok;
    let tokens = query_tokens(body, arena)?;
    let count = tokens
        .iter()
        .filter(|token| matches!(token.token, Tok::Str(_)))
        .count();
    let mut oids: &mut [i32] = &mut [];
    if count != 0 && storage.has_visible_enums(txid) {
        let prefix = match body_kind {
            crate::storage::RoutineBodyKind::Return => "SELECT ",
            crate::storage::RoutineBodyKind::Atomic => "",
            crate::storage::RoutineBodyKind::String => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "a string routine body has no bound literals"
                ));
            }
        };
        let positions = string_parameter_positions(tokens, prefix.len(), arena)?;
        let text = arena
            .alloc_str_display(format_args!("{prefix}{body}"))
            .map_err(|_| super::query::arena_full_pub())?;
        let name = arena
            .alloc_str(routine_name)
            .map_err(|_| super::query::arena_full_pub())?;
        let statements = super::parser::parse_routine_body_with_string_parameters(
            text, arena, positions, name, arguments,
        )?;
        oids = arena
            .alloc_slice_with(arguments.len() + count, |index| {
                arguments
                    .get(index)
                    .map_or(super::types::oid::UNKNOWN, |argument| {
                        storage
                            .routine_type_oid(argument.ctype, argument.user_type, txid)
                            .unwrap_or(super::types::oid::UNKNOWN)
                    })
            })
            .map_err(|_| super::query::arena_full_pub())?;
        let catalog = super::query::storage_catalog(storage, arena, txid);
        let _formal = super::exec::enter_routine_parameter_types(
            arguments,
            Some(&catalog),
            crate::sql::ast::Collation::None,
        )?;
        for statement in statements {
            let _ = super::param_types::infer(storage, statement, txid, arena, oids);
        }
    }
    write_bound_literals(
        body,
        tokens,
        oids,
        arguments.len(),
        storage,
        txid,
        dependencies,
    )
}

/// A routine parameter's `DEFAULT` expression, bound as
/// [`bind_routine_body`] binds a body: the expression is converted to the
/// parameter's type `target_oid`, which types a bare literal.
pub(crate) fn bind_routine_default<const N: usize>(
    default: &str,
    target_oid: i32,
    storage: &Storage,
    txid: u32,
    dependencies: &mut crate::storage::StoredQueryDependencies,
    arena: &Arena,
) -> Result<crate::util::StackStr<N>, SqlError> {
    use super::lexer::Tok;
    let tokens = query_tokens(default, arena)?;
    let count = tokens
        .iter()
        .filter(|token| matches!(token.token, Tok::Str(_)))
        .count();
    let mut oids: &mut [i32] = &mut [];
    if count != 0 && storage.has_visible_enums(txid) {
        const PREFIX: &str = "SELECT ";
        let positions = string_parameter_positions(tokens, PREFIX.len(), arena)?;
        let text = arena
            .alloc_str_display(format_args!("{PREFIX}{default}"))
            .map_err(|_| super::query::arena_full_pub())?;
        let select = super::parser::parse_query_with_string_parameters(text, arena, positions)?;
        oids = arena
            .alloc_slice_with(count, |_| super::types::oid::UNKNOWN)
            .map_err(|_| super::query::arena_full_pub())?;
        if let [
            super::ast::SelectItem::Expr {
                expression: super::ast::Expr::Param(index),
                ..
            },
        ] = select.items
            && let Some(slot) = (*index as usize)
                .checked_sub(1)
                .and_then(|at| oids.get_mut(at))
        {
            *slot = target_oid;
        }
        let _ = super::param_types::infer(
            storage,
            &super::ast::Stmt::Select(*select),
            txid,
            arena,
            oids,
        );
    }
    write_bound_literals(default, tokens, oids, 0, storage, txid, dependencies)
}

/// `source` with a `/*p3e:dependency:member*/` marker before each literal
/// that `oids`, indexed from `first` in the literals' order, types as an
/// enum; other comments become spaces.
fn write_bound_literals<const N: usize>(
    source: &str,
    tokens: &[QueryToken<'_>],
    oids: &[i32],
    first: usize,
    storage: &Storage,
    txid: u32,
    dependencies: &mut crate::storage::StoredQueryDependencies,
) -> Result<crate::util::StackStr<N>, SqlError> {
    use super::lexer::Tok;
    use core::fmt::Write;
    let mut output = crate::util::StackStr::<N>::new();
    let mut parameter = first;
    let mut previous = 0;
    for token in tokens {
        write_gap(&mut output, &source[previous..token.start]);
        previous = token.end;
        let mut binding = None;
        if let Tok::Str(label) = token.token {
            if let Some(&oid) = oids.get(parameter) {
                binding = enum_binding(oid, label, storage, txid, dependencies, false).map_err(
                    |error| {
                        super::error_position::at_subject(error, &source[token.start..token.end])
                    },
                )?;
            }
            parameter += 1;
        }
        if let Some((dependency, member, _, _)) = binding {
            let _ = write!(output, "/*p3e:{dependency}:{member}*/");
        }
        // The literal keeps its context, which types the respelled member as
        // it typed the original; a written cast would not follow the type's
        // renames.
        let _ = output.write_str(&source[token.start..token.end]);
    }
    write_gap(&mut output, &source[previous..]);
    if output.is_truncated() {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "routine definition exceeds {} bytes",
            N
        ));
    }
    Ok(output)
}

/// A bound routine body or parameter default, `body`, with each literal
/// bound to member `member` of the enum `creation` respelled as `label`;
/// `None` when it binds no such literal.
/// Calls `each` with the dependency index each bound literal's
/// `/*p3e:dependency:member*/` marker in `source` names.
pub(crate) fn bound_dependencies(
    source: &str,
    arena: &Arena,
    each: &mut dyn FnMut(usize),
) -> Result<(), SqlError> {
    let mut previous = 0;
    for token in query_tokens(source, arena)? {
        if let Some(dependency) = source[previous..token.start]
            .trim()
            .strip_prefix("/*p3e:")
            .and_then(|binding| binding.split_once(':'))
            .and_then(|(dependency, _)| dependency.parse::<usize>().ok())
        {
            each(dependency);
        }
        previous = token.end;
    }
    Ok(())
}

pub(crate) fn rename_bound_member<const N: usize>(
    body: &str,
    dependencies: crate::storage::StoredQueryDependencyView<'_>,
    creation: crate::storage::TypeCreation,
    member: usize,
    label: &str,
    arena: &Arena,
) -> Result<Option<crate::util::StackStr<N>>, SqlError> {
    use core::fmt::Write;
    let tokens = query_tokens(body, arena)?;
    let mut output = crate::util::StackStr::<N>::new();
    let mut changed = false;
    let mut previous = 0;
    for token in tokens {
        let gap = &body[previous..token.start];
        let _ = output.write_str(gap);
        previous = token.end;
        let bound = gap
            .trim()
            .strip_prefix("/*p3e:")
            .and_then(|gap| gap.strip_suffix("*/"))
            .and_then(|binding| binding.split_once(':'))
            .and_then(|(dependency, bound)| {
                Some((
                    dependency.parse::<usize>().ok()?,
                    bound.parse::<usize>().ok()?,
                ))
            });
        let renamed =
            matches!(token.token, super::lexer::Tok::Str(_))
                && bound.is_some_and(|(dependency, bound)| {
                    bound == member
                    && dependencies.entries().get(dependency).is_some_and(|dependency| {
                        dependency.class == crate::storage::DependencyClass::Enum
                            && matches!(
                                dependency.identity,
                                crate::storage::StoredDependencyIdentity::Type(reference)
                                    if reference.kind() == crate::storage::NamedTypeKind::Enum
                                        && reference.creation() == creation
                            )
                    })
                });
        if renamed {
            changed = true;
            let _ = output.write_str("E'");
            for character in label.chars() {
                if matches!(character, '\'' | '\\') {
                    let _ = output.write_char(character);
                }
                let _ = output.write_char(character);
            }
            let _ = output.write_char('\'');
        } else {
            let _ = output.write_str(&body[token.start..token.end]);
        }
    }
    let _ = output.write_str(&body[previous..]);
    if output.is_truncated() {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "routine definition exceeds {} bytes",
            N
        ));
    }
    Ok(changed.then_some(output))
}

pub(crate) fn resolve_query<const N: usize>(
    source: &str,
    storage: &Storage,
    txid: u32,
    path: crate::storage::PathContext,
    dependencies: &mut crate::storage::StoredQueryDependencies,
    arena: &Arena,
) -> Result<crate::util::StackStr<N>, SqlError> {
    use super::lexer::Tok;
    use core::fmt::Write;
    let legacy;
    let source = if let Some(source) = source.strip_prefix(QUERY_HEADER) {
        source
    } else {
        if source.starts_with("pos3ql-bound-query-") {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "unsupported stored query encoding"
            ));
        }
        legacy = bind_query::<N>(source, storage, txid, path, dependencies, true, arena)?;
        let Some(source) = legacy.as_str().strip_prefix(QUERY_HEADER) else {
            return Ok(legacy);
        };
        source
    };
    let tokens = query_tokens(source, arena)?;
    let mut output = crate::util::StackStr::<N>::new();
    let mut previous = 0;
    for token in tokens {
        let gap = &source[previous..token.start];
        let binding = gap
            .trim()
            .strip_prefix("/*p3e:")
            .and_then(|gap| gap.strip_suffix("*/"));
        // The gap keeps the written spacing; a binding is not SQL.
        let _ = output.write_str(match binding {
            Some(_) => &gap[..gap.len() - gap.trim_start().len()],
            None => gap,
        });
        if let Some(binding) = binding {
            if !matches!(token.token, Tok::Str(_)) {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "stored enum binding does not precede a literal"
                ));
            }
            let (dependency, member) = binding
                .split_once(':')
                .and_then(|(dependency, member)| {
                    Some((
                        dependency.parse::<usize>().ok()?,
                        member.parse::<usize>().ok()?,
                    ))
                })
                .ok_or_else(|| sql_err!(sqlstate::INTERNAL_ERROR, "invalid stored enum binding"))?;
            let dependency = dependencies
                .view()
                .entries()
                .get(dependency)
                .copied()
                .filter(|dependency| dependency.class == crate::storage::DependencyClass::Enum)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "stored enum binding has no type dependency"
                    )
                })?;
            let crate::storage::StoredDependencyIdentity::Type(reference) = dependency.identity
            else {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "stored enum binding has no captured type source"
                ));
            };
            let definition = storage
                .read_enum_definition(crate::storage::TypeDefinitionTarget::Bound(reference), txid)?
                .expect("a bound type read reports absence as an error");
            let member = definition.members().nth(member).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "stored enum binding has no member"
                )
            })?;
            let _ = output.write_str("E'");
            for character in member.label.as_str().chars() {
                if matches!(character, '\'' | '\\') {
                    let _ = output.write_char(character);
                }
                let _ = output.write_char(character);
            }
            let _ = output.write_char('\'');
        } else {
            let _ = output.write_str(&source[token.start..token.end]);
        }
        previous = token.end;
    }
    let _ = output.write_str(&source[previous..]);
    if output.is_truncated() {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "resolved stored enum binding exceeds {} bytes",
            N
        ));
    }
    Ok(output)
}

pub(crate) fn legacy_identity(
    slot: crate::storage::TypeCreation,
    label: &str,
    storage: &Storage,
    txid: u32,
) -> Result<u32, SqlError> {
    let corrupt = || {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "stored enum member has no catalog identity"
        )
    };
    storage
        .read_enum_definition(
            crate::storage::TypeDefinitionTarget::by_creation(
                storage,
                crate::storage::NamedTypeKind::Enum,
                slot,
            )?,
            txid,
        )?
        .ok_or_else(corrupt)?
        .members()
        .position(|member| {
            member
                .legacy_label
                .is_some_and(|legacy| legacy.as_str() == label)
        })
        .map(|index| index as u32)
        .ok_or_else(corrupt)
}

struct SqlString<'a>(&'a str);

impl core::fmt::Display for SqlString<'_> {
    fn fmt(&self, output: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use core::fmt::Write;
        output.write_str("E'")?;
        for character in self.0.chars() {
            if matches!(character, '\'' | '\\') {
                output.write_char(character)?;
            }
            output.write_char(character)?;
        }
        output.write_char('\'')
    }
}

/// Catalog SQL must follow a frozen value's identity, just like execution.
/// Render captured enum and sequence identities with their current SQL names.
pub(crate) fn default_expression<'a>(
    default: &crate::storage::ColumnDefault,
    base: Option<crate::sql::types::ColType>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Option<&'a str>, SqlError> {
    let Some(expression) = default.expression() else {
        return Ok(None);
    };
    if default.constant().is_none() && !checks::is_bound(expression.as_str()) {
        let parsed = crate::sql::parser::parse_expr(expression.as_str(), arena)?;
        if let crate::sql::ast::Expr::Call {
            name: "pg_catalog.nextval",
            args: [argument],
            ..
        } = parsed
            && let crate::sql::ast::Expr::Cast {
                operand: crate::sql::ast::Expr::Str(reference),
                type_name: "regclass" | "pg_catalog.regclass",
                ..
            } = argument
            && let Ok(oid) = reference.parse::<u32>()
        {
            if super::catalog::sequence_slot_by_oid(storage, txid, oid as i32).is_none() {
                return Err(sql_err!(
                    sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "column default sequence identity is no longer present"
                ));
            }
            let name = super::catalog::relname_text(storage, txid, oid as i32, arena)?.ok_or_else(
                || {
                    sql_err!(
                        sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        "column default sequence identity is no longer present"
                    )
                },
            )?;
            let literal = super::eval::quote_literal_str(name, arena)?;
            return arena
                .alloc_str_display(format_args!("nextval({literal}::regclass)"))
                .map(Some)
                .map_err(|_| super::query::arena_full_pub());
        }
    }
    if default.constant().is_none() {
        if let Some(base) = base {
            return checks::describe_default(expression.as_str(), base, storage, txid, arena)
                .map(Some);
        }
        if checks::is_bound(expression.as_str()) {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "bound enum default has no declared base type"
            ));
        }
    }
    let copy_original = || checks::canonical_display(expression.as_str(), arena).map(Some);
    let Some(constant) = default.constant() else {
        return copy_original();
    };
    let cached = constant.as_datum();
    // A `reg*` constant keeps its object's identifier and prints that
    // object's current name, like PostgreSQL's Const.
    if let Datum::RegObject {
        type_oid,
        referenced_oid,
        ..
    } = cached
        && let Some(ctype) = super::types::ColType::from_oid(type_oid)
    {
        let catalog = super::query::storage_catalog(storage, arena, txid);
        let current = super::eval::regobject_cast(
            Datum::Oid(referenced_oid as u32),
            ctype,
            Some(&catalog),
            arena,
        )?;
        let value = arena
            .alloc_str_display(current)
            .map_err(|_| super::query::arena_full_pub())?;
        return arena
            .alloc_str_display(format_args!("{}::{}", SqlString(value), ctype.name()))
            .map(Some)
            .map_err(|_| super::query::arena_full_pub());
    }
    if !matches!(cached, Datum::Enum { .. })
        && !matches!(cached, Datum::Array { element, .. } if matches!(element.to_coltype(), super::types::ColType::Enum(_)))
    {
        return copy_original();
    }
    let catalog = super::query::storage_catalog(storage, arena, txid);
    let current = super::eval::materialize_enum_values(cached, Some(&catalog), arena)?;
    if current == cached {
        return copy_original();
    }
    let type_name = super::catalog::user_type_name_text(storage, txid, current.type_oid(), arena)?
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "enum default has no declared type"
            )
        })?;
    let value = arena
        .alloc_str_display(current)
        .map_err(|_| super::query::arena_full_pub())?;
    arena
        .alloc_str_display(format_args!("{}::{}", SqlString(value), type_name))
        .map(Some)
        .map_err(|_| super::query::arena_full_pub())
}

pub(crate) fn materialize<'a>(
    value: Datum<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let catalog = super::query::storage_catalog(storage, arena, txid);
    super::eval::materialize_enum_values(value, Some(&catalog), arena)
}
