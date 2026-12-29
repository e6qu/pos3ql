//! Durable routine identities for a domain CHECK expression.

use core::fmt::Write as _;

use crate::mem::arena::{Arena, ArenaFull};
use crate::sql::ast::{CallKind, Expr};
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql::types::ColType;
use crate::sql_err;
use crate::storage::{
    CHECK_SQL_MAX, CheckConstraint, DEFAULT_EXPR_MAX, FIRST_NORMAL_OBJECT_ID, SqlName, Storage,
};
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
        let source = super::enum_values::checks::bind::<CHECK_SQL_MAX>(
            source, base, storage, txid, false, arena,
        )?;
        let expression =
            super::enum_values::checks::resolve(source.as_str(), base, storage, txid, arena)?;
        let expression = super::parser::parse_expr(expression, arena)?;
        let mut sites = StackStr::<CHECK_SQL_MAX>::new();
        super::query::visit_expression_routines(
            expression,
            storage,
            txid,
            &super::exec::DomainValueCols(base),
            arena,
            |position, oid| write!(sites, "{position}:{oid} ").map_err(|_| full()),
        )?;
        if sites.is_empty() {
            return Ok(source);
        }
        let prefix = crate::stack_format!(CHECK_SQL_MAX, "{HEADER}{}\n", sites.as_str());
        if sites.is_truncated() || prefix.is_truncated() {
            return Err(full());
        }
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
    stored.write_str(prefix).map_err(|_| full())?;
    stored.write_str(expression).map_err(|_| full())?;
    if stored.is_truncated() {
        return Err(full());
    }
    Ok(stored)
}

pub(crate) fn rename_schema_expressions(
    default: &mut Option<StackStr<DEFAULT_EXPR_MAX>>,
    checks: &mut [CheckConstraint],
    old: SqlName,
    new: SqlName,
    arena: &Arena,
) -> Result<bool, SqlError> {
    let mut changed = false;
    if let Some(default) = default {
        changed |=
            super::enum_values::checks::rename_default_schema(default, &mut [], old, new, arena)?;
    }
    for check in checks {
        changed |= rename_check_schema(&mut check.expression, old, new, arena)?;
    }
    Ok(changed)
}

fn rename_check_schema(
    source: &mut StackStr<CHECK_SQL_MAX>,
    old: SqlName,
    new: SqlName,
    arena: &Arena,
) -> Result<bool, SqlError> {
    let (_, expression) = split(source.as_str())?;
    let expression = super::enum_values::checks::check_sql_source(expression);
    let prefix = &source.as_str()[..source.len() - expression.len()];
    let mut rewritten = StackStr::<CHECK_SQL_MAX>::from_str(expression);
    let changed = crate::storage::rename_schema_qualified_sql(
        &mut rewritten,
        &mut [],
        old,
        new,
        super::parser::StoredSqlKind::Expression,
        arena,
    )?;
    if changed {
        *source = with_expression(prefix, rewritten.as_str())?;
    }
    Ok(changed)
}

pub(crate) fn for_each_routine(
    source: &str,
    mut visit: impl FnMut(i32) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let (prefix, _) = split(source)?;
    let sites = sites(prefix);
    for (index, site) in sites.clone().enumerate() {
        let (_, oid) = site?;
        if !sites
            .clone()
            .take(index)
            .any(|prior| prior.is_ok_and(|(_, prior)| prior == oid))
        {
            visit(oid)?;
        }
    }
    Ok(())
}

fn sites(prefix: &str) -> impl Iterator<Item = Result<(usize, i32), SqlError>> + Clone + '_ {
    prefix
        .strip_prefix(HEADER)
        .unwrap_or("")
        .split_ascii_whitespace()
        .map(|site| {
            let (position, oid) = site.split_once(':').ok_or_else(invalid_binding)?;
            let position = position.parse().map_err(|_| invalid_binding())?;
            let oid = oid.parse::<i32>().map_err(|_| invalid_binding())?;
            if oid < FIRST_NORMAL_OBJECT_ID {
                return Err(invalid_binding());
            }
            Ok((position, oid))
        })
}

pub(crate) fn bind_calls<'a>(
    source: &str,
    expression: &'a Expr<'a>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    let (prefix, _) = split(source)?;
    if prefix.is_empty() {
        return Ok(expression);
    }
    let mut selected = sites(prefix).peekable();
    let mut ordinal = 0;
    let expression = restore_calls(expression, arena, &mut |node| {
        if !matches!(
            node,
            Expr::Call {
                kind: CallKind::Routine,
                ..
            }
        ) {
            return Ok(None);
        }
        let position = ordinal;
        ordinal += 1;
        let Some(next) = selected.peek() else {
            return Ok(None);
        };
        let (expected, oid) = *next.as_ref().map_err(|_| invalid_binding())?;
        if position < expected {
            return Ok(None);
        }
        if position != expected {
            return Err(invalid_binding().into());
        }
        selected.next();
        let slot = storage.routine_slot_by_oid(oid, txid).ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "stored domain CHECK routine no longer exists"
            )
        })?;
        let routine = storage.routine_for(slot, txid);
        let name = arena.alloc_str_display(format_args!(
            "{}.{}",
            routine.schema_for(txid).as_str(),
            routine.name_for(txid).as_str()
        ))?;
        Ok(Some((name, oid)))
    })
    .map_err(|error| error.0)?;
    if selected.next().is_some() {
        return Err(invalid_binding());
    }
    Ok(expression)
}

/// Rewrites nested calls in the same visit order used when capturing their
/// identities. Schema and field renames can change offsets in the SQL text.
fn restore_calls<'a>(
    expression: &'a Expr<'a>,
    arena: &'a Arena,
    bind: &mut impl FnMut(&Expr<'a>) -> Result<Option<(&'a str, i32)>, RewriteError>,
) -> Result<&'a Expr<'a>, RewriteError> {
    super::ast::rewrite_expression(expression, arena, &mut |node| {
        let Some((name, oid)) = bind(node)? else {
            return Ok(None);
        };
        let mut copied = *super::ast::rewrite_expression(node, arena, &mut |child| {
            if core::ptr::eq(child, node) {
                return Ok(None);
            }
            restore_calls(child, arena, bind).map(Some)
        })?;
        let Expr::Call {
            name: current,
            bound_oid,
            ..
        } = &mut copied
        else {
            return Err(invalid_binding().into());
        };
        *current = name;
        *bound_oid = Some(oid);
        Ok(Some(arena.alloc(copied)?))
    })
}

struct RewriteError(SqlError);

impl From<SqlError> for RewriteError {
    fn from(error: SqlError) -> Self {
        Self(error)
    }
}

impl From<ArenaFull> for RewriteError {
    fn from(_: ArenaFull) -> Self {
        Self(crate::sql::query::arena_full_pub())
    }
}

fn invalid_binding() -> SqlError {
    sql_err!(
        sqlstate::INTERNAL_ERROR,
        "invalid domain CHECK routine binding"
    )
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
