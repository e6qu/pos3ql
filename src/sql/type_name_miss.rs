//! The one error for a type name no lookup resolved, in PostgreSQL's
//! `LookupTypeName` order: an explicit schema must exist (`3F000`) before the
//! type is missing from it (`42704`).
//!
//! Callers name the type as written: either the parser's composed spelling
//! (`schema.name`, `schema.name[]`, with `pg_catalog` kept only for a name
//! that is not a built-in type) or a separate schema and name.

use crate::sql::eval::{SqlError, sqlstate};
use crate::sql_err;
use crate::util::StackStr;

/// Why a written type name resolved to no type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TypeNameMiss<'a> {
    /// The written schema does not exist.
    Schema(&'a str),
    /// The schema exists (or none was written) but holds no such type.
    Type {
        schema: Option<&'a str>,
        name: &'a str,
    },
    /// The row type of a built-in relation (or its array type), which pos3ql
    /// does not provide as a named type.
    BuiltinRowType {
        schema: Option<&'a str>,
        name: &'a str,
    },
}

/// A built-in relation's row type as PostgreSQL's `format_type` names it:
/// qualified unless it is in `pg_catalog`.
pub(crate) fn builtin_row_type_name(schema: Option<&str>, name: &str) -> StackStr<NOTICE_BYTES> {
    match schema.filter(|schema| *schema != "pg_catalog") {
        Some(schema) => crate::stack_format!(NOTICE_BYTES, "{}.{}", schema, name),
        None => crate::stack_format!(NOTICE_BYTES, "{}", name),
    }
}

/// The bytes a skip notice needs: a quoted qualified name and its wording.
pub(crate) const NOTICE_BYTES: usize = 2 * crate::sql::lexer::MAX_IDENTIFIER_BYTES + 64;

impl<'a> TypeNameMiss<'a> {
    /// A miss for the parser's composed spelling of a type name, split as
    /// the type catalog splits it.
    pub(crate) fn of_written(written: &'a str, schema_exists: impl FnOnce(&str) -> bool) -> Self {
        let (schema, name) = split_type_name(written);
        Self::of_qualified(schema, name, schema_exists)
    }

    /// A miss for a type named by a separate optional schema and name.
    pub(crate) fn of_qualified(
        schema: Option<&'a str>,
        name: &'a str,
        schema_exists: impl FnOnce(&str) -> bool,
    ) -> Self {
        match schema {
            Some(schema) if !schema_exists(schema) => Self::Schema(schema),
            _ => Self::Type { schema, name },
        }
    }

    /// [`Self::of_written`] against the catalog `storage` shows `txid`.
    pub(crate) fn in_storage(
        storage: &crate::storage::Storage,
        txid: u32,
        written: &'a str,
    ) -> Self {
        Self::of_written(written, |schema| storage.namespace_exists(schema, txid))
            .with_builtin_relations(storage, txid)
    }

    /// [`Self::of_qualified`] against the catalog `storage` shows `txid`.
    pub(crate) fn qualified_in_storage(
        storage: &crate::storage::Storage,
        txid: u32,
        schema: Option<&'a str>,
        name: &'a str,
    ) -> Self {
        Self::of_qualified(schema, name, |schema| {
            storage.namespace_exists(schema, txid)
        })
        .with_builtin_relations(storage, txid)
    }

    /// A missing type named like a built-in relation is that relation's row
    /// type, or its array type.
    fn with_builtin_relations(self, storage: &crate::storage::Storage, txid: u32) -> Self {
        let Self::Type { schema, name } = self else {
            return self;
        };
        let relation = name.strip_suffix("[]").unwrap_or(name);
        if storage.resolve_relation(schema, relation, txid)
            == Some(crate::storage::ResolvedRelation::Catalog)
        {
            Self::BuiltinRowType { schema, name }
        } else {
            self
        }
    }

    /// The error PostgreSQL raises for this miss.
    pub(crate) fn error(self) -> SqlError {
        match self {
            Self::Schema(schema) => sql_err!(
                sqlstate::INVALID_SCHEMA_NAME,
                "schema \"{}\" does not exist",
                schema
            ),
            Self::Type {
                schema: Some(schema),
                name,
            } => sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "type \"{}.{}\" does not exist",
                schema,
                name
            ),
            Self::Type { schema: None, name } => sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "type \"{}\" does not exist",
                name
            ),
            Self::BuiltinRowType { schema, name } => sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "row type {} of a built-in relation is not supported",
                builtin_row_type_name(schema, name).as_str()
            ),
        }
    }

    /// The error for a routine parameter's type, which PostgreSQL's
    /// `interpret_function_parameter_list` names without quotes.
    pub(crate) fn parameter_error(self) -> SqlError {
        match self {
            Self::Schema(_) | Self::BuiltinRowType { .. } => self.error(),
            Self::Type {
                schema: Some(schema),
                name,
            } => sql_err!(
                sqlstate::UNDEFINED_OBJECT,
                "type {}.{} does not exist",
                schema,
                name
            ),
            Self::Type { schema: None, name } => {
                sql_err!(sqlstate::UNDEFINED_OBJECT, "type {} does not exist", name)
            }
        }
    }

    /// PostgreSQL's `IF EXISTS` notice for this miss. A built-in relation's
    /// row type exists, so naming it is refused rather than skipped.
    pub(crate) fn skip_notice(self) -> Result<StackStr<NOTICE_BYTES>, SqlError> {
        Ok(match self {
            Self::BuiltinRowType { .. } => return Err(self.error()),
            Self::Schema(schema) => crate::stack_format!(
                NOTICE_BYTES,
                "schema \"{}\" does not exist, skipping",
                schema
            ),
            Self::Type {
                schema: Some(schema),
                name,
            } => crate::stack_format!(
                NOTICE_BYTES,
                "type \"{}.{}\" does not exist, skipping",
                schema,
                name
            ),
            Self::Type { schema: None, name } => {
                crate::stack_format!(NOTICE_BYTES, "type \"{}\" does not exist, skipping", name)
            }
        })
    }
}

/// Whether `error` reports a type name that resolved to no type, so the
/// caller positions it at that name.
pub(crate) fn is_type_name_miss(error: &SqlError) -> bool {
    let message = error.message.as_str();
    match error.sqlstate.as_str() {
        sqlstate::UNDEFINED_OBJECT => {
            message.starts_with("type ") && message.ends_with(" does not exist")
        }
        sqlstate::INVALID_SCHEMA_NAME => message.starts_with("schema \""),
        _ => false,
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::TypeNameMiss;

    fn exists(schema: &str) -> bool {
        matches!(schema, "public" | "pg_catalog")
    }

    #[test]
    fn unknown_schema_precedes_unknown_type() {
        assert_eq!(
            TypeNameMiss::of_written("nope.int4", exists),
            TypeNameMiss::Schema("nope")
        );
        assert_eq!(
            TypeNameMiss::of_written("nope.int4[]", exists),
            TypeNameMiss::Schema("nope")
        );
        let miss = TypeNameMiss::of_written("public.nope[]", exists);
        assert_eq!(
            miss,
            TypeNameMiss::Type {
                schema: Some("public"),
                name: "nope[]"
            }
        );
        let error = TypeNameMiss::of_written("nope.int4", exists).error();
        assert_eq!(
            (error.sqlstate.as_str(), error.message.as_str()),
            ("3F000", "schema \"nope\" does not exist")
        );
        let error = miss.error();
        assert_eq!(
            (error.sqlstate.as_str(), error.message.as_str()),
            ("42704", "type \"public.nope[]\" does not exist")
        );
        assert!(super::is_type_name_miss(&error));
    }

    #[test]
    fn qualified_miss_names_schema_and_type() {
        let miss = TypeNameMiss::of_qualified(Some("public"), "t", exists);
        assert_eq!(
            miss.skip_notice().unwrap().as_str(),
            "type \"public.t\" does not exist, skipping"
        );
        assert_eq!(
            TypeNameMiss::of_qualified(Some("nope"), "t", exists)
                .skip_notice()
                .unwrap()
                .as_str(),
            "schema \"nope\" does not exist, skipping"
        );
        assert_eq!(
            TypeNameMiss::of_qualified(None, "t", exists)
                .error()
                .message
                .as_str(),
            "type \"t\" does not exist"
        );
    }
}

/// Splits the parser's composed spelling of a type name into its schema and
/// name. A part that itself holds a `.` is composed double-quoted
/// (`"my.schema".t`, `"a.b"`), so the split follows the first unquoted `.`.
pub(crate) fn split_type_name(written: &str) -> (Option<&str>, &str) {
    let unquote = |part: &'_ str| -> Option<(usize, usize)> {
        part.strip_prefix('"')?.find('"').map(|end| (1, end + 1))
    };
    if let Some((start, end)) = unquote(written) {
        let schema = &written[start..end];
        return match written[end + 1..].strip_prefix('.') {
            Some(base) => (
                Some(schema),
                unquote(base).map_or(base, |(start, end)| &base[start..end]),
            ),
            None => (None, schema),
        };
    }
    match written.split_once('.') {
        Some((schema, base)) => (
            Some(schema),
            unquote(base).map_or(base, |(start, end)| &base[start..end]),
        ),
        None => (None, written),
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod split_tests {
    use super::split_type_name;

    #[test]
    fn composed_type_names_split_at_the_first_unquoted_dot() {
        assert_eq!(split_type_name("t"), (None, "t"));
        assert_eq!(split_type_name("s.t"), (Some("s"), "t"));
        assert_eq!(split_type_name("\"a.b\".t"), (Some("a.b"), "t"));
        assert_eq!(split_type_name("s.\"t.u\""), (Some("s"), "t.u"));
        assert_eq!(split_type_name("\"a.b\""), (None, "a.b"));
    }
}
