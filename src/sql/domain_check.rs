//! Durable routine identities for a domain CHECK expression.

use core::fmt::Write as _;

use crate::mem::arena::Arena;
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql::types::ColType;
use crate::sql_err;
use crate::storage::{CHECK_SQL_MAX, FIRST_NORMAL_OBJECT_ID, Storage, StoredDependencyIdentity};
use crate::util::StackStr;

const HEADER: &str = "pos3ql-domain-check-v1\n";

pub(crate) fn bind(
    source: &str,
    base: ColType,
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<StackStr<CHECK_SQL_MAX>, SqlError> {
    let mark = arena.mark();
    let result = (|| {
        let expression = super::parser::parse_expr(source, arena)?;
        let mut dependencies = storage.empty_stored_query_dependencies(arena)?;
        super::query::collect_runtime_expression(
            expression,
            storage,
            txid,
            &mut dependencies,
            arena,
            &super::exec::DomainValueCols(base),
        )?;
        let source = super::enum_values::checks::bind::<CHECK_SQL_MAX>(
            source, base, storage, txid, false, arena,
        )?;
        let mut prefix = StackStr::<CHECK_SQL_MAX>::new();
        for (index, dependency) in dependencies.entries().iter().enumerate() {
            if let StoredDependencyIdentity::RoutineOid(oid) = dependency.identity
                && oid >= FIRST_NORMAL_OBJECT_ID
                && !dependencies.entries()[..index]
                    .iter()
                    .any(|earlier| earlier.identity == dependency.identity)
            {
                if prefix.as_str().is_empty() {
                    prefix.write_str(HEADER).map_err(full)?;
                }
                write!(prefix, "{oid} ").map_err(full)?;
            }
        }
        if prefix.as_str().is_empty() {
            return Ok(source);
        }
        prefix.write_char('\n').map_err(full)?;
        with_expression(prefix.as_str(), source.as_str())
    })();
    // The returned definition is inline and owns both its text and identities.
    unsafe { arena.rewind_to(mark) };
    result
}

pub(crate) fn split(source: &str) -> Result<(&str, &str), SqlError> {
    if let Some(body) = source.strip_prefix(HEADER)
        && let Some((identities, expression)) = body.split_once('\n')
    {
        return Ok((&source[..HEADER.len() + identities.len() + 1], expression));
    }
    if source.starts_with("pos3ql-domain-check-") {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "unsupported domain CHECK encoding"
        ));
    }
    Ok(("", source))
}

pub(crate) fn with_expression(
    prefix: &str,
    expression: &str,
) -> Result<StackStr<CHECK_SQL_MAX>, SqlError> {
    let mut stored = StackStr::new();
    stored.write_str(prefix).map_err(full)?;
    stored.write_str(expression).map_err(full)?;
    Ok(stored)
}

pub(crate) fn for_each_routine(
    source: &str,
    mut visit: impl FnMut(i32) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let (prefix, _) = split(source)?;
    let Some(identities) = prefix.strip_prefix(HEADER) else {
        return Ok(());
    };
    for identity in identities.split_ascii_whitespace() {
        let oid = identity
            .parse::<i32>()
            .ok()
            .filter(|oid| *oid >= FIRST_NORMAL_OBJECT_ID)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "invalid domain CHECK routine identity"
                )
            })?;
        visit(oid)?;
    }
    Ok(())
}

pub(crate) fn resolve<'a>(
    source: &str,
    base: ColType,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a str, SqlError> {
    let (_, expression) = split(source)?;
    super::enum_values::checks::resolve(expression, base, storage, txid, arena)
}

fn full() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "bound domain CHECK expression exceeds {} bytes",
        CHECK_SQL_MAX
    )
}
