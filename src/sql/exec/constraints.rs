//! Enforcing a table's constraints against the rows a statement writes.
//!
//! Uniqueness (the column flags, the multi-column keys and the secondary
//! indexes), NOT NULL, CHECK, and both sides of a foreign key: the child's
//! reference must exist, and a parent's delete or key change must be answered
//! by the referential action the constraint carries — which re-enters the DML
//! it came from, since CASCADE deletes and SET NULL updates are ordinary
//! writes on another table.

use core::ops::ControlFlow;

use crate::mem::arena::Arena;
use crate::sql::ast::Expr;
use crate::sql::eval::{
    ColumnLookup, EvalHooks, SqlError, compare_datums_collated, eval_full, hash_key_catalog,
    resolved_expression_collation, sqlstate,
};
use crate::sql::query::index_key_calls::KeyEvaluation;
use crate::sql::txn::TxnState;
use crate::sql::types::{ColType, Datum};
use crate::sql_err;
use crate::storage::{ColumnMeta, MAX_COLUMNS, NewRowId, SqlName, Storage, ValidationRead, rowenc};

use super::{RowCtx, check_not_null};

mod build_sort;
pub(crate) use build_sort::{
    BuildKeys, BuildRowVisit, LayoutKey, RebuildPhase, btree_build_layout, check_sorted_builds,
};
mod exclusion_build;
pub(crate) use exclusion_build::check_exclusion_build;

/// The longest prefix of one value PostgreSQL shows in a row description
/// (`ExecBuildSlotValueDescription`'s `maxfieldlen`).
const MAX_DESCRIBED_FIELD_BYTES: usize = 64;

/// A finished DETAIL, kept whole in the error text pool.
pub(crate) type DetailText = crate::sql::error_text::ErrorText;

/// Writes a DETAIL.
type DetailWriter = crate::sql::eval::DiagnosticWriter;

/// Writes `value`'s output text, cut to [`MAX_DESCRIBED_FIELD_BYTES`] at a
/// character boundary and followed by `...` when longer, as PostgreSQL
/// describes a failing row.
fn write_described_value(out: &mut DetailWriter, value: Datum<'_>) {
    use core::fmt::Write;
    struct Clip<'o> {
        out: &'o mut DetailWriter,
        written: usize,
        clipped: bool,
    }
    impl Write for Clip<'_> {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            for character in text.chars() {
                if self.clipped {
                    return Ok(());
                }
                if self.written + character.len_utf8() > MAX_DESCRIBED_FIELD_BYTES {
                    self.clipped = true;
                    return Ok(());
                }
                self.written += character.len_utf8();
                self.out.write_char(character)?;
            }
            Ok(())
        }
    }
    if value.is_null() {
        let _ = out.write_str("null");
        return;
    }
    let mut clip = Clip {
        out,
        written: 0,
        clipped: false,
    };
    let _ = write!(clip, "{value}");
    if clip.clipped {
        let _ = clip.out.write_str("...");
    }
}

/// Whose row a NOT NULL, CHECK or view check option violation describes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowDescription {
    /// A row the current user's statement writes to the table in slot
    /// `table`, giving values to the `written` columns.
    Write {
        table: usize,
        written: crate::storage::ColumnSet,
    },
    /// A row the current user's statement writes through the INSTEAD OF
    /// trigger of the view in view slot `view`, giving values to the
    /// `written` columns; the view's privileges decide what it shows.
    ViewWrite {
        view: u16,
        written: crate::storage::ColumnSet,
    },
    /// A row a maintenance command rewrites, described in full.
    Maintenance,
    /// A stored row ALTER TABLE checks against a new or rewritten table
    /// (`ATRewriteTable`), whose violation names no row.
    Existing,
}

/// `Failing row contains (...).`, PostgreSQL's detail for a row that
/// violates a NOT NULL or CHECK constraint (`ExecBuildSlotValueDescription`).
/// A write's row shows nothing while row security applies to the user;
/// without `SELECT` on the written table or view it shows only the columns
/// the user may read or the statement wrote, named (`(a, c) = (1, 3)`), and
/// nothing when there are none. A subscription's applied row names no
/// written columns. A virtual generated column, which the row does not hold in
/// PostgreSQL, reads `virtual`.
pub(crate) fn failing_row_detail(
    storage: &Storage,
    txid: u32,
    description: RowDescription,
    columns: &[crate::storage::ColumnMeta],
    values: &[Datum<'_>],
) -> Result<Option<DetailText>, SqlError> {
    use core::fmt::Write;
    let mut shown = crate::storage::ColumnSet::all(values.len());
    let mut named = false;
    let (object, target, written) = match description {
        RowDescription::Maintenance | RowDescription::Existing => {
            (None, None, crate::storage::ColumnSet::EMPTY)
        }
        RowDescription::Write { table, written } => {
            let Some(role) = storage.current_role_slot(txid) else {
                return Ok(None);
            };
            if storage.row_security_applies(table, role, txid) {
                return Ok(None);
            }
            (
                Some(storage.table_access_object(table, txid)),
                Some(storage.table_def(table, txid)),
                written,
            )
        }
        RowDescription::ViewWrite { view, written } => (
            Some(crate::storage::AccessObject {
                class: crate::storage::AccessClass::View,
                slot: view,
            }),
            None,
            written,
        ),
    };
    if let Some(object) = object {
        let Some(role) = storage.current_role_slot(txid) else {
            return Ok(None);
        };
        let select = crate::storage::PrivilegeSet::SELECT;
        if !storage.has_object_privilege(object, role, select, txid) {
            named = true;
            shown = crate::storage::ColumnSet::EMPTY;
            for (column, meta) in columns.iter().enumerate().take(values.len()) {
                // A table's row may be a partition's, whose columns match the
                // written table's by name; a view's row is the view's own.
                let logical = match &target {
                    Some(target) => target
                        .columns()
                        .iter()
                        .position(|candidate| candidate.name == meta.name),
                    None => Some(column),
                };
                let Some(logical) = logical else {
                    continue;
                };
                let readable = written.contains(logical)
                    || u16::try_from(logical).is_ok_and(|logical| {
                        crate::storage::ColumnPrivilegeTarget::new(object, logical).is_ok_and(
                            |target| storage.has_column_privilege(target, role, select, txid),
                        )
                    });
                if readable {
                    shown.insert(column);
                }
            }
            if !(0..values.len()).any(|column| shown.contains(column)) {
                return Ok(None);
            }
        }
    }
    let mut detail = DetailWriter::new();
    let _ = detail.write_str("Failing row contains ");
    if named {
        let _ = detail.write_char('(');
        let mut first = true;
        for (index, column) in columns.iter().enumerate().take(values.len()) {
            if shown.contains(index) {
                if !first {
                    let _ = detail.write_str(", ");
                }
                first = false;
                let _ = detail.write_str(column.name.as_str());
            }
        }
        let _ = detail.write_str(") = ");
    }
    let _ = detail.write_char('(');
    let mut first = true;
    for (index, value) in values.iter().enumerate() {
        if !shown.contains(index) {
            continue;
        }
        if !first {
            let _ = detail.write_str(", ");
        }
        first = false;
        if columns
            .get(index)
            .is_some_and(|column| column.default.is_virtual())
        {
            let _ = detail.write_str("virtual");
        } else {
            write_described_value(&mut detail, *value);
        }
    }
    let _ = detail.write_str(").");
    detail.finish().into_text().map(Some)
}

/// `Key (a, b)=(1, 2)`, PostgreSQL's description of an index key
/// (`BuildIndexValueDescription`), written to `detail`.
fn write_key_description(
    detail: &mut DetailWriter,
    label: &str,
    columns: &mut dyn Iterator<Item = &str>,
    values: &mut dyn Iterator<Item = Datum<'_>>,
) {
    use core::fmt::Write;
    let _ = detail.write_str(label);
    let _ = detail.write_str(" (");
    for (index, column) in columns.enumerate() {
        if index > 0 {
            let _ = detail.write_str(", ");
        }
        let _ = detail.write_str(column);
    }
    let _ = detail.write_str(")=(");
    for (index, value) in values.enumerate() {
        if index > 0 {
            let _ = detail.write_str(", ");
        }
        if value.is_null() {
            let _ = detail.write_str("null");
        } else {
            let _ = write!(detail, "{value}");
        }
    }
    let _ = detail.write_char(')');
}

/// `Partition key of the failing row contains (a, b) = (1, 2).`,
/// PostgreSQL's detail for a row no partition accepts
/// (`ExecBuildSlotPartitionKeyDescription`).
pub(crate) fn partition_key_detail<'v>(
    columns: &mut dyn Iterator<Item = &str>,
    values: &mut dyn Iterator<Item = Datum<'v>>,
) -> Result<DetailText, SqlError> {
    use core::fmt::Write;
    let mut detail = DetailWriter::new();
    let _ = detail.write_str("Partition key of the failing row contains (");
    for (index, column) in columns.enumerate() {
        if index > 0 {
            let _ = detail.write_str(", ");
        }
        let _ = detail.write_str(column);
    }
    let _ = detail.write_str(") = (");
    for (index, value) in values.enumerate() {
        if index > 0 {
            let _ = detail.write_str(", ");
        }
        write_described_value(&mut detail, value);
    }
    let _ = detail.write_str(").");
    detail.finish().into_text()
}

/// Whether the current user may read a row's key values in an error
/// detail, as PostgreSQL's `BuildIndexValueDescription`,
/// `ExecBuildSlotPartitionKeyDescription` and `ri_ReportViolation` decide:
/// never while row security applies to the user, else with `SELECT` on the
/// table or on every key column. A `None` key is an expression, which only
/// table-level `SELECT` reveals.
pub(crate) fn key_values_visible(
    storage: &Storage,
    table: usize,
    txid: u32,
    columns: &mut dyn Iterator<Item = Option<u16>>,
) -> bool {
    let Some(role) = storage.current_role_slot(txid) else {
        return false;
    };
    if storage.row_security_applies(table, role, txid) {
        return false;
    }
    let object = storage.table_access_object(table, txid);
    let select = crate::storage::PrivilegeSet::SELECT;
    if storage.has_object_privilege(object, role, select, txid) {
        return true;
    }
    for column in columns {
        let readable = column.is_some_and(|column| {
            crate::storage::ColumnPrivilegeTarget::new(object, column)
                .is_ok_and(|target| storage.has_column_privilege(target, role, select, txid))
        });
        if !readable {
            return false;
        }
    }
    true
}

/// A key description followed by `suffix`, such as ` already exists.`.
pub(crate) fn key_detail<'v>(
    columns: &mut dyn Iterator<Item = &str>,
    values: &mut dyn Iterator<Item = Datum<'v>>,
    suffix: core::fmt::Arguments<'_>,
) -> Result<DetailText, SqlError> {
    use core::fmt::Write;
    let mut detail = DetailWriter::new();
    write_key_description(&mut detail, "Key", columns, values);
    let _ = detail.write_fmt(suffix);
    detail.finish().into_text()
}

type ValidationRowVisitor<'callback> =
    dyn for<'row> FnMut(u64, &'row [Datum<'row>]) -> Result<(), SqlError> + 'callback;

/// Streams the current rows through retained byte owners and reuses validation
/// scratch between rows and tables.
///
/// # Safety
///
/// The callback must not retain front-arena allocations or row values. Its
/// expression and output state must precede this call's arena mark.
pub(super) unsafe fn for_each_validation_row(
    storage: &Storage,
    table: usize,
    txid: u32,
    read: ValidationRead,
    schema: &[ColType],
    arena: &Arena,
    each: &mut ValidationRowVisitor<'_>,
) -> Result<(), SqlError> {
    let mark = arena.mark();
    let result = (|| {
        let scan = read.scan_in(storage, table, txid, arena)?;
        let mut validate = |rowid, values: &[Datum<'_>]| {
            crate::sql::query::check_timeout()?;
            let row_mark = arena.mark();
            let result = each(rowid, values);
            // SAFETY: the callback contract excludes references into this suffix.
            unsafe { arena.rewind_to(row_mark) };
            result
        };
        // A sequential scan's order: saved rows, then resident rows.
        scan.for_each_spilled_row_batch(arena, true, None, &mut |rows| {
            for row in rows {
                let mut decoded = [Datum::Null; MAX_COLUMNS];
                let values = match row.representation {
                    crate::storage::SpilledRowRepresentation::Encoded(bytes) => {
                        rowenc::decode(bytes, schema, &mut decoded)?;
                        &decoded[..schema.len()]
                    }
                    crate::storage::SpilledRowRepresentation::Values(
                        &crate::storage::SpilledValues { values, .. },
                    ) => values,
                };
                validate(row.rowid, values)?;
            }
            Ok(core::ops::ControlFlow::Continue(()))
        })?;
        let flow = scan.for_each_resident_physically(arena, &mut |rowid, home| {
            storage.with_row_bytes(table, rowid, home, |bytes| {
                let mut values = [Datum::Null; MAX_COLUMNS];
                rowenc::decode(bytes, schema, &mut values)?;
                validate(rowid, &values[..schema.len()])
            })?;
            Ok(core::ops::ControlFlow::Continue(()))
        })?;
        if flow.is_break() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "constraint validation stopped before completing the scan"
            ));
        }
        Ok(())
    })();
    // SAFETY: every row callback and retained scan has ended; only owned errors
    // or success escape. Persistent tail allocations are preserved.
    unsafe { arena.rewind_to(mark) };
    result
}

/// A one-column lookup binding PostgreSQL's `VALUE` placeholder to a domain's
/// candidate input, for evaluating that domain's CHECK predicates.
struct ValueLookup<'v> {
    value: Datum<'v>,
    /// The domain's base type and collation, which `VALUE` has.
    ctype: crate::sql::types::ColType,
    collation: crate::sql::ast::Collation,
}

impl<'v> ColumnLookup<'v> for ValueLookup<'v> {
    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<crate::sql::types::ColType> {
        (qualifier.is_none() && name.eq_ignore_ascii_case("value")).then_some(self.ctype)
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> crate::sql::ast::Collation {
        if qualifier.is_none() && name.eq_ignore_ascii_case("value") {
            self.collation
        } else {
            crate::sql::ast::Collation::None
        }
    }

    fn lookup(&self, _qualifier: Option<&str>, name: &str) -> Result<Datum<'v>, SqlError> {
        if name.eq_ignore_ascii_case("value") {
            Ok(self.value)
        } else {
            Err(sql_err!(
                sqlstate::UNDEFINED_COLUMN,
                "column \"{}\" does not exist",
                name
            ))
        }
    }
}

/// Coerces a value to a domain's base representation, applies the base typmod
/// under `coercion`'s rules, then enforces the domain's own constraints. This
/// is the one catalog-aware path shared by explicit casts, domain-array
/// elements, and table writes.
#[expect(
    clippy::too_many_arguments,
    reason = "domain coercion preserves its context, parameters and sequence access"
)]
pub(crate) fn coerce_domain_value<'a>(
    storage: &Storage,
    target: crate::storage::TypeDefinitionTarget,
    value: Datum<'a>,
    coercion: crate::sql::eval::DomainCoercion,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<Datum<'a>, SqlError> {
    let domain = storage
        .read_domain_definition(target, txid)?
        .ok_or_else(|| sql_err!(sqlstate::UNDEFINED_OBJECT, "domain type does not exist"))?;
    coerce_selected_domain_value(
        storage, &domain, value, coercion, txid, arena, params, sequences,
    )
}

/// The base-type part of a domain coercion, without the domains' own rules:
/// what PostgreSQL's planner folds of a constant cast to a domain, whose
/// `CoerceToDomain` itself runs with the statement.
pub(crate) fn coerce_domain_base_value<'a>(
    storage: &Storage,
    target: crate::storage::TypeDefinitionTarget,
    value: Datum<'a>,
    coercion: crate::sql::eval::DomainCoercion,
    txid: u32,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let domain = storage
        .read_domain_definition(target, txid)?
        .ok_or_else(|| sql_err!(sqlstate::UNDEFINED_OBJECT, "domain type does not exist"))?;
    coerce_domain_base(storage, &domain, value, coercion, txid, arena, None)
}

/// A domain's base conversion: its parent domain's, or its base type's input
/// or cast, then its base type modifier under `coercion`'s rules.
fn coerce_domain_base<'a>(
    storage: &Storage,
    domain: &crate::storage::DomainDef,
    value: Datum<'a>,
    coercion: crate::sql::eval::DomainCoercion,
    txid: u32,
    arena: &'a Arena,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<Datum<'a>, SqlError> {
    let value = if let Some(parent_name) = domain.base_domain {
        let reference = crate::storage::TypeReference::from_bound_name(parent_name)?;
        let parent = storage
            .read_domain_definition(crate::storage::TypeDefinitionTarget::Bound(reference), txid)?
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "base domain \"{}.{}\" does not exist",
                    parent_name.schema.as_str(),
                    parent_name.name.as_str()
                )
            })?;
        coerce_domain_base(storage, &parent, value, coercion, txid, arena, sequences)?
    } else {
        match domain.base {
            crate::sql::types::ColType::Enum(slot) => {
                super::coerce_enum_value(value, slot, storage, txid, arena)?
            }
            crate::sql::types::ColType::Composite(slot) => match value {
                value @ Datum::CompositeText { slot: actual, .. } if Some(actual) == slot => value,
                Datum::Text(text) | Datum::Bpchar(text) => super::decode_composite_text(
                    text,
                    slot.ok_or_else(|| {
                        sql_err!(sqlstate::UNDEFINED_OBJECT, "composite type has no identity")
                    })?,
                    storage,
                    txid,
                    arena,
                    sequences,
                )?,
                value => {
                    super::coerce_composite_value(value, slot, storage, txid, arena, sequences)?
                }
            },
            crate::sql::types::ColType::Array(
                element @ (crate::sql::types::ArrElem::Enum(_)
                | crate::sql::types::ArrElem::Composite(_)
                | crate::sql::types::ArrElem::Domain { .. }),
            ) => super::coerce_user_type_array(
                value, element, coercion, storage, txid, arena, sequences,
            )?,
            base => crate::sql::eval::cast_to(value, base, arena)?,
        }
    };
    super::apply_coercion_typmod(value, domain.base, domain.base_type_mod, coercion, arena)
}

#[expect(
    clippy::too_many_arguments,
    reason = "domain coercion preserves its context, parameters and sequence access"
)]
fn coerce_selected_domain_value<'a>(
    storage: &Storage,
    domain: &crate::storage::DomainDef,
    value: Datum<'a>,
    coercion: crate::sql::eval::DomainCoercion,
    txid: u32,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<Datum<'a>, SqlError> {
    let value = coerce_domain_base(storage, domain, value, coercion, txid, arena, sequences)?;
    validate_domain_chain(storage, domain, value, txid, arena, params, sequences)?;
    Ok(value)
}

/// Enforces a domain's base domains' rules, outermost first, then its own.
fn validate_domain_chain(
    storage: &Storage,
    domain: &crate::storage::DomainDef,
    value: Datum,
    txid: u32,
    arena: &Arena,
    params: &[Datum],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<(), SqlError> {
    if let Some(parent_name) = domain.base_domain {
        let reference = crate::storage::TypeReference::from_bound_name(parent_name)?;
        let parent = storage
            .read_domain_definition(crate::storage::TypeDefinitionTarget::Bound(reference), txid)?
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "base domain \"{}.{}\" does not exist",
                    parent_name.schema.as_str(),
                    parent_name.name.as_str()
                )
            })?;
        validate_domain_chain(storage, &parent, value, txid, arena, params, sequences)?;
    }
    validate_domain_value(storage, txid, domain, value, arena, params, sequences)
}

fn validate_domain_value(
    storage: &Storage,
    txid: u32,
    domain: &crate::storage::DomainDef,
    value: Datum,
    arena: &Arena,
    params: &[Datum],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<(), SqlError> {
    validate_domain_not_null(storage, txid, domain, value)?;
    for check in domain.checks() {
        validate_domain_check(
            storage, txid, domain, check, value, arena, params, sequences,
        )?;
    }
    Ok(())
}

/// Enforces only a domain's `NOT NULL` rule. Domain DDL uses this for the
/// validation scan of `ALTER DOMAIN ... SET NOT NULL`; unrelated CHECK rules
/// must not make that transition fail.
pub(crate) fn validate_domain_not_null(
    storage: &Storage,
    txid: u32,
    domain: &crate::storage::DomainDef,
    value: Datum,
) -> Result<(), SqlError> {
    if value.is_null() && domain.not_null {
        let name = domain_display_name(storage, txid, domain)?;
        crate::sql::eval::stash_object_diagnostic(
            None,
            crate::sql::eval::ErrorObjects::datatype(
                domain.schema.as_str(),
                domain.name.as_str(),
                None,
            ),
        );
        return Err(sql_err!(
            sqlstate::NOT_NULL_VIOLATION,
            "domain {} does not allow null values",
            name.as_str()
        ));
    }
    Ok(())
}

/// A domain's name as PostgreSQL's `format_type_be` writes it: qualified
/// only when the search path does not find it unqualified.
fn domain_display_name(
    storage: &Storage,
    txid: u32,
    domain: &crate::storage::DomainDef,
) -> Result<crate::util::StackStr<260>, SqlError> {
    let oid = crate::sql::types::oid::domain_oid(domain.creation());
    crate::sql::catalog::user_type_name_fixed(storage, txid, oid)?.ok_or_else(|| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "domain {} has no catalog type",
            domain.name.as_str()
        )
    })
}

/// Enforces one named domain CHECK. This is deliberately separate from the
/// full write-time domain coercion path: `VALIDATE CONSTRAINT` scans exactly
/// the named constraint and does not validate unrelated `NOT VALID` checks.
#[expect(
    clippy::too_many_arguments,
    reason = "domain checks preserve the selected definition and explicit sequence context"
)]
pub(crate) fn validate_domain_check<'a>(
    storage: &Storage,
    txid: u32,
    domain: &crate::storage::DomainDef,
    check: &crate::storage::CheckConstraint,
    value: Datum<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<(), SqlError> {
    let context = ValueLookup {
        value,
        ctype: domain.base,
        collation: domain.collation,
    };
    let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        catalog: Some(&catalog),
        sequences,
        ..crate::sql::eval::NO_HOOKS
    };
    let source = crate::sql::domain_check::resolve(
        check.expression.as_str(),
        domain.base,
        storage,
        txid,
        arena,
    )?;
    let expression = crate::sql::parser::parse_expr(source, arena)?;
    let expression = crate::sql::domain_check::bind_calls(
        check.expression.as_str(),
        expression,
        storage,
        txid,
        arena,
    )?;
    if matches!(
        eval_full(expression, arena, params, &context, &hooks)
            .map_err(SqlError::input_expression_failure)?,
        Datum::Bool(false)
    ) {
        let name = domain_display_name(storage, txid, domain)?;
        crate::sql::eval::stash_object_diagnostic(
            None,
            crate::sql::eval::ErrorObjects::datatype(
                domain.schema.as_str(),
                domain.name.as_str(),
                Some(check.name.as_str()),
            ),
        );
        return Err(sql_err!(
            sqlstate::CHECK_VIOLATION,
            "value for domain {} violates check constraint \"{}\"",
            name.as_str(),
            check.name.as_str()
        ));
    }
    Ok(())
}

pub(crate) fn column_domain_target(
    storage: &Storage,
    column: &ColumnMeta,
    txid: u32,
) -> Result<Option<crate::storage::TypeDefinitionTarget>, SqlError> {
    let bound = storage.bind_routine_result(
        crate::storage::RoutineResult {
            ctype: column.ctype,
            user_type: column.user_type,
        },
        txid,
    )?;
    if bound.polymorphic_type().is_some() {
        return Ok(None);
    }
    let Some(reference) = bound
        .user_type
        .map(crate::storage::TypeReference::catalog_source)
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    if reference.kind() != crate::storage::NamedTypeKind::Domain
        || matches!(bound.ctype, ColType::Array(crate::sql::types::ArrElem::Domain { identity, .. })
            if identity == Some(reference.creation()))
    {
        return Ok(None);
    }
    Ok(Some(crate::storage::TypeDefinitionTarget::Bound(reference)))
}

/// Enforces the NOT NULL and CHECK constraints of the domains of `columns`
/// of a row being written, in column order, binding `VALUE` to each value.
/// PostgreSQL coerces each value it assigns to its column's domain
/// (`CoerceToDomain`) as it forms the row, so these run before any trigger,
/// NOT NULL or CHECK constraint of the table sees the row.
#[expect(
    clippy::too_many_arguments,
    reason = "domain checks evaluate with the statement's parameters and sequences"
)]
pub(crate) fn check_domain_constraints(
    storage: &Storage,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    columns: crate::storage::ColumnSet,
    txid: u32,
    arena: &Arena,
    params: &[Datum],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<(), SqlError> {
    for (i, col) in def.columns().iter().enumerate() {
        if columns.contains(i) {
            check_column_domain(
                storage,
                col,
                values.get(i).copied().unwrap_or(Datum::Null),
                txid,
                arena,
                params,
                sequences,
            )?;
        }
    }
    Ok(())
}

/// Enforces the constraints of `column`'s domain, when it has one, on
/// `value`. Base coercion has already happened; this runs only the domain's
/// own rules.
pub(crate) fn check_column_domain(
    storage: &Storage,
    column: &ColumnMeta,
    value: Datum,
    txid: u32,
    arena: &Arena,
    params: &[Datum],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
) -> Result<(), SqlError> {
    if let Some(domain) = column
        .user_type
        .and_then(crate::storage::UserTypeName::information_schema_domain_binding)
    {
        match (column.ctype, value) {
            (ColType::Array(element), Datum::Array { raw, .. }) => {
                for item in crate::sql::array::elements(raw, element) {
                    // The element's declared length applies as it does to a
                    // scalar of the domain.
                    let item = crate::sql::exec::apply_typmod(
                        item,
                        domain.base(),
                        domain.base_type_mod(),
                        arena,
                    )?;
                    domain.validate(&item)?;
                }
            }
            (ColType::Array(_), _) => {}
            (_, value) => domain.validate(&value)?,
        }
        return Ok(());
    }
    let Some(slot) = column_domain_target(storage, column, txid)? else {
        return Ok(());
    };
    // Reusing the catalog-aware path applies every inherited constraint as
    // well as the leaf domain's rules.
    coerce_domain_value(
        storage,
        slot,
        value,
        crate::sql::eval::DomainCoercion::Assignment,
        txid,
        arena,
        params,
        sequences,
    )
    .map(|_| ())
}

/// 23505 for the key `columns` of `values`, with PostgreSQL's detail and
/// the constraint's table.
#[allow(clippy::too_many_arguments)]
fn unique_violation(
    storage: &Storage,
    table: usize,
    txid: u32,
    duplicate: DuplicateKey,
    name: SqlName,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    columns: &[u16],
    values: &[Datum],
) -> SqlError {
    let visible = key_values_visible(storage, table, txid, &mut columns.iter().map(|c| Some(*c)));
    let names = columns
        .iter()
        .map(|column| def.columns()[*column as usize].name.as_str());
    let keys = columns.iter().map(|column| values[*column as usize]);
    duplicate_key_error(duplicate, name, def, visible, &mut { names }, &mut { keys })
}

/// Whether a duplicate key meets a written row or an index being built.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DuplicateKey {
    Write,
    IndexBuild,
}

#[derive(Clone, Copy)]
enum KeyConflict {
    /// Resolve concurrent changes and report a surviving conflict.
    Enforce(DuplicateKey),
    /// Return a possible conflict for the constraint trigger to check later.
    Recheck,
}

/// `visible` is [`key_values_visible`]'s verdict: without it a write's
/// violation has no detail and an index build's says only that duplicates
/// exist.
fn duplicate_key_error<'v>(
    duplicate: DuplicateKey,
    name: SqlName,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    visible: bool,
    names: &mut dyn Iterator<Item = &str>,
    keys: &mut dyn Iterator<Item = Datum<'v>>,
) -> SqlError {
    let suffix = match duplicate {
        DuplicateKey::Write => format_args!(" already exists."),
        DuplicateKey::IndexBuild => format_args!(" is duplicated."),
    };
    let detail = if visible {
        match key_detail(names, keys, suffix) {
            Ok(detail) => Some(detail),
            Err(error) => return error,
        }
    } else {
        None
    };
    let detail = match (&detail, duplicate) {
        (Some(detail), _) => Some(detail.as_str()),
        (None, DuplicateKey::Write) => None,
        (None, DuplicateKey::IndexBuild) => Some("Duplicate keys exist."),
    };
    crate::sql::eval::stash_object_diagnostic(
        detail,
        crate::sql::eval::ErrorObjects::table_constraint(
            def.schema.as_str(),
            def.name.as_str(),
            name.as_str(),
        ),
    );
    match duplicate {
        DuplicateKey::Write => sql_err!(
            sqlstate::UNIQUE_VIOLATION,
            "duplicate key value violates unique constraint \"{}\"",
            name.as_str()
        ),
        DuplicateKey::IndexBuild => sql_err!(
            sqlstate::UNIQUE_VIOLATION,
            "could not create unique index \"{}\"",
            name.as_str()
        ),
    }
}

/// An exclusion constraint's elements prepared for one scan: each expression
/// element is parsed once into the arena and evaluated per row.
#[derive(Clone, Copy)]
pub(crate) struct ExclusionScan<'e, 'a> {
    exclusion: &'e crate::storage::ExclusionConstraint,
    columns: [u16; crate::storage::MAX_INDEX_COLS],
    expressions: [Option<&'a Expr<'a>>; crate::storage::MAX_INDEX_COLS],
    sources: [Option<&'a str>; crate::storage::MAX_INDEX_COLS],
    /// Each element's collation: the one written, else the key's own.
    collations: [crate::sql::ast::Collation; crate::storage::MAX_INDEX_COLS],
    /// The function each user-defined operator runs.
    functions: [i32; crate::storage::MAX_INDEX_COLS],
}

/// One row's element values under an exclusion constraint.
pub(crate) type ExclusionKeys<'a> = [Datum<'a>; crate::storage::MAX_INDEX_COLS];

/// `row`'s entry under exclusion constraint `exclusion` of `def`, as its
/// pending key registration holds it: [`ExclusionScan::entry_hash`] of its
/// elements, or `None` when the constraint's predicate excludes the row.
pub(crate) fn exclusion_entry_hash<'a>(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    exclusion: &crate::storage::ExclusionConstraint,
    row: &[Datum<'a>],
    arena: &'a Arena,
) -> Result<Option<u64>, SqlError> {
    if let Some(predicate) = exclusion_predicate(storage, txid, def, exclusion, arena)?
        && !exclusion_predicate_holds(
            storage,
            txid,
            def,
            predicate,
            row,
            KeyEvaluation::Recomputed,
            arena,
        )?
    {
        return Ok(None);
    }
    let scan = ExclusionScan::new(exclusion, storage, txid, def, arena)?;
    let keys = scan.keys(storage, txid, def, row, KeyEvaluation::Recomputed, arena)?;
    scan.entry_hash(storage, txid, &keys)
}

/// The equality elements of an exclusion constraint as its own value
/// binding holds them ([`crate::storage::BindingSource::Exclusion`]): for
/// each, its table column, or the type its expression computes (whose
/// column entry is 0); and the columns the elements and predicate read.
pub(crate) struct ExclusionBindingShape {
    pub(crate) columns: [u16; crate::storage::MAX_INDEX_COLS],
    pub(crate) n: usize,
    /// The key positions an expression computes.
    pub(crate) expressions: u32,
    pub(crate) key_types: [ColType; crate::storage::MAX_INDEX_COLS],
    pub(crate) collations: [crate::sql::ast::Collation; crate::storage::MAX_INDEX_COLS],
    pub(crate) dependencies: crate::storage::ColumnSet,
}

/// The binding shape of `exclusion`, a constraint of `def`, or `None`
/// without an equality element: every row would share one key.
pub(crate) fn exclusion_binding_shape(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDef,
    exclusion: &crate::storage::ExclusionConstraint,
    arena: &Arena,
) -> Result<Option<ExclusionBindingShape>, SqlError> {
    let scan = ExclusionScan::new(exclusion, storage, txid, def, arena)?;
    let mut shape = ExclusionBindingShape {
        columns: [0; crate::storage::MAX_INDEX_COLS],
        n: 0,
        expressions: 0,
        key_types: [ColType::Bool; crate::storage::MAX_INDEX_COLS],
        collations: [crate::sql::ast::Collation::None; crate::storage::MAX_INDEX_COLS],
        dependencies: crate::storage::ColumnSet::EMPTY,
    };
    for (position, operator) in exclusion.operators().iter().enumerate() {
        if operator.binary() != Some(crate::sql::ast::BinaryOp::Eq) {
            continue;
        }
        let at = shape.n;
        match scan.expressions[position] {
            None => {
                let column = scan.columns[position];
                shape.columns[at] = column;
                shape.key_types[at] = def.columns()[usize::from(column)].ctype;
                shape.dependencies.insert(usize::from(column));
            }
            Some(expression) => {
                shape.expressions |= 1 << at;
                shape.dependencies |= super::check_referenced_columns(expression, def)?;
                let (type_oid, _) =
                    super::infer_type_catalog(expression, Some(def), storage, txid, arena)?;
                shape.key_types[at] = storage
                    .routine_result_for_oid(type_oid, txid)
                    .map(|result| result.ctype)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_OBJECT,
                            "exclusion element data type does not exist"
                        )
                    })?;
            }
        }
        shape.collations[at] = scan.collations[position];
        shape.n += 1;
    }
    if shape.n == 0 {
        return Ok(None);
    }
    if let Some(predicate) = exclusion_predicate(storage, txid, def, exclusion, arena)? {
        shape.dependencies |= super::check_referenced_columns(predicate, def)?;
    }
    Ok(Some(shape))
}

/// The key `row` has in the value binding of exclusion constraint
/// `exclusion` of `def`: its equality elements, whose hash
/// [`ExclusionScan::entry_hash`] probes, or `None` when the constraint's
/// predicate excludes the row. PostgreSQL formed these with the row.
pub(crate) fn exclusion_binding_key<'a>(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    exclusion: &crate::storage::ExclusionConstraint,
    row: &[Datum<'a>],
    arena: &'a Arena,
) -> Result<Option<[Datum<'a>; crate::storage::MAX_INDEX_COLS]>, SqlError> {
    if let Some(predicate) = exclusion_predicate(storage, txid, def, exclusion, arena)?
        && !exclusion_predicate_holds(
            storage,
            txid,
            def,
            predicate,
            row,
            KeyEvaluation::Recomputed,
            arena,
        )?
    {
        return Ok(None);
    }
    let scan = ExclusionScan::new(exclusion, storage, txid, def, arena)?;
    let elements = scan.keys(storage, txid, def, row, KeyEvaluation::Recomputed, arena)?;
    let mut key = [Datum::Null; crate::storage::MAX_INDEX_COLS];
    let mut n = 0;
    for (position, operator) in exclusion.operators().iter().enumerate() {
        if operator.binary() == Some(crate::sql::ast::BinaryOp::Eq) {
            key[n] = elements[position];
            n += 1;
        }
    }
    Ok(Some(key))
}

/// Whether an exclusion constraint's `predicate` selects `row`.
pub(crate) fn exclusion_predicate_holds(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    predicate: &Expr,
    row: &[Datum],
    evaluation: KeyEvaluation,
    arena: &Arena,
) -> Result<bool, SqlError> {
    let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        catalog: Some(&catalog),
        ..crate::sql::eval::NO_HOOKS
    };
    let context = RowCtx {
        table_oid: None,
        def: crate::storage::RelationDefinition::from_definition(def),
        values: row,
        alias: None,
    };
    Ok(matches!(
        crate::sql::query::index_key_calls::evaluating_key(evaluation, || eval_full(
            predicate,
            arena,
            &[],
            &context,
            &hooks
        ))?,
        Datum::Bool(true)
    ))
}

/// The stored predicate of `exclusion`, a constraint of `def`, parsed and
/// bound to the objects it was written against.
pub(crate) fn exclusion_predicate<'a>(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    exclusion: &crate::storage::ExclusionConstraint,
    arena: &'a Arena,
) -> Result<Option<&'a Expr<'a>>, SqlError> {
    let Some(predicate) = &exclusion.predicate else {
        return Ok(None);
    };
    let source = arena
        .alloc_str(predicate.as_str())
        .map_err(|_| crate::sql::eval::arena_full())?;
    Ok(Some(super::expression_bindings::bind_table_expression(
        crate::sql::parser::parse_expr(source, arena)?,
        storage,
        def,
        crate::storage::ExpressionOwner::ExclusionPredicate(exclusion.name),
        txid,
        arena,
    )?))
}

impl<'e, 'a> ExclusionScan<'e, 'a> {
    /// A placeholder with no elements, for filling fixed storage.
    pub(crate) const EMPTY: Self = Self {
        exclusion: &crate::storage::ExclusionConstraint::EMPTY,
        columns: [0; crate::storage::MAX_INDEX_COLS],
        expressions: [None; crate::storage::MAX_INDEX_COLS],
        sources: [None; crate::storage::MAX_INDEX_COLS],
        collations: [crate::sql::ast::Collation::None; crate::storage::MAX_INDEX_COLS],
        functions: [0; crate::storage::MAX_INDEX_COLS],
    };

    /// Binds each expression element of `exclusion`, a constraint of `def`,
    /// to the objects it was written against and resolves what each
    /// element compares with.
    pub(crate) fn new(
        exclusion: &'e crate::storage::ExclusionConstraint,
        storage: &Storage,
        txid: u32,
        def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let mut scan = Self {
            exclusion,
            ..Self::EMPTY
        };
        for (position, element) in exclusion.elements().enumerate() {
            match element {
                crate::storage::ExclusionElement::Column(column) => scan.columns[position] = column,
                crate::storage::ExclusionElement::Expression(text) => {
                    let source = arena
                        .alloc_str(text)
                        .map_err(|_| crate::sql::eval::arena_full())?;
                    scan.sources[position] = Some(source);
                    scan.expressions[position] =
                        Some(super::expression_bindings::bind_table_expression(
                            crate::sql::parser::parse_expr(source, arena)?,
                            storage,
                            def,
                            crate::storage::ExpressionOwner::ExclusionKey(
                                exclusion.name,
                                position as u8,
                            ),
                            txid,
                            arena,
                        )?);
                }
            }
        }
        for (position, options) in exclusion.options().iter().enumerate() {
            scan.collations[position] = options.collation;
        }
        for (position, operator) in exclusion.operators().iter().enumerate() {
            if operator.binary().is_none() {
                let slot = storage
                    .operator_slot_by_oid(operator.oid(), txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_FUNCTION,
                            "exclusion operator {} does not exist",
                            operator.oid()
                        )
                    })?;
                scan.functions[position] = storage
                    .operator_for(slot, txid)
                    .implementation
                    .routine()
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_FUNCTION,
                            "exclusion operator {} has no function",
                            operator.oid()
                        )
                    })?;
            }
        }
        Ok(scan)
    }

    /// The constraint's expression elements.
    pub(crate) fn expressions(&self) -> impl Iterator<Item = &'a Expr<'a>> + '_ {
        self.expressions[..self.exclusion.len()]
            .iter()
            .flatten()
            .copied()
    }

    /// `row`'s element values, in the order `def` lays out its columns.
    pub(crate) fn keys(
        &self,
        storage: &Storage,
        txid: u32,
        def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
        row: &[Datum<'a>],
        evaluation: KeyEvaluation,
        arena: &'a Arena,
    ) -> Result<ExclusionKeys<'a>, SqlError> {
        let n = self.exclusion.len();
        index_key_values(
            storage,
            txid,
            def,
            row,
            &self.columns[..n],
            &self.expressions[..n],
            evaluation,
            arena,
        )
    }

    /// The hash of `keys`' equality elements, which every row conflicting
    /// with them shares, or `None` when a NULL element conflicts with
    /// nothing. Without an equality element every row shares one hash.
    pub(crate) fn entry_hash(
        &self,
        storage: &Storage,
        txid: u32,
        keys: &ExclusionKeys<'_>,
    ) -> Result<Option<u64>, SqlError> {
        let n = self.exclusion.len();
        if keys[..n].iter().any(Datum::is_null) {
            return Ok(None);
        }
        let mut positions = [0u16; crate::storage::MAX_INDEX_COLS];
        let mut hashed = 0;
        for (position, operator) in self.exclusion.operators().iter().enumerate() {
            if operator.binary() == Some(crate::sql::ast::BinaryOp::Eq) {
                positions[hashed] = position as u16;
                hashed += 1;
            }
        }
        hash_key_catalog(storage, txid, &keys[..n], &positions[..hashed]).map(Some)
    }

    /// Whether two rows' elements all conflict; a NULL element never does.
    pub(crate) fn conflicts(
        &self,
        storage: &Storage,
        txid: u32,
        left: &ExclusionKeys<'a>,
        right: &ExclusionKeys<'a>,
        arena: &'a Arena,
    ) -> Result<bool, SqlError> {
        for (position, operator) in self.exclusion.operators().iter().enumerate() {
            let (left, right) = (left[position], right[position]);
            if left.is_null() || right.is_null() {
                return Ok(false);
            }
            let conflict = match operator.binary() {
                // A catalog collation may be nondeterministic, so equality
                // asks the collation.
                Some(
                    binary @ (crate::sql::ast::BinaryOp::Eq | crate::sql::ast::BinaryOp::NotEq),
                ) if matches!(
                    self.collations[position],
                    crate::sql::ast::Collation::Catalog(_)
                ) =>
                {
                    let equal = crate::sql::eval::compare_datums_collated(
                        storage,
                        txid,
                        self.collations[position],
                        &left,
                        &right,
                    )?
                    .is_eq();
                    equal == (binary == crate::sql::ast::BinaryOp::Eq)
                }
                Some(binary) => crate::sql::eval::exclusion_operator(binary, left, right, arena)?,
                None => matches!(
                    crate::sql::query::execute_operator_function(
                        storage,
                        txid,
                        self.functions[position],
                        left,
                        right,
                        self.collations[position],
                        arena,
                    )?,
                    Datum::Bool(true)
                ),
            };
            if !conflict {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Stashes PostgreSQL's DETAIL and constraint fields for a conflict
    /// between `values` and `other`. An expression element is described as
    /// `pg_get_indexdef_columns` prints it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stash_conflict(
        &self,
        duplicate: DuplicateKey,
        storage: &Storage,
        txid: u32,
        table_index: usize,
        def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
        values: &ExclusionKeys<'_>,
        other: &ExclusionKeys<'_>,
        arena: &'a Arena,
    ) -> Result<(), SqlError> {
        let n = self.exclusion.len();
        let objects = crate::sql::eval::ErrorObjects::table_constraint(
            def.schema.as_str(),
            def.name.as_str(),
            self.exclusion.name.as_str(),
        );
        if !key_values_visible(
            storage,
            table_index,
            txid,
            &mut (0..n).map(|position| {
                self.expressions[position]
                    .is_none()
                    .then_some(self.columns[position])
            }),
        ) {
            let detail = match duplicate {
                DuplicateKey::Write => "Key conflicts with existing key.",
                DuplicateKey::IndexBuild => "Key conflicts exist.",
            };
            crate::sql::eval::stash_object_diagnostic(Some(detail), objects);
            return Ok(());
        }
        let mut names = [""; crate::storage::MAX_INDEX_COLS];
        for (position, name) in names.iter_mut().enumerate().take(n) {
            *name = match (self.expressions[position], self.sources[position]) {
                (Some(expression), Some(source)) => crate::sql::catalog::index_key_display(
                    storage,
                    txid,
                    table_index,
                    expression,
                    source,
                    arena,
                )?,
                _ => def.columns()[usize::from(self.columns[position])]
                    .name
                    .as_str(),
            };
        }
        let mut existing_text = DetailWriter::new();
        write_key_description(
            &mut existing_text,
            "key",
            &mut names[..n].iter().copied(),
            &mut other[..n].iter().copied(),
        );
        let existing_text = existing_text.finish().into_text()?;
        let existing = match duplicate {
            DuplicateKey::Write => "existing ",
            DuplicateKey::IndexBuild => "",
        };
        let detail = key_detail(
            &mut names[..n].iter().copied(),
            &mut values[..n].iter().copied(),
            format_args!(" conflicts with {existing}{}.", existing_text.as_str()),
        )?;
        crate::sql::eval::stash_object_diagnostic(Some(detail.as_str()), objects);
        Ok(())
    }
}

/// The 23P01 error for a conflict with exclusion constraint `name`.
fn exclusion_violation(duplicate: DuplicateKey, name: SqlName) -> SqlError {
    match duplicate {
        DuplicateKey::Write => sql_err!(
            sqlstate::EXCLUSION_VIOLATION,
            "conflicting key value violates exclusion constraint \"{}\"",
            name.as_str()
        ),
        DuplicateKey::IndexBuild => sql_err!(
            sqlstate::EXCLUSION_VIOLATION,
            "could not create exclusion constraint \"{}\"",
            name.as_str()
        ),
    }
}

/// The index-build exclusion violation between rows `values` and `other`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn index_build_exclusion_violation<'a>(
    scan: &ExclusionScan<'_, 'a>,
    storage: &Storage,
    txid: u32,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &ExclusionKeys<'_>,
    other: &ExclusionKeys<'_>,
    arena: &'a Arena,
) -> SqlError {
    match scan.stash_conflict(
        DuplicateKey::IndexBuild,
        storage,
        txid,
        table_index,
        def,
        values,
        other,
        arena,
    ) {
        Ok(()) => exclusion_violation(DuplicateKey::IndexBuild, scan.exclusion.name),
        Err(error) => error,
    }
}

/// Whether both keys are equal under the index's NULL-equality rule.
fn key_equal(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    columns: &[u16],
    values: &[Datum],
    other: &[Datum],
    nulls_not_distinct: bool,
) -> Result<bool, SqlError> {
    for &column in columns {
        let index = column as usize;
        if values[index].is_null() || other[index].is_null() {
            if nulls_not_distinct && values[index].is_null() && other[index].is_null() {
                continue;
            }
            return Ok(false);
        }
        if !compare_datums_collated(
            storage,
            txid,
            def.columns()[index].collation,
            &values[index],
            &other[index],
        )?
        .is_eq()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Compares one encoded plain-column value-index key with a candidate row.
/// Durable probes already carry this key, so uniqueness need not reenter the
/// object-backed row reader while its value-index block is borrowed.
fn encoded_key_equal(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    columns: &[u16],
    values: &[Datum],
    encoded: &[u8],
    nulls_not_distinct: bool,
) -> Result<bool, SqlError> {
    let mut types = [ColType::Bool; crate::storage::MAX_INDEX_COLS];
    for (position, &column) in columns.iter().enumerate() {
        types[position] = def.columns()[column as usize].ctype;
    }
    let mut other = [Datum::Null; crate::storage::MAX_INDEX_COLS];
    rowenc::decode(
        encoded,
        &types[..columns.len()],
        &mut other[..columns.len()],
    )?;
    for (position, &column) in columns.iter().enumerate() {
        let value = values[column as usize];
        let candidate = other[position];
        if value.is_null() || candidate.is_null() {
            if nulls_not_distinct && value.is_null() && candidate.is_null() {
                continue;
            }
            return Ok(false);
        }
        if !compare_datums_collated(
            storage,
            txid,
            def.columns()[column as usize].collation,
            &value,
            &candidate,
        )?
        .is_eq()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

struct IndexKeyEquality<'a> {
    storage: &'a Storage,
    txid: u32,
    collations: &'a [crate::sql::ast::Collation],
    operator_classes: &'a [crate::storage::IndexOperatorClass],
    nulls_not_distinct: bool,
    arena: &'a Arena,
}

fn index_key_values_equal(
    equality: &IndexKeyEquality<'_>,
    values: &[Datum],
    other: &[Datum],
) -> Result<bool, SqlError> {
    for (index, (value, other_value)) in values.iter().zip(other).enumerate() {
        if value.is_null() || other_value.is_null() {
            if equality.nulls_not_distinct && value.is_null() && other_value.is_null() {
                continue;
            }
            return Ok(false);
        }
        let equal = match equality.operator_classes[index] {
            // A pattern class compares strings byte by byte, whatever the
            // key's collation.
            crate::storage::IndexOperatorClass::Btree(class) if class.is_pattern() => {
                compare_datums_collated(
                    equality.storage,
                    equality.txid,
                    crate::sql::ast::Collation::C,
                    value,
                    other_value,
                )?
                .is_eq()
            }
            crate::storage::IndexOperatorClass::Btree(_)
            | crate::storage::IndexOperatorClass::Hash(_)
            | crate::storage::IndexOperatorClass::Brin(_)
            | crate::storage::IndexOperatorClass::Gist(_)
            | crate::storage::IndexOperatorClass::Gin(_)
            | crate::storage::IndexOperatorClass::SpGist(_) => compare_datums_collated(
                equality.storage,
                equality.txid,
                equality.collations[index],
                value,
                other_value,
            )?
            .is_eq(),
            crate::storage::IndexOperatorClass::Catalog(oid) => {
                let slot = equality
                    .storage
                    .operator_class_slot_by_oid(oid, equality.txid)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_OBJECT,
                            "index operator class does not exist"
                        )
                    })?;
                let function = equality
                    .storage
                    .operator_class_for(slot, equality.txid)
                    .comparison_function()
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_OBJECT,
                            "missing support function 1 for index operator class"
                        )
                    })?;
                crate::sql::query::execute_index_comparison(
                    equality.storage,
                    equality.txid,
                    function.function,
                    *value,
                    *other_value,
                    equality.arena,
                )?
                .is_eq()
            }
        };
        if !equal {
            return Ok(false);
        }
    }
    Ok(true)
}

fn resolve_index_operator_classes(
    index: &crate::storage::IndexDef,
) -> Result<[Option<crate::storage::IndexOperatorClass>; crate::storage::MAX_INDEX_COLS], SqlError>
{
    let mut resolved = [None; crate::storage::MAX_INDEX_COLS];
    for (position, value) in resolved.iter_mut().enumerate().take(index.n_cols) {
        *value = Some(index.resolved_operator_classes[position].ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "index key has no resolved operator class"
            )
        })?);
    }
    Ok(resolved)
}

pub(crate) fn index_key_collations(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    columns: &[u16],
    expressions: &[Option<&Expr<'_>>],
    arena: &Arena,
) -> Result<[crate::sql::ast::Collation; crate::storage::MAX_INDEX_COLS], SqlError> {
    let mut collations = [crate::sql::ast::Collation::None; crate::storage::MAX_INDEX_COLS];
    let row = RowCtx {
        table_oid: None,
        def: crate::storage::RelationDefinition::from_definition(def),
        values: &[],
        alias: None,
    };
    for (index, expression) in expressions.iter().enumerate() {
        collations[index] = match expression {
            Some(expression) => {
                let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
                resolved_expression_collation(expression, &row, Some(&catalog))?
            }
            None => def.columns()[columns[index] as usize].collation,
        };
    }
    Ok(collations)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn index_key_values<'a>(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    row: &[Datum<'a>],
    columns: &[u16],
    expressions: &[Option<&'a Expr<'a>>],
    evaluation: KeyEvaluation,
    arena: &'a Arena,
) -> Result<[Datum<'a>; crate::storage::MAX_INDEX_COLS], SqlError> {
    let mut keys = [Datum::Null; crate::storage::MAX_INDEX_COLS];
    let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        catalog: Some(&catalog),
        ..crate::sql::eval::NO_HOOKS
    };
    for (position, expression) in expressions.iter().enumerate() {
        keys[position] = match expression {
            Some(expression) => {
                crate::sql::query::index_key_calls::evaluating_key(evaluation, || {
                    eval_full(
                        expression,
                        arena,
                        crate::sql::eval::NO_PARAMS,
                        &RowCtx {
                            table_oid: None,
                            def: crate::storage::RelationDefinition::from_definition(def),
                            values: row,
                            alias: None,
                        },
                        &hooks,
                    )
                })
                // The key's text was stored by an earlier statement: its
                // positions mean nothing in the one that evaluates it.
                .inspect_err(|error| {
                    crate::sql::error_position::take_position(error);
                })?
            }
            None => row[columns[position] as usize],
        };
        // A named composite key, such as a whole row `(t)`, is kept in the
        // stored form a composite column has.
        if let Datum::Composite { slot, .. } = keys[position] {
            keys[position] = Datum::CompositeText {
                slot,
                physical_fields: super::stored_physical_fields(slot, storage, txid)?,
                text: super::composite_storage_text(keys[position], slot, storage, txid, arena)?,
            };
        }
    }
    Ok(keys)
}

/// The unique violation of index or key `name` for the key `keys`, its
/// columns named as `pg_get_indexdef_columns` names them: each expression key
/// deparsed from its binding.
#[allow(clippy::too_many_arguments)]
fn index_key_violation(
    storage: &Storage,
    table_index: usize,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    name: SqlName,
    columns: &[u16],
    expressions: &[Option<&Expr<'_>>],
    expression_texts: &[Option<&str>],
    keys: &[Datum],
    duplicate: DuplicateKey,
    arena: &Arena,
) -> SqlError {
    let mut displays = [None; crate::storage::MAX_INDEX_COLS];
    for (position, display) in displays.iter_mut().enumerate().take(columns.len()) {
        if let (Some(expression), Some(source)) =
            (expressions[position], expression_texts[position])
        {
            match crate::sql::catalog::index_key_display(
                storage,
                txid,
                table_index,
                expression,
                source,
                arena,
            ) {
                Ok(text) => *display = Some(text),
                Err(error) => return error,
            }
        }
    }
    let names = columns.iter().enumerate().map(|(position, column)| {
        displays[position].unwrap_or(def.columns()[*column as usize].name.as_str())
    });
    let values = keys.iter().copied();
    let visible = key_values_visible(
        storage,
        table_index,
        txid,
        &mut columns
            .iter()
            .enumerate()
            .map(|(position, column)| expressions[position].is_none().then_some(*column)),
    );
    duplicate_key_error(duplicate, name, def, visible, &mut { names }, &mut {
        values
    })
}

#[cfg(test)]
thread_local! {
    /// Rows the worker's expression, partial and exclusion checks compared
    /// with a written row.
    pub(crate) static KEY_CANDIDATES_COMPARED: core::cell::Cell<u64> =
        const { core::cell::Cell::new(0) };
    /// Key checks that read the whole table because no value binding named
    /// the rows that may hold the key.
    pub(crate) static KEY_TABLE_WALKS: core::cell::Cell<u64> =
        const { core::cell::Cell::new(0) };
}

fn count_key_candidate() {
    #[cfg(test)]
    KEY_CANDIDATES_COMPARED.with(|compared| compared.set(compared.get() + 1));
}

fn count_key_table_walk() {
    #[cfg(test)]
    KEY_TABLE_WALKS.with(|walks| walks.set(walks.get() + 1));
}

/// `row`'s entry under unique index `index` of `def`, as the index's value
/// binding and pending key registration hold it: [`index_entry_key_hash`] of
/// its evaluated key, or `None` when the index holds no entry the row could
/// collide on.
pub(crate) fn unique_index_entry_hash<'a>(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    index: &crate::storage::IndexDef,
    row: &[Datum<'a>],
    arena: &'a Arena,
) -> Result<Option<u64>, SqlError> {
    if let Some(source) = index.predicate {
        let predicate = super::expression_bindings::bound_index_expression(
            source.as_str(),
            storage,
            index,
            crate::storage::ExpressionOwner::IndexPredicate,
            txid,
            arena,
        )?;
        if !index_predicate_matches(
            storage,
            txid,
            def,
            row,
            predicate,
            KeyEvaluation::Recomputed,
            arena,
        )? {
            return Ok(None);
        }
    }
    let mut expressions = [None; crate::storage::MAX_INDEX_COLS];
    for (position, source) in index.expressions.iter().enumerate().take(index.n_cols) {
        if let Some(source) = source {
            expressions[position] = Some(super::expression_bindings::bound_index_expression(
                source.as_str(),
                storage,
                index,
                crate::storage::ExpressionOwner::IndexKey(position as u8),
                txid,
                arena,
            )?);
        }
    }
    let keys = index_key_values(
        storage,
        txid,
        def,
        row,
        &index.columns[..index.n_cols],
        &expressions[..index.n_cols],
        KeyEvaluation::Recomputed,
        arena,
    )?;
    index_entry_key_hash(storage, txid, index, &keys[..index.n_cols])
}

/// The hash of `keys`, a row's evaluated key under unique index `index`, or
/// `None` when a NULL keeps the key distinct from every other. Equal keys
/// hash alike under every built-in operator class. A position compared by a
/// user-defined operator class contributes nothing: its equality is that
/// class's function. The index's value binding holds the same hash for keys
/// without NULLs.
pub(crate) fn index_entry_key_hash(
    storage: &Storage,
    txid: u32,
    index: &crate::storage::IndexDef,
    keys: &[Datum],
) -> Result<Option<u64>, SqlError> {
    if !index.nulls_not_distinct && keys.iter().any(Datum::is_null) {
        return Ok(None);
    }
    let mut positions = [0u16; crate::storage::MAX_INDEX_COLS];
    let mut hashed = 0;
    for (position, class) in index.resolved_operator_classes[..keys.len()]
        .iter()
        .enumerate()
    {
        if matches!(class, Some(crate::storage::IndexOperatorClass::Catalog(_))) {
            continue;
        }
        positions[hashed] = position as u16;
        hashed += 1;
    }
    hash_key_catalog(storage, txid, keys, &positions[..hashed]).map(Some)
}

/// Visits the committed rows value binding `binding` of a table names for
/// `hash`, once the probe has finished: no row is read while the binding's
/// durable block is borrowed. A candidate the probe read a stored key for (a
/// durable generation, or the overlay of later commits) is kept only when
/// `keep` accepts that key, and is visited as inexact: a durable generation
/// may name a row by a key an image a later commit replaced held. A
/// candidate of the resident map holds `hash` in its current committed image.
/// Returns false when the binding is incomplete.
fn for_each_binding_candidate(
    storage: &Storage,
    table_index: usize,
    binding: usize,
    hash: u64,
    arena: &Arena,
    keep: &mut dyn FnMut(&[u8]) -> Result<bool, SqlError>,
    each: &mut dyn FnMut(u64, bool) -> Result<ControlFlow<()>, SqlError>,
) -> Result<bool, SqlError> {
    let mut count = 0usize;
    if !storage.probe_value_binding(table_index, binding, hash, |_, key| {
        if key.map_or(Ok(true), &mut *keep)? {
            count += 1;
        }
        Ok(())
    })? {
        return Ok(false);
    }
    let candidates = arena
        .alloc_slice_with(count, |_| (0u64, false))
        .map_err(|_| crate::sql::eval::arena_full())?;
    let mut fill = 0usize;
    let complete = storage.probe_value_binding(table_index, binding, hash, |rowid, key| {
        if !key.map_or(Ok(true), &mut *keep)? {
            return Ok(());
        }
        // The table's key claim keeps commits from changing the binding.
        let slot = candidates.get_mut(fill).ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "an index binding changed while its candidates were read"
            )
        })?;
        *slot = (rowid, key.is_none());
        fill += 1;
        Ok(())
    })?;
    if !complete || fill != count {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "an index binding changed while its candidates were read"
        ));
    }
    for &(rowid, exact) in candidates.iter() {
        if each(rowid, exact)?.is_break() {
            break;
        }
    }
    Ok(true)
}

/// A unique index whose key holds expressions or whose predicate selects its
/// rows, or that compares with its own collations or operator classes: its
/// key is evaluated for each row it compares.
pub(crate) struct EvaluatedIndexKey<'i, 'a> {
    pub(crate) index: &'i crate::storage::IndexDef,
    expressions: [Option<&'a Expr<'a>>; crate::storage::MAX_INDEX_COLS],
    expression_texts: [Option<&'a str>; crate::storage::MAX_INDEX_COLS],
    classes: [crate::storage::IndexOperatorClass; crate::storage::MAX_INDEX_COLS],
    predicate: Option<&'a Expr<'a>>,
}

impl<'i, 'a> EvaluatedIndexKey<'i, 'a> {
    /// The evaluated key of unique index `index` of `def`, or `None` when the
    /// index compares plain columns as the table does: those keys are checked
    /// as plain column keys.
    pub(crate) fn of(
        storage: &Storage,
        txid: u32,
        def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
        index: &'i crate::storage::IndexDef,
        arena: &'a Arena,
    ) -> Result<Option<Self>, SqlError> {
        let mut expressions = [None; crate::storage::MAX_INDEX_COLS];
        let mut expression_texts = [None; crate::storage::MAX_INDEX_COLS];
        for (position, source) in index.expressions.iter().enumerate().take(index.n_cols) {
            if let Some(source) = source {
                let source = arena
                    .alloc_str(source.as_str())
                    .map_err(|_| crate::sql::eval::arena_full())?;
                expression_texts[position] = Some(source);
                expressions[position] = Some(super::expression_bindings::bound_index_expression(
                    source,
                    storage,
                    index,
                    crate::storage::ExpressionOwner::IndexKey(position as u8),
                    txid,
                    arena,
                )?);
            }
        }
        let resolved = resolve_index_operator_classes(index)?;
        let custom = resolved[..index.n_cols]
            .iter()
            .any(|class| matches!(class, Some(crate::storage::IndexOperatorClass::Catalog(_))));
        let custom_collation =
            index.columns[..index.n_cols]
                .iter()
                .enumerate()
                .any(|(position, column)| {
                    index.collations[position] != def.columns()[*column as usize].collation
                });
        if !(custom
            || custom_collation
            || index.predicate.is_some()
            || expressions[..index.n_cols].iter().any(Option::is_some))
        {
            return Ok(None);
        }
        let predicate = index
            .predicate
            .map(|source| {
                super::expression_bindings::bound_index_expression(
                    source.as_str(),
                    storage,
                    index,
                    crate::storage::ExpressionOwner::IndexPredicate,
                    txid,
                    arena,
                )
            })
            .transpose()?;
        let mut classes = [crate::storage::IndexOperatorClass::Btree(
            crate::sql::types::BtreeOperatorClass::Int4,
        ); crate::storage::MAX_INDEX_COLS];
        for position in 0..index.n_cols {
            classes[position] = resolved[position].expect("index operator class resolved");
        }
        Ok(Some(Self {
            index,
            expressions,
            expression_texts,
            classes,
            predicate,
        }))
    }

    fn columns(&self) -> &'i [u16] {
        &self.index.columns[..self.index.n_cols]
    }

    fn expressions(&self) -> &[Option<&'a Expr<'a>>] {
        &self.expressions[..self.index.n_cols]
    }

    /// Forms the key of `row`, a row the index holds, as PostgreSQL forms
    /// the key of each row its index scan finds holding a probed key
    /// (`check_exclusion_or_unique_constraint`); the key is not kept.
    pub(crate) fn form_held_key(
        &self,
        storage: &Storage,
        txid: u32,
        def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
        row: &[Datum],
        arena: &Arena,
    ) -> Result<(), SqlError> {
        let mark = arena.mark();
        let formed = index_key_values(
            storage,
            txid,
            def,
            row,
            self.columns(),
            self.expressions(),
            KeyEvaluation::Formed,
            arena,
        )
        .map(drop);
        // SAFETY: the formed key is dropped unread.
        unsafe { arena.rewind_to(mark) };
        formed
    }

    /// `row`'s key, its predicate tested first as PostgreSQL's executor
    /// tests it: `None` when the row is outside the predicate.
    pub(crate) fn row_key(
        &self,
        storage: &Storage,
        txid: u32,
        def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
        row: &[Datum<'a>],
        evaluation: KeyEvaluation,
        arena: &'a Arena,
    ) -> Result<Option<[Datum<'a>; crate::storage::MAX_INDEX_COLS]>, SqlError> {
        if let Some(predicate) = self.predicate
            && !index_predicate_matches(storage, txid, def, row, predicate, evaluation, arena)?
        {
            return Ok(None);
        }
        index_key_values(
            storage,
            txid,
            def,
            row,
            self.columns(),
            self.expressions(),
            evaluation,
            arena,
        )
        .map(Some)
    }
}

/// A unique key a row is probed under: plain columns compared as the table
/// compares them, or a unique index's evaluated key.
#[derive(Clone, Copy)]
pub(crate) enum KeyProbe<'k, 'i, 'a> {
    Columns {
        columns: &'k [u16],
        nulls_not_distinct: bool,
    },
    Index(&'k EvaluatedIndexKey<'i, 'a>),
}

/// A row a key probe found holding the probed key.
pub(crate) struct KeyHolder<'b> {
    pub(crate) rowid: u64,
    /// The row's newest uncommitted change, by this transaction or another.
    pub(crate) pending: Option<crate::storage::PendingChange>,
    /// The version compared: the latest committed one, or the newest
    /// pending one (whose `committed_lsn` is `None`).
    pub(crate) snapshot: crate::storage::RowSnapshot,
    pub(crate) bytes: &'b [u8],
}

impl KeyProbe<'_, '_, '_> {
    /// Whether the decoded row `other` holds `candidate`: a written row for
    /// plain columns, an evaluated key for an index. An index's predicate is
    /// tested on `other` only when `outside_index`: a row the probe read
    /// without its index entry.
    #[allow(clippy::too_many_arguments)]
    fn holds(
        &self,
        storage: &Storage,
        txid: u32,
        def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
        candidate: &[Datum],
        other: &[Datum],
        outside_index: bool,
        arena: &Arena,
    ) -> Result<bool, SqlError> {
        match self {
            Self::Columns {
                columns,
                nulls_not_distinct,
            } => key_equal(
                storage,
                txid,
                def,
                columns,
                candidate,
                other,
                *nulls_not_distinct,
            ),
            Self::Index(key) => {
                count_key_candidate();
                if outside_index
                    && let Some(predicate) = key.predicate
                    && !index_predicate_matches(
                        storage,
                        txid,
                        def,
                        other,
                        predicate,
                        KeyEvaluation::Recomputed,
                        arena,
                    )?
                {
                    return Ok(false);
                }
                let n = key.index.n_cols;
                let other_keys = index_key_values(
                    storage,
                    txid,
                    def,
                    other,
                    key.columns(),
                    key.expressions(),
                    KeyEvaluation::Recomputed,
                    arena,
                )?;
                index_key_values_equal(
                    &IndexKeyEquality {
                        storage,
                        txid,
                        collations: &key.index.collations[..n],
                        operator_classes: &key.classes[..n],
                        nulls_not_distinct: key.index.nulls_not_distinct,
                        arena,
                    },
                    candidate,
                    &other_keys[..n],
                )
            }
        }
    }
}

/// Visits each row other than `self_rowid` that holds `candidate` under
/// `probe`, until `visit` breaks: `candidate` is the written row for plain
/// columns and its evaluated key, which hashes to `hash`, for an index.
/// Committed rows come from the key's value binding when it serves the key,
/// else from the authoritative row walk; the transaction's own changes and
/// other transactions' pending rows come from the pending key index. An
/// index's key is evaluated only for the rows these name, and its predicate
/// only for rows the walk or a stored generation reads. The caller holds the
/// table's key claim.
#[allow(clippy::too_many_arguments)]
pub(crate) fn for_each_key_holder(
    storage: &Storage,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    probe: KeyProbe<'_, '_, '_>,
    candidate: &[Datum],
    hash: u64,
    self_rowid: Option<u64>,
    txid: u32,
    arena: &Arena,
    visit: &mut dyn FnMut(&KeyHolder<'_>) -> Result<ControlFlow<()>, SqlError>,
) -> Result<ControlFlow<()>, SqlError> {
    let decoder =
        crate::storage::RelationRowDecoder::new(def, &storage.table_def(table_index, txid))?;
    let (columns, nulls_not_distinct, has_null) = match probe {
        KeyProbe::Columns {
            columns,
            nulls_not_distinct,
        } => (
            columns,
            nulls_not_distinct,
            columns
                .iter()
                .any(|&column| candidate[column as usize].is_null()),
        ),
        KeyProbe::Index(key) => (
            key.columns(),
            key.index.nulls_not_distinct,
            candidate.iter().any(Datum::is_null),
        ),
    };
    let physical_columns =
        super::remap_columns(&storage.table_def(table_index, txid), def, columns)?;
    // Compares a row read at `home` and visits it when it holds the key.
    let mut compare = |rowid: u64,
                       pending: Option<crate::storage::PendingChange>,
                       home: crate::storage::VisibleRowHome,
                       outside_index: bool|
     -> Result<ControlFlow<()>, SqlError> {
        let snapshot = home.snapshot();
        storage.with_row_bytes(table_index, rowid, home, |bytes| {
            let mut other = [Datum::Null; MAX_COLUMNS];
            decoder.decode(bytes, &mut other)?;
            // The other row's key never outlives its comparison.
            let mark = arena.mark();
            let held = probe.holds(storage, txid, def, candidate, &other, outside_index, arena);
            // SAFETY: only a Boolean or an owned error escapes.
            unsafe { arena.rewind_to(mark) };
            if !held? {
                return Ok(ControlFlow::Continue(()));
            }
            visit(&KeyHolder {
                rowid,
                pending,
                snapshot,
                bytes,
            })
        })
    };
    let pending_definition = storage.has_pending_table_def(table_index, txid);
    // A rewrite made every row this transaction's own: the pending pass
    // reads them all.
    if !(pending_definition && storage.pending_table_rows_rewritten(table_index, txid)) {
        // A binding holds the committed table shape, and keys with a NULL
        // element only when a `NULLS NOT DISTINCT` key it serves needs them.
        let binding = if pending_definition {
            None
        } else {
            match probe {
                KeyProbe::Columns { .. } => storage
                    .value_binding_for_columns(table_index, &physical_columns[..columns.len()]),
                KeyProbe::Index(key) => {
                    storage.value_binding_for_index(table_index, key.index.created_at)
                }
            }
            .filter(|&binding| {
                !has_null
                    || (nulls_not_distinct
                        && storage.value_binding_holds_null_keys(table_index, binding))
            })
        };
        let mut flow = ControlFlow::Continue(());
        let served = match binding {
            Some(binding) => for_each_binding_candidate(
                storage,
                table_index,
                binding,
                hash,
                arena,
                &mut |encoded| match probe {
                    KeyProbe::Columns { .. } => encoded_key_equal(
                        storage,
                        txid,
                        def,
                        columns,
                        candidate,
                        encoded,
                        nulls_not_distinct,
                    ),
                    KeyProbe::Index(_) => Ok(true),
                },
                &mut |rowid, exact| {
                    // Own writes supersede the committed key; the pending pass
                    // reads their current key.
                    if Some(rowid) == self_rowid
                        || storage.row_has_own_pending(table_index, rowid, txid)
                    {
                        return Ok(ControlFlow::Continue(()));
                    }
                    let Some(state) = storage.row_state(table_index, rowid)? else {
                        return Ok(ControlFlow::Continue(()));
                    };
                    let pending = state.pending_last();
                    let Some(home) = storage.committed_row_home(table_index, rowid, state)? else {
                        return Ok(ControlFlow::Continue(()));
                    };
                    flow = compare(rowid, pending, home, !exact)?;
                    Ok(flow)
                },
            )?,
            None => false,
        };
        if !served {
            count_key_table_walk();
            storage.validation_read().for_each_row_state(
                storage,
                table_index,
                &mut |rowid, state| {
                    let pending = state.pending_last();
                    if Some(rowid) == self_rowid
                        || pending.is_some_and(|change| change.txid == txid)
                    {
                        return Ok(ControlFlow::Continue(()));
                    }
                    let Some(home) =
                        storage.uniqueness_row_home(table_index, rowid, state, txid)?
                    else {
                        return Ok(ControlFlow::Continue(()));
                    };
                    flow = compare(rowid, pending, home, true)?;
                    Ok(flow)
                },
            )?;
        }
        if flow.is_break() {
            return Ok(flow);
        }
    }
    let signature = match probe {
        KeyProbe::Columns { .. } => crate::storage::PendingKeySignature::new(
            table_index,
            &physical_columns[..columns.len()],
        )?,
        KeyProbe::Index(key) => crate::storage::PendingKeySignature::evaluated(
            table_index,
            crate::storage::EvaluatedKey::Index(key.index.created_at),
        ),
    };
    let mut flow = ControlFlow::Continue(());
    storage.for_each_pending_key_change(&signature, txid, hash, &mut |rowid, pending, image| {
        if Some(rowid) == self_rowid {
            return Ok(ControlFlow::Continue(()));
        }
        // A pending delete has no key.
        let Some(image) = image else {
            return Ok(ControlFlow::Continue(()));
        };
        flow = compare(rowid, Some(pending), image, false)?;
        Ok(flow)
    })?;
    Ok(flow)
}

/// Enforces a unique index whose key [`EvaluatedIndexKey`] evaluates:
/// a row holding the written row's key is a unique violation, or a wait for
/// another transaction that is writing it.
#[allow(clippy::too_many_arguments)]
fn enforce_expression_index_uniqueness<'a>(
    storage: &Storage,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum<'a>],
    self_rowid: Option<u64>,
    txid: u32,
    key: &EvaluatedIndexKey<'_, 'a>,
    name: SqlName,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    // The check and the publication of the checked row are one step for
    // other writers of this table.
    storage.claim_table_keys(table_index)?;
    // The row's write formed the key (`IndexKeyOrder`) before this check.
    let Some(keys) = key.row_key(storage, txid, def, values, KeyEvaluation::Recomputed, arena)?
    else {
        return Ok(());
    };
    let n = key.index.n_cols;
    let Some(hash) = index_entry_key_hash(storage, txid, key.index, &keys[..n])? else {
        return Ok(());
    };
    // A holder is an error, so the visit never breaks.
    let _ = for_each_key_holder(
        storage,
        table_index,
        def,
        KeyProbe::Index(key),
        &keys[..n],
        hash,
        self_rowid,
        txid,
        arena,
        &mut |holder| {
            if let Some(pending) = holder.pending.filter(|pending| pending.txid != txid) {
                storage.wait_for_transaction(txid, pending.txid)?;
                return Err(sql_err!(
                    sqlstate::INTERNAL_LOCK_WAIT,
                    "statement is waiting for a concurrent unique-key writer"
                ));
            }
            Err(index_key_violation(
                storage,
                table_index,
                txid,
                def,
                name,
                key.columns(),
                key.expressions(),
                &key.expression_texts[..n],
                &keys[..n],
                DuplicateKey::Write,
                arena,
            ))
        },
    )?;
    Ok(())
}

/// Visits each row other than `self_rowid` that holds `values`' key on
/// plain `columns` (see [`for_each_key_holder`]), until `visit` breaks. A
/// NULL keeps the key distinct unless `nulls_not_distinct`. A key that can
/// collide claims the table's keys first: the check and the publication of
/// the checked row are one step for other writers of this table.
#[allow(clippy::too_many_arguments)]
pub(crate) fn for_each_column_key_holder(
    storage: &Storage,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    columns: &[u16],
    nulls_not_distinct: bool,
    self_rowid: Option<u64>,
    txid: u32,
    arena: &Arena,
    visit: &mut dyn FnMut(&KeyHolder<'_>) -> Result<ControlFlow<()>, SqlError>,
) -> Result<ControlFlow<()>, SqlError> {
    if !nulls_not_distinct && columns.iter().any(|&c| values[c as usize].is_null()) {
        return Ok(ControlFlow::Continue(()));
    }
    storage.claim_table_keys(table_index)?;
    let hash = hash_key_catalog(storage, txid, values, columns)?;
    for_each_key_holder(
        storage,
        table_index,
        def,
        KeyProbe::Columns {
            columns,
            nulls_not_distinct,
        },
        values,
        hash,
        self_rowid,
        txid,
        arena,
        visit,
    )
}

/// The shared uniqueness enforcement for one key (a single-column flag, a
/// table-level key, or a unique index on plain columns). Enforcing a key
/// waits for a concurrent writer and reports 23505 if a conflict persists.
/// The first check of a deferrable key returns `Break` on a possible conflict.
#[allow(clippy::too_many_arguments)]
fn enforce_key_uniqueness(
    storage: &Storage,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    self_rowid: Option<u64>,
    txid: u32,
    columns: &[u16],
    nulls_not_distinct: bool,
    name: SqlName,
    conflict: KeyConflict,
    arena: &Arena,
) -> Result<ControlFlow<()>, SqlError> {
    for_each_column_key_holder(
        storage,
        table_index,
        def,
        values,
        columns,
        nulls_not_distinct,
        self_rowid,
        txid,
        arena,
        &mut |holder| {
            let KeyConflict::Enforce(duplicate) = conflict else {
                return Ok(ControlFlow::Break(()));
            };
            if let Some(pending) = holder.pending.filter(|pending| pending.txid != txid) {
                storage.wait_for_transaction(txid, pending.txid)?;
                return Err(sql_err!(
                    sqlstate::INTERNAL_LOCK_WAIT,
                    "statement is waiting for a concurrent unique-key writer"
                ));
            }
            Err(unique_violation(
                storage,
                table_index,
                txid,
                duplicate,
                name,
                def,
                columns,
                values,
            ))
        },
    )
}

pub(crate) fn index_predicate_matches(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    predicate: &Expr,
    evaluation: KeyEvaluation,
    arena: &Arena,
) -> Result<bool, SqlError> {
    let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        catalog: Some(&catalog),
        ..crate::sql::eval::NO_HOOKS
    };
    let matched = crate::sql::query::index_key_calls::evaluating_key(evaluation, || {
        eval_full(
            predicate,
            arena,
            crate::sql::eval::NO_PARAMS,
            &RowCtx {
                table_oid: None,
                def: crate::storage::RelationDefinition::from_definition(def),
                values,
                alias: None,
            },
            &hooks,
        )
    })?;
    match matched {
        Datum::Bool(value) => Ok(value),
        Datum::Null => Ok(false),
        _ => Err(sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "argument of WHERE must be type boolean, not type {}",
            "unknown"
        )),
    }
}

/// A unique or exclusion constraint a row must satisfy, named by its
/// position in the table definition or by its unique index.
pub(crate) enum RowKey<'d> {
    /// A single-column `UNIQUE` or `PRIMARY KEY` column flag.
    Column(usize),
    /// A table-level `UNIQUE` or `PRIMARY KEY` constraint.
    Table(&'d crate::storage::UniqueKey),
    /// An exclusion constraint, by its position in `def.exclusions()`.
    Exclusion(usize),
    /// A `CREATE UNIQUE INDEX` index.
    Index(&'d crate::storage::IndexDef),
}

impl RowKey<'_> {
    /// The OID of the key's index. A key this statement is adding has no
    /// index yet; its index will be the table's newest, so it sorts last.
    pub(crate) fn index_oid<B: crate::storage::DefinitionBacking>(
        &self,
        def: &crate::storage::TableDefinition<B>,
    ) -> i32 {
        let identity = match *self {
            Self::Column(column) => def.column_index_identity(column),
            Self::Table(key) => key.index_identity,
            Self::Exclusion(position) => def.exclusions()[position].index_identity,
            Self::Index(index) => return crate::sql::catalog::explicit_index_oid(index),
        };
        identity.map_or(i32::MAX, crate::storage::RelationIdentity::oid)
    }
}

/// Which keys of a row a size check forms.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexSizes {
    /// Every key: the constraint keys over plain columns, then each index.
    All,
    /// Only the constraint keys over plain columns, which call no routine.
    Constraints,
    /// The index with this OID.
    Index(i32),
}

/// Forms a written row's index keys in index OID order, each before the
/// uniqueness of any later key is checked, as PostgreSQL's executor forms
/// each index's entry and inserts it before the next index's: a key that
/// fails first stops the row before a later key's routines run.
#[derive(Default)]
pub(crate) struct IndexKeyOrder {
    after: Option<i32>,
    done: bool,
}

impl IndexKeyOrder {
    /// Forms the keys of the indexes up to OID `through`, or of every
    /// remaining index.
    fn through(
        &mut self,
        storage: &Storage,
        def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
        values: &[Datum],
        through: Option<i32>,
        txid: u32,
        arena: &Arena,
    ) -> Result<(), SqlError> {
        while !self.done {
            let next = storage
                .indexes_for(def.schema.as_str(), def.name.as_str(), txid)
                .filter(|index| index.mutable_for(txid).kind.live())
                .map(|index| crate::sql::catalog::explicit_index_oid(&index))
                .find(|oid| self.after.is_none_or(|after| *oid > after));
            let Some(oid) = next else {
                self.done = true;
                break;
            };
            if through.is_some_and(|through| oid > through) {
                break;
            }
            check_index_tuple_sizes(
                storage,
                def,
                values,
                IndexSizes::Index(oid),
                HeapTuple::New,
                IndexRowEvaluation::Each(KeyEvaluation::Formed),
                txid,
                arena,
            )?;
            self.after = Some(oid);
        }
        Ok(())
    }
}

/// Visits every unique and exclusion constraint of `def` in index OID order,
/// the order PostgreSQL's executor inserts index entries and so checks them:
/// a row that violates two constraints names the one with the older index.
/// Constraint keys come from the definition; unique indexes from the index
/// catalog, scanned once per index visited plus once more.
pub(crate) fn for_each_row_key<'d, B: crate::storage::DefinitionBacking>(
    storage: &Storage,
    def: &'d crate::storage::TableDefinition<B>,
    txid: u32,
    visit: &mut dyn FnMut(RowKey<'_>) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    // A key this statement is adding has no index yet; its index will be
    // the table's newest, so it sorts after every existing one.
    let oid = |identity: Option<crate::storage::RelationIdentity>| {
        identity.map_or(i32::MAX, crate::storage::RelationIdentity::oid)
    };
    // The definition's key after `after` with the smallest index OID; keys
    // without one keep their definition order.
    let next_key = |after: Option<(i32, usize)>| {
        let mut best: Option<((i32, usize), RowKey<'d>)> = None;
        let mut ordinal = 0;
        let mut consider = |oid: i32, key: RowKey<'d>| {
            let order = (oid, ordinal);
            ordinal += 1;
            if after.is_none_or(|after| order > after)
                && best.as_ref().is_none_or(|(best, _)| order < *best)
            {
                best = Some((order, key));
            }
        };
        for (column, metadata) in def.columns().iter().enumerate() {
            if metadata.unique {
                consider(
                    oid(def.column_index_identity(column)),
                    RowKey::Column(column),
                );
            }
        }
        for key in def.uniques() {
            consider(oid(key.index_identity), RowKey::Table(key));
        }
        for (position, exclusion) in def.exclusions().iter().enumerate() {
            consider(oid(exclusion.index_identity), RowKey::Exclusion(position));
        }
        best
    };
    let mut key_after = None;
    let mut index_after = None;
    loop {
        let index = storage
            .unique_indexes_for(def.schema.as_str(), def.name.as_str(), txid)
            .map(|index| (crate::sql::catalog::explicit_index_oid(&index), index))
            .filter(|(oid, _)| index_after.is_none_or(|after| *oid > after))
            .min_by_key(|(oid, _)| *oid);
        while let Some((order, key)) = next_key(key_after) {
            if index.as_ref().is_some_and(|(bound, _)| order.0 > *bound) {
                break;
            }
            visit(key)?;
            key_after = Some(order);
        }
        let Some((oid, index)) = index else {
            return Ok(());
        };
        visit(RowKey::Index(&index))?;
        index_after = Some(oid);
    }
}

/// Enforces a written row's unique and exclusion constraints, unique indexes
/// included, in index OID order; deferrable constraints of a stored row are
/// queued for their transaction instead.
#[allow(clippy::too_many_arguments)]
fn check_row_keys(
    storage: &Storage,
    table_index: usize,
    constraint_table: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    schema: &[ColType],
    values: &[Datum],
    row: ConstraintRow,
    txid: u32,
    mut txn: Option<&mut TxnState>,
    expressions: &ParsedChecks,
    order: &mut IndexKeyOrder,
    arena: &Arena,
) -> Result<(), SqlError> {
    let self_rowid = row.excluded();
    // Existing rows meeting a new key are its index being built; a unique
    // key's build sorts them all at once (`check_sorted_builds`).
    let existing = matches!(row, ConstraintRow::Existing { .. });
    let duplicate = if existing {
        DuplicateKey::IndexBuild
    } else {
        DuplicateKey::Write
    };
    let can_recheck = row.stored().is_some() && txn.is_some();
    // A deferrable key of a stored row is checked now, and only a row that
    // meets a possible conflict is queued for the recheck, as PostgreSQL's
    // partial unique check queues only those rows. The recheck then reports
    // that row against the one it met. A recheck trigger that does not fire
    // under `session_replication_role` queues nothing, so the row stays.
    let mut defer_on_conflict = |name: SqlName,
                                 recheck: crate::storage::TriggerEnabled,
                                 checked: ControlFlow<()>|
     -> Result<(), SqlError> {
        if checked.is_continue()
            || !recheck.fires_in(crate::sql::guc::active_session_replication_role()?)
        {
            return Ok(());
        }
        let (Some(rowid), Some(transaction)) = (row.stored(), txn.as_deref_mut()) else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a key recheck has no written row"
            ));
        };
        let identity = transaction.constraint_identity(constraint_table as u32, name);
        // The recheck is of the row version this command wrote.
        let written = storage
            .row_state(table_index, rowid)?
            .and_then(|state| state.pending_last())
            .filter(|pending| pending.txid == transaction.txid)
            .map_or(transaction.command_id(), |pending| pending.cid);
        transaction.pend_key_check_event(
            table_index as u16,
            key_recheck_trigger_name(def, name)?,
            identity,
            crate::sql::txn::KeyCheck::Unique,
            constraint_table as u16,
            if row.excluded().is_some() {
                crate::sql::ast::TriggerEvents::UPDATE
            } else {
                crate::sql::ast::TriggerEvents::INSERT
            },
            rowid,
            written,
            None,
        )
    };
    let conflict_mode = |deferrable| {
        if can_recheck && deferrable {
            KeyConflict::Recheck
        } else {
            KeyConflict::Enforce(duplicate)
        }
    };
    let mut check_row_key = |key: RowKey<'_>| match key {
        RowKey::Column(_) | RowKey::Table(_) | RowKey::Index(_) if existing => Ok(()),
        RowKey::Column(column) => {
            let name = def.column_key_name(column).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "inline unique key has no admitted name"
                )
            })?;
            enforce_key_uniqueness(
                storage,
                table_index,
                def,
                values,
                self_rowid,
                txid,
                &[column as u16],
                false,
                name,
                KeyConflict::Enforce(duplicate),
                arena,
            )
            .map(|_| ())
        }
        RowKey::Table(key) => {
            let checked = enforce_key_uniqueness(
                storage,
                table_index,
                def,
                values,
                self_rowid,
                txid,
                key.columns(),
                key.kind.nulls_not_distinct(),
                key.name,
                conflict_mode(key.timing.is_deferrable()),
                arena,
            )?;
            defer_on_conflict(key.name, key.recheck, checked)
        }
        // A stored row meets a non-deferrable exclusion constraint when its
        // index is built (`check_exclusion_build`).
        RowKey::Exclusion(position)
            if existing && !def.exclusions()[position].timing.is_deferrable() =>
        {
            Ok(())
        }
        RowKey::Exclusion(position) => {
            let exclusion = &def.exclusions()[position];
            let checked = enforce_exclusion_constraint(
                storage,
                table_index,
                def,
                schema,
                values,
                self_rowid,
                txid,
                exclusion,
                expressions[crate::storage::MAX_CHECKS + position],
                arena,
                row.validation_read(),
                conflict_mode(exclusion.timing.is_deferrable()),
            )?;
            defer_on_conflict(exclusion.name, exclusion.recheck, checked)
        }
        RowKey::Index(index) => check_unique_index(
            storage,
            table_index,
            def,
            values,
            self_rowid,
            txid,
            arena,
            index,
        ),
    };
    for_each_row_key(storage, def, txid, &mut |key| {
        order.through(storage, def, values, Some(key.index_oid(def)), txid, arena)?;
        check_row_key(key)
    })
}

/// Rejects an indexed tuple before its row or CREATE INDEX WAL can commit if
/// the immutable object generation cannot represent the key. Checkpoint is
/// never the first observer of this physical limit.
pub(crate) fn check_index_tuple_size(columns: &[u16], values: &[Datum]) -> Result<(), SqlError> {
    check_index_tuple_size_with_include(columns, &[], values)
}

pub(crate) fn check_index_tuple_size_with_include(
    columns: &[u16],
    include_columns: &[u16],
    values: &[Datum],
) -> Result<(), SqlError> {
    if columns.len() > crate::storage::MAX_INDEX_COLS {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "index has {} columns, exceeding the internal limit {}",
            columns.len(),
            crate::storage::MAX_INDEX_COLS
        ));
    }
    if include_columns.len() > crate::storage::MAX_COLUMNS {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "index has {} included columns, exceeding the internal limit {}",
            include_columns.len(),
            crate::storage::MAX_COLUMNS
        ));
    }
    let mut key = [Datum::Null; crate::storage::MAX_INDEX_COLS];
    for (at, column) in columns.iter().enumerate() {
        key[at] = *values.get(*column as usize).ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "index column position {} is outside row width {}",
                column,
                values.len()
            )
        })?;
    }
    check_index_key_tuple_size(&key[..columns.len()], include_columns, values)
}

fn check_index_key_tuple_size(
    key: &[Datum],
    include_columns: &[u16],
    values: &[Datum],
) -> Result<(), SqlError> {
    let encoded = rowenc::encoded_len(key);
    if encoded > crate::store::VALUE_INDEX_KEY_MAX {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "index row size {} exceeds maximum {}",
            encoded,
            crate::store::VALUE_INDEX_KEY_MAX
        ));
    }
    if !include_columns.is_empty() {
        let mut payload = [Datum::Null; crate::storage::MAX_COLUMNS];
        for (at, column) in include_columns.iter().enumerate() {
            payload[at] = *values.get(*column as usize).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "included column position {} is outside row width {}",
                    column,
                    values.len()
                )
            })?;
        }
        let physical =
            encoded.saturating_add(rowenc::encoded_len(&payload[..include_columns.len()]));
        if physical > crate::store::VALUE_INDEX_TUPLE_MAX {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "index row size {} exceeds maximum {}",
                physical,
                crate::store::VALUE_INDEX_TUPLE_MAX
            ));
        }
    }
    Ok(())
}

/// `BTMaxItemSize` with 8 kB blocks: a btree page holds at least three
/// items (`_bt_check_third_page`).
const BTREE_MAX_ITEM_SIZE: usize = 2704;
/// `TOAST_INDEX_TARGET` (`MaxHeapTupleSize / 16`): `index_form_tuple`
/// compresses a longer value of a type whose storage allows it.
const TOAST_INDEX_TARGET: usize = 510;
/// `_bt_check_third_page`'s hint.
const BTREE_ITEM_HINT: &str = "Values larger than 1/3 of a buffer page cannot be indexed.\nConsider a function index of an MD5 hash of the value, or use full text indexing.";

/// The heap tuple a checked index entry references.
#[derive(Clone, Copy)]
pub(crate) enum HeapTuple {
    /// A row being written, placed after the stored rows.
    New,
    /// A stored row an index build reads, at its [`scan_position`].
    Stored((u64, usize)),
}

/// Rows a [`scan_position`] block numbers: the most a tuple identifier's
/// offset holds.
const POSITIONS_PER_BLOCK: u64 = 65_535;

/// pos3ql's position of a table's `ordinal`th row (from 1) in a sequential
/// scan, as error details name a heap tuple (`(block,offset)`): pos3ql
/// stores no heap pages, so it numbers the rows in scan order, 65,535 to a
/// block. The first row is `(0,1)`, as in a PostgreSQL table whose rows
/// were only ever inserted.
pub(crate) const fn scan_position(ordinal: u64) -> (u64, usize) {
    let index = ordinal.saturating_sub(1);
    (
        index / POSITIONS_PER_BLOCK,
        (index % POSITIONS_PER_BLOCK) as usize + 1,
    )
}

/// The length of the btree tuple `index_form_tuple` forms of `key`, each
/// value sized as its declared type in `hints` where that differs from the
/// datum's own (`name`): a value longer than `TOAST_INDEX_TARGET` is
/// compressed when pglz shortens it enough, a short one takes a one-byte
/// header. Only values whose stored bytes pos3ql forms as PostgreSQL does
/// (text, `bytea`, `json`, `xml`, `tsvector`, geometric types) are
/// compressed; any other value counts at its full size, pos3ql's own limit.
pub(super) fn btree_tuple_size(
    key: &[Datum],
    hints: &[Option<i32>],
    storage: &Storage,
    txid: u32,
    arena: &Arena,
) -> Result<usize, SqlError> {
    let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
    let sizing = crate::sql::query::postgres_memory::Sizing {
        catalog: Some(&catalog),
        scratch: arena,
    };
    let mut data = 0usize;
    for (value, hint) in key.iter().zip(hints) {
        if value.is_null() {
            continue;
        }
        let stored = crate::sql::query::postgres_memory::stored(Some(&sizing), *hint, value);
        let layout = stored.layout;
        let aligned = |offset: usize| {
            offset.next_multiple_of(match layout.alignment {
                b'd' => 8,
                b'i' => 4,
                b's' => 2,
                _ => 1,
            })
        };
        if layout.length > 0 {
            data = aligned(data) + layout.length as usize;
            continue;
        }
        // A `name` key is stored as `cstring` (`name_ops`' `opckeytype`):
        // its bytes and the terminator.
        if layout.length != -1 {
            data += crate::storage::statistics::scalar::raw_value_length(value) + 1;
            continue;
        }
        let payload = stored.payload;
        if payload + 4 > TOAST_INDEX_TARGET && matches!(layout.storage, b'x' | b'm') {
            match crate::sql::toast::pglz_compression(value, payload, arena)? {
                crate::sql::toast::Compression::Compressed(size) => {
                    data = aligned(data) + size;
                    continue;
                }
                crate::sql::toast::Compression::Incompressible
                | crate::sql::toast::Compression::Unknown => {}
            }
        }
        data = if layout.storage != b'p' && payload < 127 {
            data + payload + 1
        } else {
            aligned(data) + payload + 4
        };
    }
    // `IndexTupleData`, then a null bitmap's four bytes when a value is NULL.
    let header = if key.iter().any(Datum::is_null) {
        16
    } else {
        8
    };
    Ok((header + data).next_multiple_of(8))
}

/// `_bt_check_third_page` of the btree index `index_name` on the table
/// `def` (slot `table_slot`), whose entry `entry` the row at `heap` forms.
#[allow(clippy::too_many_arguments)]
fn check_btree_item_size(
    storage: &Storage,
    table_slot: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    index_name: &str,
    entry: &[Datum],
    hints: &[Option<i32>],
    heap: HeapTuple,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    let size = btree_tuple_size(entry, hints, storage, txid, arena)?;
    if size <= BTREE_MAX_ITEM_SIZE {
        return Ok(());
    }
    let (page, offset) = match heap {
        HeapTuple::Stored(position) => position,
        HeapTuple::New => super::new_row_heap_position(storage, table_slot, txid, arena)?,
    };
    crate::sql::eval::stash_full_diagnostic(crate::sql::eval::Diagnostic::new(
        Some(crate::sql::eval::DiagnosticText::format(format_args!(
            "Index row references tuple ({},{}) in relation \"{}\".",
            page,
            offset,
            def.name.as_str()
        ))),
        Some(crate::sql::eval::DiagnosticText::copy(BTREE_ITEM_HINT)),
        crate::sql::eval::ErrorObjects::table_constraint(
            def.schema.as_str(),
            def.name.as_str(),
            index_name,
        ),
    ));
    Err(sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "index row size {} exceeds btree version 4 maximum {} for index \"{}\"",
        size,
        BTREE_MAX_ITEM_SIZE,
        index_name
    ))
}

/// How a pass over rows evaluates each index's predicate and keys.
#[derive(Clone, Copy)]
pub(crate) enum IndexRowEvaluation {
    /// Every predicate and key, as the `KeyEvaluation` says.
    Each(KeyEvaluation),
    /// The validation after a concurrent build (PostgreSQL's
    /// `validate_index`) inserts only the rows the index lacks: it tests the
    /// predicate of each row the build left out again, and forms no key of
    /// a row the build indexed.
    Validation,
}

/// Validates every persistent tuple shape visible on a table, including
/// non-unique named indexes (which uniqueness-only enforcement does not walk),
/// or only the index whose OID is `only`, which an index build forms.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_index_tuple_sizes(
    storage: &Storage,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    only: IndexSizes,
    heap: HeapTuple,
    evaluation: IndexRowEvaluation,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    let mark = arena.mark();
    let result =
        check_index_tuple_sizes_inner(storage, def, values, only, heap, evaluation, txid, arena);
    // SAFETY: parsed definitions and evaluated keys are consumed completely
    // by the size check and never escape this call.
    unsafe { arena.rewind_to(mark) };
    result
}

#[allow(clippy::too_many_arguments)]
fn check_index_tuple_sizes_inner(
    storage: &Storage,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    only: IndexSizes,
    heap: HeapTuple,
    evaluation: IndexRowEvaluation,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    let table_slot = storage
        .find_visible(def.schema.as_str(), def.name.as_str(), txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "index tuple validation cannot resolve table {}.{}",
                def.schema.as_str(),
                def.name.as_str()
            )
        })?;
    // The declared type of column `column`, which sizes a `name` as such.
    let column_oid = |column: u16| -> Result<Option<i32>, SqlError> {
        Ok(Some(
            match storage.declared_column_type(&def.columns()[usize::from(column)], txid)? {
                crate::storage::DeclaredColumnType::Builtin { oid }
                | crate::storage::DeclaredColumnType::UserDefined { oid, .. } => oid,
            },
        ))
    };
    // A key's stored type: btree's `name_ops` keeps a `name` as `cstring`.
    let key_oid = |column: u16| -> Result<Option<i32>, SqlError> {
        Ok(column_oid(column)?.map(|oid| {
            if oid == crate::sql::types::oid::NAME {
                crate::sql::types::oid::CSTRING
            } else {
                oid
            }
        }))
    };
    if matches!(only, IndexSizes::All | IndexSizes::Constraints) {
        let btree_key = |columns: &[u16], name: SqlName| -> Result<(), SqlError> {
            let mut entry = [Datum::Null; crate::storage::MAX_INDEX_COLS];
            let mut hints = [None; crate::storage::MAX_INDEX_COLS];
            for (at, column) in columns.iter().enumerate() {
                entry[at] = values[usize::from(*column)];
                hints[at] = key_oid(*column)?;
            }
            check_btree_item_size(
                storage,
                table_slot,
                def,
                name.as_str(),
                &entry[..columns.len()],
                &hints[..columns.len()],
                heap,
                txid,
                arena,
            )?;
            check_index_tuple_size(columns, values)
        };
        for (column, metadata) in def.columns().iter().enumerate() {
            if metadata.unique {
                let name = def.column_key_name(column).ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "inline unique key has no admitted name"
                    )
                })?;
                btree_key(&[column as u16], name)?;
            }
        }
        for unique in def.uniques() {
            btree_key(unique.columns(), unique.name)?;
        }
    }
    let index_source = storage.table_def(table_slot, txid);
    for index in storage.indexes_for(def.schema.as_str(), def.name.as_str(), txid) {
        if !index.mutable_for(txid).kind.live()
            || match only {
                IndexSizes::All => false,
                IndexSizes::Constraints => true,
                IndexSizes::Index(only) => crate::sql::catalog::explicit_index_oid(&index) != only,
            }
        {
            continue;
        }
        let mut columns = [0u16; crate::storage::MAX_INDEX_COLS];
        let mut include_columns = [0u16; crate::storage::MAX_INDEX_COLS];
        for (target, source) in columns.iter_mut().zip(&index.columns[..index.n_cols]) {
            let name = index_source
                .columns()
                .get(usize::from(*source))
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "index column position {} is outside table width {}",
                        source,
                        index_source.n_columns
                    )
                })?
                .name;
            *target = def.column_index(name.as_str()).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "visible index references removed column {}",
                    name.as_str()
                )
            })? as u16;
        }
        for (target, source) in include_columns
            .iter_mut()
            .zip(&index.include_columns[..index.n_include_cols])
        {
            let name = index_source
                .columns()
                .get(usize::from(*source))
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "included column position {} is outside table width {}",
                        source,
                        index_source.n_columns
                    )
                })?
                .name;
            *target = def.column_index(name.as_str()).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "visible index references removed column {}",
                    name.as_str()
                )
            })? as u16;
        }
        if let Some(source) = index.predicate {
            let predicate = super::expression_bindings::bound_index_expression(
                source.as_str(),
                storage,
                &index,
                crate::storage::ExpressionOwner::IndexPredicate,
                txid,
                arena,
            )?;
            let matches = |evaluation| {
                index_predicate_matches(storage, txid, def, values, predicate, evaluation, arena)
            };
            match evaluation {
                IndexRowEvaluation::Each(evaluation) => {
                    if !matches(evaluation)? {
                        continue;
                    }
                }
                IndexRowEvaluation::Validation => {
                    if !matches(KeyEvaluation::Recomputed)? {
                        matches(KeyEvaluation::Formed)?;
                        continue;
                    }
                }
            }
        }
        let mut expressions = [None; crate::storage::MAX_INDEX_COLS];
        for (position, source) in index.expressions[..index.n_cols].iter().enumerate() {
            if let Some(source) = source {
                expressions[position] = Some(super::expression_bindings::bound_index_expression(
                    source.as_str(),
                    storage,
                    &index,
                    crate::storage::ExpressionOwner::IndexKey(position as u8),
                    txid,
                    arena,
                )?);
            }
        }
        let key = index_key_values(
            storage,
            txid,
            def,
            values,
            &columns[..index.n_cols],
            &expressions[..index.n_cols],
            match evaluation {
                IndexRowEvaluation::Each(evaluation) => evaluation,
                IndexRowEvaluation::Validation => KeyEvaluation::Recomputed,
            },
            arena,
        )?;
        if index.method == crate::sql::ast::IndexAccessMethod::Btree {
            // A btree entry holds its key, then its included columns.
            let width = index.n_cols + index.n_include_cols;
            let mut entry = [Datum::Null; 2 * crate::storage::MAX_INDEX_COLS];
            let mut hints = [None; 2 * crate::storage::MAX_INDEX_COLS];
            for at in 0..index.n_cols {
                entry[at] = key[at];
                if index.expressions[at].is_none() {
                    hints[at] = key_oid(columns[at])?;
                }
            }
            for (at, column) in include_columns[..index.n_include_cols].iter().enumerate() {
                entry[index.n_cols + at] = values[usize::from(*column)];
                hints[index.n_cols + at] = column_oid(*column)?;
            }
            check_btree_item_size(
                storage,
                table_slot,
                def,
                index.name_for(txid).as_str(),
                &entry[..width],
                &hints[..width],
                heap,
                txid,
                arena,
            )?;
        }
        check_index_key_tuple_size(
            &key[..index.n_cols],
            &include_columns[..index.n_include_cols],
            values,
        )?;
    }
    Ok(())
}

/// One unique index's check of a written row.
#[allow(clippy::too_many_arguments)]
fn check_unique_index(
    storage: &Storage,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    self_rowid: Option<u64>,
    txid: u32,
    arena: &Arena,
    index: &crate::storage::IndexDef,
) -> Result<(), SqlError> {
    if !index.mutable_for(txid).immediate {
        // The constraint's own timing controls checks. A detached REINDEX
        // replacement has no check trigger until the atomic link swap.
        return Ok(());
    }
    let name = index.name_for(txid);
    match EvaluatedIndexKey::of(storage, txid, def, index, arena)? {
        Some(key) => enforce_expression_index_uniqueness(
            storage,
            table_index,
            def,
            values,
            self_rowid,
            txid,
            &key,
            name,
            arena,
        ),
        None => enforce_key_uniqueness(
            storage,
            table_index,
            def,
            values,
            self_rowid,
            txid,
            &index.columns[..index.n_cols],
            index.nulls_not_distinct,
            name,
            KeyConflict::Enforce(DuplicateKey::Write),
            arena,
        )
        .map(|_| ()),
    }
}

/// Pre-parsed CHECK predicates for a statement, aligned with `def.checks()`.
pub(crate) type ParsedChecks<'a> =
    [Option<&'a Expr<'a>>; crate::storage::MAX_CHECKS + crate::storage::MAX_EXCLUSIONS];

/// Re-parses every stored CHECK predicate once per statement into the arena.
pub(crate) fn parse_checks<'a>(
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    storage: &Storage,
    txid: u32,
    arena: &'a Arena,
) -> Result<ParsedChecks<'a>, SqlError> {
    let mut out: ParsedChecks<'a> =
        [None; crate::storage::MAX_CHECKS + crate::storage::MAX_EXCLUSIONS];
    for (i, c) in def.checks().iter().enumerate() {
        let source = arena
            .alloc_str(c.expression.as_str())
            .map_err(|_| crate::sql::eval::arena_full())?;
        out[i] = Some(super::expression_bindings::bind_table_expression(
            crate::sql::parser::parse_expr(source, arena)?,
            storage,
            def,
            crate::storage::ExpressionOwner::Check(c.name),
            txid,
            arena,
        )?);
    }
    for (index, exclusion) in def.exclusions().iter().enumerate() {
        out[crate::storage::MAX_CHECKS + index] =
            exclusion_predicate(storage, txid, def, exclusion, arena)?;
    }
    Ok(out)
}

/// A column's DEFAULT source, re-parsed once per statement and indexed by
/// column. Folded constants retain their inline execution cache.
pub(crate) type ParsedDefaults<'a> = [Option<&'a Expr<'a>>; MAX_COLUMNS];

/// Re-parses every stored DEFAULT expression once per statement.
/// Generated columns are excluded — they are computed from the row by
/// [`parse_generated`], not defaulted.
pub(crate) fn parse_defaults<'a>(
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<ParsedDefaults<'a>, SqlError> {
    let mut out: ParsedDefaults<'a> = [None; MAX_COLUMNS];
    let input_sections = def.type_inputs.as_ref().detached_sections(arena)?;
    for (i, c) in def.columns().iter().enumerate() {
        if c.default.is_generated() || c.default.constant().is_some() {
            continue;
        }
        if let Some(text) = c.default.expression() {
            let original = crate::sql::enum_values::checks::default_display(text.as_str(), arena)?;
            let text = super::super::enum_values::checks::resolve_default(
                text.as_str(),
                c.ctype,
                storage,
                txid,
                arena,
            )?;
            let section = crate::storage::StoredInputSection::TableDefault(def.attribute_number(i));
            let inputs = input_sections
                .binary_search_by_key(&section, |(section, _)| *section)
                .ok()
                .map_or(&[][..], |index| input_sections[index].1);
            let inputs = if original == text {
                inputs
            } else {
                crate::sql::type_inputs::rebase(
                    original,
                    text,
                    crate::sql::parser::StoredSqlKind::Expression,
                    inputs,
                    |name| Ok(crate::sql::type_inputs::target_oid(storage, txid, name)),
                    arena,
                )?
            };
            let parsed = crate::sql::parser::parse_expression_with_type_inputs(
                text,
                inputs,
                arena,
                |parser| {
                    crate::sql::type_inputs::validate_restored_candidates(parser, |candidate| {
                        Ok(inputs
                            .iter()
                            .find(|input| {
                                (input.start, input.end, input.kind)
                                    == (candidate.start, candidate.end, candidate.kind)
                            })
                            .map(|input| input.type_oid)
                            .or_else(|| {
                                crate::sql::type_inputs::candidate_target_oid(
                                    storage, txid, candidate,
                                )
                            }))
                    })
                },
            )?;
            out[i] = Some(super::expression_bindings::bind_table_expression(
                parsed,
                storage,
                def,
                crate::storage::ExpressionOwner::Column(c.name),
                txid,
                arena,
            )?);
        }
    }
    Ok(out)
}

/// Re-parses every `GENERATED ALWAYS AS (expr) STORED` expression once per
/// statement (indexed by column); `None` for non-generated columns. Evaluated
/// against the row's other columns after they are filled.
pub(crate) fn parse_generated<'a>(
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    arena: &'a Arena,
    storage: &Storage,
    txid: u32,
) -> Result<ParsedDefaults<'a>, SqlError> {
    let mut out: ParsedDefaults<'a> = [None; MAX_COLUMNS];
    let input_sections = def.type_inputs.as_ref().detached_sections(arena)?;
    for (i, c) in def.columns().iter().enumerate() {
        if c.default.is_generated() {
            let text = c.default.expression().expect("generated column has expr");
            let source = arena
                .alloc_str(text.as_str())
                .map_err(|_| crate::sql::eval::arena_full())?;
            let section = crate::storage::StoredInputSection::TableDefault(def.attribute_number(i));
            let inputs = input_sections
                .binary_search_by_key(&section, |(section, _)| *section)
                .ok()
                .map_or(&[][..], |index| input_sections[index].1);
            let parsed = crate::sql::parser::parse_expression_with_type_inputs(
                source,
                inputs,
                arena,
                |parser| {
                    crate::sql::type_inputs::validate_restored_candidates(parser, |candidate| {
                        Ok(inputs
                            .iter()
                            .find(|input| {
                                (input.start, input.end, input.kind)
                                    == (candidate.start, candidate.end, candidate.kind)
                            })
                            .map(|input| input.type_oid)
                            .or_else(|| {
                                crate::sql::type_inputs::candidate_target_oid(
                                    storage, txid, candidate,
                                )
                            }))
                    })
                },
            )?;
            out[i] = Some(super::expression_bindings::bind_table_expression(
                parsed,
                storage,
                def,
                crate::storage::ExpressionOwner::Column(c.name),
                txid,
                arena,
            )?);
        }
    }
    Ok(out)
}

/// The stored identity and the row excluded from uniqueness checks can differ
/// when an update moves to another partition. Validation publishes no row.
#[derive(Clone, Copy)]
pub(crate) enum ConstraintRow {
    Stored {
        excluded: Option<u64>,
        rowid: u64,
    },
    Validation {
        excluded: Option<u64>,
    },
    Existing {
        excluded: Option<u64>,
        read: ValidationRead,
    },
}

impl ConstraintRow {
    pub(crate) fn insert(row: &NewRowId) -> Self {
        Self::Stored {
            excluded: None,
            rowid: row.get(),
        }
    }

    pub(crate) fn update(rowid: u64) -> Self {
        Self::Stored {
            excluded: Some(rowid),
            rowid,
        }
    }

    fn excluded(self) -> Option<u64> {
        match self {
            Self::Stored { excluded, .. }
            | Self::Validation { excluded }
            | Self::Existing { excluded, .. } => excluded,
        }
    }

    pub(crate) fn stored(self) -> Option<u64> {
        match self {
            Self::Stored { rowid, .. } => Some(rowid),
            Self::Validation { .. } | Self::Existing { .. } => None,
        }
    }

    fn validation_read(self) -> Option<ValidationRead> {
        match self {
            Self::Existing { read, .. } => Some(read),
            Self::Stored { .. } | Self::Validation { .. } => None,
        }
    }
}

/// Enforces constraints using the exact identity that the caller will store,
/// in PostgreSQL's order: the row's own CHECK constraints before its index
/// keys and foreign keys. The row's domains were checked as it was formed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn enforce_row_constraints(
    storage: &Storage,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    schema: &[ColType],
    values: &[Datum],
    row: ConstraintRow,
    txid: u32,
    txn: Option<&mut TxnState>,
    checks: &ParsedChecks,
    arena: &Arena,
    params: &[Datum],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    description: RowDescription,
) -> Result<(), SqlError> {
    enforce_row_checks(
        storage,
        def,
        values,
        txid,
        checks,
        arena,
        params,
        sequences,
        description,
    )?;
    enforce_row_keys(
        storage,
        table_index,
        def,
        schema,
        values,
        row,
        txid,
        txn,
        checks,
        arena,
    )
}

/// The row's CHECK and partition bound constraints, which PostgreSQL's
/// `ExecConstraints` tests before the row is stored.
#[allow(clippy::too_many_arguments)]
pub(crate) fn enforce_row_checks(
    storage: &Storage,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    txid: u32,
    checks: &ParsedChecks,
    arena: &Arena,
    params: &[Datum],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    description: RowDescription,
) -> Result<(), SqlError> {
    check_detached_partition_bound(def, values)?;
    check_row_checks(
        storage,
        def,
        checks,
        values,
        txid,
        arena,
        params,
        sequences,
        description,
    )
}

/// The row's unique, exclusion and foreign key constraints, which PostgreSQL
/// tests while and after it stores the row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn enforce_row_keys(
    storage: &Storage,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    schema: &[ColType],
    values: &[Datum],
    row: ConstraintRow,
    txid: u32,
    mut txn: Option<&mut TxnState>,
    checks: &ParsedChecks,
    arena: &Arena,
) -> Result<(), SqlError> {
    // A stored row validated against a changed definition keeps the keys
    // its indexes hold: PostgreSQL's validation scan computes none.
    let existing = matches!(row, ConstraintRow::Existing { .. });
    if !existing {
        check_index_tuple_sizes(
            storage,
            def,
            values,
            IndexSizes::Constraints,
            HeapTuple::New,
            IndexRowEvaluation::Each(KeyEvaluation::Formed),
            txid,
            arena,
        )?;
    }
    let mut order = IndexKeyOrder {
        after: None,
        done: existing,
    };
    let constraint_table = storage
        .find_visible(def.schema.as_str(), def.name.as_str(), txid)
        .unwrap_or(table_index);
    if def.partition.is_partitioned() {
        for candidate in 0..storage.table_count() {
            if !storage.table_slot_visible_to(candidate, txid)
                || storage
                    .table_def(candidate, txid)
                    .partition
                    .is_partitioned()
                || (candidate != constraint_table
                    && !storage.partition_descends_from(candidate, constraint_table, txid))
            {
                continue;
            }
            check_row_keys(
                storage,
                candidate,
                constraint_table,
                def,
                schema,
                values,
                row,
                txid,
                txn.as_deref_mut(),
                checks,
                &mut order,
                arena,
            )?;
        }
    } else {
        check_row_keys(
            storage,
            table_index,
            constraint_table,
            def,
            schema,
            values,
            row,
            txid,
            txn.as_deref_mut(),
            checks,
            &mut order,
            arena,
        )?;
    }
    order.through(storage, def, values, None, txid, arena)?;
    check_or_defer_fk_child(
        storage,
        table_index,
        constraint_table,
        def,
        values,
        row,
        txid,
        txn,
        arena,
    )?;
    Ok(())
}

/// Validates a rewritten row's content as `ATRewriteTable` does: its NOT
/// NULL constraints in column order, then the CHECK constraints of `def` in
/// its order. The row's new values checked their domains as they were
/// computed; its keys and foreign keys are checked once every row is
/// rewritten.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_row_content(
    storage: &Storage,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    checks: &ParsedChecks,
    arena: &Arena,
    params: &[Datum],
    txid: u32,
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    description: RowDescription,
) -> Result<(), SqlError> {
    check_not_null(storage, txid, def, values, description)?;
    check_detached_partition_bound(def, values)?;
    check_row_checks(
        storage,
        def,
        checks,
        values,
        txid,
        arena,
        params,
        sequences,
        description,
    )
}

/// Checks one stored or rewritten row against the foreign key `fk` of
/// `def`, as `validateForeignKeyConstraint` checks each row of the table.
pub(crate) fn check_row_foreign_key(
    storage: &Storage,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    fk: &crate::storage::ForeignKey,
    values: &[Datum],
    txid: u32,
    read: ValidationRead,
    arena: &Arena,
) -> Result<(), SqlError> {
    if fk
        .columns()
        .iter()
        .any(|&column| values[column as usize].is_null())
    {
        return Ok(());
    }
    check_fk_child_one_at(
        storage,
        def,
        fk,
        values,
        txid,
        ParentRead::Validation(read),
        arena,
    )
}

/// The partition constraint of a row written to `leaf`, whose definition
/// is `def`, as `ExecPartitionCheck` tests it: PostgreSQL names the
/// partition the row is written to, whichever bound rejects it.
pub(crate) fn check_partition_constraint(
    storage: &Storage,
    leaf: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    txid: u32,
    description: RowDescription,
) -> Result<(), SqlError> {
    if storage.partition_constraint_accepts(leaf, def, values, txid)? {
        return Ok(());
    }
    let detail = failing_row_detail(storage, txid, description, def.columns(), values)?;
    crate::sql::eval::stash_object_diagnostic(
        detail.as_ref().map(DetailText::as_str),
        crate::sql::eval::ErrorObjects::table(def.schema.as_str(), def.name.as_str()),
    );
    Err(sql_err!(
        crate::sql::eval::sqlstate::CHECK_VIOLATION,
        "new row for relation \"{}\" violates partition constraint",
        def.name.as_str()
    ))
}

fn check_detached_partition_bound(
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
) -> Result<(), SqlError> {
    if let Some(detached) = def.partition.detached_bound
        && !crate::storage::partition_bound_matches(
            detached.scheme.strategy,
            detached.scheme.keys,
            detached.scheme.n_keys,
            detached.bound,
            values,
        )?
    {
        return Err(sql_err!(
            crate::sql::eval::sqlstate::CHECK_VIOLATION,
            "new row for relation \"{}\" violates partition constraint",
            def.name.as_str()
        ));
    }
    Ok(())
}

/// Evaluates each CHECK predicate against the candidate row. A predicate that
/// is FALSE raises 23514; NULL and TRUE both pass, per SQL three-valued logic.
#[expect(
    clippy::too_many_arguments,
    reason = "row checks preserve row and statement sequence contexts"
)]
fn check_row_checks(
    storage: &Storage,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    checks: &ParsedChecks,
    values: &[Datum],
    txid: u32,
    arena: &Arena,
    params: &[Datum],
    sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    description: RowDescription,
) -> Result<(), SqlError> {
    let context = RowCtx {
        table_oid: None,
        def: crate::storage::RelationDefinition::from_definition(def),
        values,
        alias: None,
    };
    let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        catalog: Some(&catalog),
        sequences,
        ..crate::sql::eval::NO_HOOKS
    };
    // A written row's checks run in name order, as PostgreSQL's relation
    // cache sorts them (`checkcmp`); ALTER TABLE tests stored rows against
    // the checks in the order it added or rebuilt them.
    let constraints = def.checks();
    let mut order = [0usize; crate::storage::MAX_CHECKS];
    let order = &mut order[..constraints.len()];
    for (position, slot) in order.iter_mut().enumerate() {
        *slot = position;
    }
    if description != RowDescription::Existing {
        for unsorted in 1..order.len() {
            let mut position = unsorted;
            while position > 0
                && constraints[order[position - 1]].name.as_str()
                    > constraints[order[position]].name.as_str()
            {
                order.swap(position - 1, position);
                position -= 1;
            }
        }
    }
    for &i in order.iter() {
        let c = &constraints[i];
        if !c.validation.enforced() {
            continue;
        }
        let Some(expression) = checks[i] else {
            continue;
        };
        if matches!(
            eval_full(expression, arena, params, &context, &hooks)?,
            Datum::Bool(false)
        ) {
            if description == RowDescription::Existing {
                crate::sql::eval::stash_object_diagnostic(
                    None,
                    crate::sql::eval::ErrorObjects::table_constraint(
                        def.schema.as_str(),
                        def.name.as_str(),
                        c.name.as_str(),
                    ),
                );
                return Err(sql_err!(
                    crate::sql::eval::sqlstate::CHECK_VIOLATION,
                    "check constraint \"{}\" of relation \"{}\" is violated by some row",
                    c.name.as_str(),
                    def.name.as_str()
                ));
            }
            let detail = failing_row_detail(
                storage,
                txid,
                description,
                def.columns(),
                &values[..def.columns().len()],
            )?;
            crate::sql::eval::stash_object_diagnostic(
                detail.as_ref().map(DetailText::as_str),
                crate::sql::eval::ErrorObjects::table_constraint(
                    def.schema.as_str(),
                    def.name.as_str(),
                    c.name.as_str(),
                ),
            );
            return Err(sql_err!(
                crate::sql::eval::sqlstate::CHECK_VIOLATION,
                "new row for relation \"{}\" violates check constraint \"{}\"",
                def.name.as_str(),
                c.name.as_str()
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn enforce_exclusion_constraint<'a>(
    storage: &Storage,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    _schema: &[ColType],
    values: &[Datum<'a>],
    self_rowid: Option<u64>,
    txid: u32,
    exclusion: &crate::storage::ExclusionConstraint,
    predicate: Option<&Expr>,
    arena: &'a Arena,
    read: Option<ValidationRead>,
    conflict: KeyConflict,
) -> Result<ControlFlow<()>, SqlError> {
    let mark = arena.mark();
    let result = enforce_exclusion_constraint_in(
        storage,
        table_index,
        def,
        values,
        self_rowid,
        txid,
        exclusion,
        predicate,
        arena,
        read,
        conflict,
    );
    // SAFETY: the parsed elements and every evaluated key are consumed by the
    // scan; only an owned error with its stashed diagnostic escapes.
    unsafe { arena.rewind_to(mark) };
    result
}

#[allow(clippy::too_many_arguments)]
fn enforce_exclusion_constraint_in<'a>(
    storage: &Storage,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum<'a>],
    self_rowid: Option<u64>,
    txid: u32,
    exclusion: &crate::storage::ExclusionConstraint,
    predicate: Option<&Expr>,
    arena: &'a Arena,
    read: Option<ValidationRead>,
    conflict: KeyConflict,
) -> Result<ControlFlow<()>, SqlError> {
    if !matches!(conflict, KeyConflict::Enforce(DuplicateKey::IndexBuild)) {
        // As for unique keys, the check and the row's publication are one
        // step for other writers of this table.
        storage.claim_table_keys(table_index)?;
    }
    if let Some(predicate) = predicate
        && !exclusion_predicate_holds(
            storage,
            txid,
            def,
            predicate,
            values,
            KeyEvaluation::Formed,
            arena,
        )?
    {
        return Ok(ControlFlow::Continue(()));
    }
    let scan = ExclusionScan::new(exclusion, storage, txid, def, arena)?;
    let keys = scan.keys(storage, txid, def, values, KeyEvaluation::Formed, arena)?;
    let Some(hash) = scan.entry_hash(storage, txid, &keys)? else {
        return Ok(ControlFlow::Continue(()));
    };
    for_each_exclusion_conflict(
        storage,
        table_index,
        def,
        &scan,
        &keys,
        hash,
        predicate,
        self_rowid,
        txid,
        arena,
        read,
        &mut |holder, other_keys| {
            let KeyConflict::Enforce(duplicate) = conflict else {
                return Ok(ControlFlow::Break(()));
            };
            if duplicate == DuplicateKey::Write
                && let Some(pending) = holder.pending.filter(|pending| pending.txid != txid)
            {
                storage.wait_for_transaction(txid, pending.txid)?;
                return Err(sql_err!(
                    sqlstate::INTERNAL_LOCK_WAIT,
                    "statement is waiting for a concurrent exclusion-key writer"
                ));
            }
            scan.stash_conflict(
                duplicate,
                storage,
                txid,
                table_index,
                def,
                &keys,
                other_keys,
                arena,
            )?;
            Err(exclusion_violation(duplicate, exclusion.name))
        },
    )
}

/// Receives a conflicting row and its exclusion elements.
pub(crate) type ExclusionConflictVisit<'v> =
    dyn FnMut(&KeyHolder<'_>, &ExclusionKeys<'_>) -> Result<ControlFlow<()>, SqlError> + 'v;

/// Visits each row other than `self_rowid` that conflicts under `scan`
/// with `keys`, a written row's elements hashing to `hash`, until `found`
/// breaks; `found` also receives the row's elements. Rows sharing the
/// equality elements are found by their hash. Committed candidates come from
/// a value binding on those columns or a table walk. Pending candidates come
/// from the pending key index. Writes also check other transactions' pending
/// keys. Validation uses its supplied read and checks its own pending keys.
/// The elements of a row `found` breaks at stay in the arena.
#[allow(clippy::too_many_arguments)]
pub(crate) fn for_each_exclusion_conflict<'a>(
    storage: &Storage,
    table_index: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    scan: &ExclusionScan<'_, 'a>,
    keys: &ExclusionKeys<'a>,
    hash: u64,
    predicate: Option<&Expr>,
    self_rowid: Option<u64>,
    txid: u32,
    arena: &'a Arena,
    read: Option<ValidationRead>,
    found: &mut ExclusionConflictVisit<'_>,
) -> Result<ControlFlow<()>, SqlError> {
    let decoder =
        crate::storage::RelationRowDecoder::new(def, &storage.table_def(table_index, txid))?;
    let mut visit = |rowid: u64,
                     pending: Option<crate::storage::PendingChange>,
                     home: crate::storage::VisibleRowHome| {
        if self_rowid == Some(rowid) {
            return Ok(ControlFlow::Continue(()));
        }
        let snapshot = home.snapshot();
        storage.with_row_bytes(table_index, rowid, home, |bytes| {
            count_key_candidate();
            let mut other = [Datum::Null; MAX_COLUMNS];
            decoder.decode(bytes, &mut other)?;
            let other = &other[..def.n_columns];
            let row_mark = arena.mark();
            let flow = (|| {
                if let Some(predicate) = predicate
                    && !exclusion_predicate_holds(
                        storage,
                        txid,
                        def,
                        predicate,
                        other,
                        KeyEvaluation::Recomputed,
                        arena,
                    )?
                {
                    return Ok(ControlFlow::Continue(()));
                }
                let other_keys =
                    scan.keys(storage, txid, def, other, KeyEvaluation::Recomputed, arena)?;
                if !scan.conflicts(storage, txid, keys, &other_keys, arena)? {
                    return Ok(ControlFlow::Continue(()));
                }
                // PostgreSQL forms the key of each row its index scan finds
                // conflicting (`check_exclusion_or_unique_constraint`).
                scan.keys(storage, txid, def, other, KeyEvaluation::Formed, arena)?;
                found(
                    &KeyHolder {
                        rowid,
                        pending,
                        snapshot,
                        bytes,
                    },
                    &other_keys,
                )
            })();
            if !matches!(flow, Ok(ControlFlow::Break(()))) {
                // SAFETY: the other row's elements and description were
                // consumed above; only an owned error escapes.
                unsafe { arena.rewind_to(row_mark) };
            }
            flow
        })
    };
    let mut committed = |rowid, state: crate::storage::RowRead<'_>| {
        let pending = state.pending_last();
        if self_rowid == Some(rowid) || pending.is_some_and(|change| change.txid == txid) {
            return Ok(ControlFlow::Continue(()));
        }
        let home = match read {
            Some(read) => read.visible_row_home(storage, table_index, rowid, state, txid)?,
            None => storage.uniqueness_row_home(table_index, rowid, state, txid)?,
        };
        let Some(home) = home else {
            return Ok(ControlFlow::Continue(()));
        };
        visit(rowid, pending, home)
    };
    // A binding holds the committed table shape.
    let binding = if storage.has_pending_table_def(table_index, txid) {
        None
    } else {
        match scan.exclusion.binding_columns(def.columns()) {
            Some((columns, n)) => {
                let physical = super::remap_columns(
                    &storage.table_def(table_index, txid),
                    def,
                    &columns[..n],
                )?;
                storage.value_binding_for_columns(table_index, &physical[..n])
            }
            None => scan.exclusion.index_identity.and_then(|identity| {
                storage.value_binding_for_source(
                    table_index,
                    crate::storage::BindingSource::Exclusion(identity),
                )
            }),
        }
    };
    let mut flow = ControlFlow::Continue(());
    let served = match binding {
        Some(binding) => for_each_binding_candidate(
            storage,
            table_index,
            binding,
            hash,
            arena,
            &mut |_| Ok(true),
            &mut |rowid, _| {
                if let Some(state) = storage.row_state(table_index, rowid)? {
                    flow = committed(rowid, state)?;
                }
                Ok(flow)
            },
        )?,
        None => false,
    };
    if !served {
        count_key_table_walk();
        read.unwrap_or_else(|| storage.validation_read())
            .for_each_row_state(storage, table_index, &mut |rowid, state| {
                flow = committed(rowid, state)?;
                Ok(flow)
            })?;
    }
    if flow.is_break() {
        return Ok(flow);
    }
    let signature = crate::storage::PendingKeySignature::evaluated(
        table_index,
        crate::storage::EvaluatedKey::Exclusion(scan.exclusion.name),
    );
    storage.for_each_pending_key_change(&signature, txid, hash, &mut |rowid, pending, image| {
        if let Some(home) = image
            && (read.is_none() || pending.txid == txid)
        {
            flow = visit(rowid, Some(pending), home)?;
        }
        Ok(flow)
    })?;
    Ok(flow)
}

#[allow(clippy::too_many_arguments)]
/// A written row's foreign keys are checked as AFTER ROW events at the end
/// of its statement (or at commit when deferred), in the trigger-name order
/// of PostgreSQL's `RI_ConstraintTrigger_c_<oid>` triggers. Rows that are not
/// written (validation) are checked at once.
#[expect(
    clippy::too_many_arguments,
    reason = "a row's foreign key checks need its storage and constraint identities"
)]
fn check_or_defer_fk_child(
    storage: &Storage,
    table_index: usize,
    constraint_table: usize,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    values: &[Datum],
    row: ConstraintRow,
    txid: u32,
    mut txn: Option<&mut TxnState>,
    arena: &Arena,
) -> Result<(), SqlError> {
    // A written row's checks are RI triggers; validating existing rows is not.
    let role = match row.validation_read() {
        Some(_) => None,
        None => Some(crate::sql::guc::active_session_replication_role()?),
    };
    let check_trigger = if row.excluded().is_some() {
        crate::storage::ForeignKeyTrigger::CheckUpdate
    } else {
        crate::storage::ForeignKeyTrigger::CheckInsert
    };
    for fk in def.fkeys() {
        if !fk.validation.enforced()
            || role.is_some_and(|role| !fk.trigger_enabled(check_trigger).fires_in(role))
            || fk
                .columns()
                .iter()
                .any(|&column| values[column as usize].is_null())
        {
            continue;
        }
        if let Some(rowid) = row.stored()
            && let Some(transaction) = txn.as_deref_mut()
        {
            let identity = transaction.constraint_identity(constraint_table as u32, fk.name);
            let (trigger, event) = if row.excluded().is_some() {
                (
                    crate::storage::ForeignKeyTrigger::CheckUpdate,
                    crate::sql::ast::TriggerEvents::UPDATE,
                )
            } else {
                (
                    crate::storage::ForeignKeyTrigger::CheckInsert,
                    crate::sql::ast::TriggerEvents::INSERT,
                )
            };
            transaction.pend_key_check_event(
                table_index as u16,
                foreign_key_trigger_name(fk, trigger)?,
                identity,
                crate::sql::txn::KeyCheck::Referencing,
                constraint_table as u16,
                event,
                rowid,
                transaction.command_id(),
                None,
            )?;
            continue;
        }
        if let Some(read) = row.validation_read() {
            check_fk_child_one_at(
                storage,
                def,
                fk,
                values,
                txid,
                ParentRead::Validation(read),
                arena,
            )?;
            continue;
        }
        let transaction = txn.as_deref_mut().ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a written row's foreign key check has no transaction"
            )
        })?;
        // PostgreSQL's check query keeps the snapshot it started with while
        // it waits for the parent row's lock; the statement's next attempt
        // runs the waiting check again under that snapshot.
        let check = crate::sql::txn::ParentCheck::Row(
            transaction.constraint_identity(constraint_table as u32, fk.name),
        );
        let current = transaction
            .take_awaited_parent_read(check)
            .unwrap_or_else(|| storage.validation_read());
        let read = ParentRead::Write {
            isolation: transaction.isolation,
            current,
        };
        if let Err(error) = check_fk_child_one_at(storage, def, fk, values, txid, read, arena) {
            if error.sqlstate == sqlstate::INTERNAL_LOCK_WAIT {
                transaction.await_parent_read(check, current);
            }
            return Err(error);
        }
    }
    Ok(())
}

/// How a referencing row's check reads its parent row.
#[derive(Clone, Copy)]
enum ParentRead {
    /// Validation while a relation lock keeps writers out: the latest
    /// committed rows, without row locks.
    Validation(ValidationRead),
    /// A written row. Like PostgreSQL's referential check query, it locks the
    /// parent `FOR KEY SHARE`, so a concurrent delete or key change and the
    /// referencing transaction wait for each other. Read committed reads the
    /// latest committed parent; repeatable read and serializable read their
    /// snapshot and fail with `40001` when the parent was deleted or its key
    /// changed after it. `current` is the latest committed state the check
    /// reads under read committed and for a partitioned parent.
    Write {
        isolation: crate::sql::ast::TransactionIsolation,
        current: ValidationRead,
    },
}

fn check_fk_child_one_at(
    storage: &Storage,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    fk: &crate::storage::ForeignKey,
    values: &[Datum],
    txid: u32,
    read: ParentRead,
    arena: &Arena,
) -> Result<(), SqlError> {
    let Some(parent_index) =
        storage.find_visible(fk.parent_schema.as_str(), fk.parent.as_str(), txid)
    else {
        return Err(missing_parent_key(storage, txid, def, fk, values));
    };
    let parent_definition = storage.table_def(parent_index, txid).clone();
    // The check query converts the referencing values to the parent's key
    // types, then looks the key up.
    let lookup = || {
        let mut key = [Datum::Null; crate::storage::MAX_INDEX_COLS];
        let mut key_types = [ColType::Bool; crate::storage::MAX_INDEX_COLS];
        for (position, (&child_column, &parent_column)) in
            fk.columns().iter().zip(fk.parent_cols()).enumerate()
        {
            let referencing = def.columns()[usize::from(child_column)].ctype;
            let referenced = parent_definition.columns()[usize::from(parent_column)].ctype;
            let equality =
                super::foreign_key_equality::stored_key_equality(referencing, referenced)?;
            key[position] = super::foreign_key_equality::comparison_value(
                equality,
                values[usize::from(child_column)],
                arena,
            )?;
            key_types[position] = match equality {
                super::foreign_key_equality::KeyEquality::Direct => referencing,
                super::foreign_key_equality::KeyEquality::Cast(target) => target,
            };
        }
        let n_key = fk.parent_cols().len();
        parent_has_key(
            storage,
            parent_index,
            fk.parent_cols(),
            &key[..n_key],
            &key_types[..n_key],
            txid,
            read,
            arena,
        )
    };
    match lookup() {
        Ok(true) => Ok(()),
        Ok(false) => Err(missing_parent_key(storage, txid, def, fk, values)),
        Err(error) if error.sqlstate.internal_control().is_some() => Err(error),
        // An error inside the lookup names PostgreSQL's check query.
        Err(error) => {
            let query = check_query(storage, txid, def, fk, &parent_definition, arena)?;
            let frame = crate::sql::error_context::QueryFrame::new(
                query,
                crate::sql::error_context::QueryMode::Statement,
                false,
            );
            crate::sql::error_context::within(&frame, || Err(error))
        }
    }
}

/// PostgreSQL's `RI_FKey_check` query for `fk` (`ri_triggers.c`).
fn check_query<'a>(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    fk: &crate::storage::ForeignKey,
    parent: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    arena: &'a Arena,
) -> Result<&'a str, SqlError> {
    use core::fmt::Write;
    let mut text = crate::util::StackStr::<REFERENTIAL_QUERY_BYTES>::new();
    let declared_type = |column: &crate::storage::ColumnMeta| {
        storage
            .routine_type_oid(column.ctype, column.user_type, txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "foreign key column type has no OID"
                )
            })
    };
    let only = if parent.partition.is_partitioned() {
        ""
    } else {
        "ONLY "
    };
    let _ = write!(text, "SELECT 1 FROM {only}");
    let _ = write_quoted(&mut text, parent.schema.as_str());
    let _ = text.write_char('.');
    let _ = write_quoted(&mut text, parent.name.as_str());
    let _ = text.write_str(" x");
    for (key, (&child_column, &parent_column)) in
        fk.columns().iter().zip(fk.parent_cols()).enumerate()
    {
        let child_column = &def.columns()[usize::from(child_column)];
        let parent_column = &parent.columns()[usize::from(parent_column)];
        let (left, right) = super::foreign_key_equality::operator_inputs(
            super::foreign_key_equality::key_operators(child_column.ctype, parent_column.ctype)[0],
        )
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "foreign key equality operator is not catalogued"
            )
        })?;
        let _ = text.write_str(if key == 0 { " WHERE " } else { " AND " });
        let _ = write_quoted(&mut text, parent_column.name.as_str());
        let _ = write_cast(&mut text, declared_type(parent_column)?, left, false);
        let _ = write!(text, " OPERATOR(pg_catalog.=) ${}", key + 1);
        let _ = write_cast(&mut text, declared_type(child_column)?, right, false);
    }
    let _ = text.write_str(" FOR KEY SHARE OF x");
    if text.is_truncated() {
        return Err(referential_query_full());
    }
    arena
        .alloc_str(text.as_str())
        .map_err(|_| crate::sql::eval::arena_full())
}

/// PostgreSQL's `quoteOneName`: always quoted, embedded quotes doubled.
fn write_quoted(out: &mut dyn core::fmt::Write, name: &str) -> core::fmt::Result {
    out.write_char('"')?;
    for character in name.chars() {
        if character == '"' {
            out.write_char('"')?;
        }
        out.write_char(character)?;
    }
    out.write_char('"')
}

/// 23503 for a referencing row whose key `values` has no parent row.
fn missing_parent_key(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    fk: &crate::storage::ForeignKey,
    values: &[Datum],
) -> SqlError {
    let visible = storage
        .find_visible(def.schema.as_str(), def.name.as_str(), txid)
        .is_some_and(|table| {
            key_values_visible(
                storage,
                table,
                txid,
                &mut fk.columns().iter().map(|column| Some(*column)),
            )
        });
    let detail = if visible {
        key_detail(
            &mut fk
                .columns()
                .iter()
                .map(|column| def.columns()[*column as usize].name.as_str()),
            &mut fk.columns().iter().map(|column| values[*column as usize]),
            format_args!(" is not present in table \"{}\".", fk.parent.as_str()),
        )
    } else {
        crate::sql::error_text::ErrorText::format(format_args!(
            "Key is not present in table \"{}\".",
            fk.parent.as_str()
        ))
        .map_err(crate::sql::error_text::TextExhausted::error)
    };
    let detail = match detail {
        Ok(detail) => detail,
        Err(error) => return error,
    };
    crate::sql::eval::stash_object_diagnostic(
        Some(detail.as_str()),
        crate::sql::eval::ErrorObjects::table_constraint(
            def.schema.as_str(),
            def.name.as_str(),
            fk.name.as_str(),
        ),
    );
    sql_err!(
        sqlstate::FOREIGN_KEY_VIOLATION,
        "insert or update on table \"{}\" violates foreign key constraint \"{}\"",
        def.name.as_str(),
        fk.name.as_str()
    )
}

/// The name of the trigger PostgreSQL creates for the deferrable unique or
/// exclusion key `name`, which orders the key's recheck among the row's AFTER
/// triggers: its `pg_trigger` name.
fn key_recheck_trigger_name<Definition0: crate::storage::DefinitionBacking>(
    def: &crate::storage::TableDefinition<Definition0>,
    name: SqlName,
) -> Result<SqlName, SqlError> {
    let identity = def
        .uniques()
        .iter()
        .find(|key| key.name == name)
        .map(|key| key.identity)
        .or_else(|| {
            def.exclusions()
                .iter()
                .find(|constraint| constraint.name == name)
                .map(|constraint| constraint.identity)
        })
        .flatten();
    let trigger = def
        .deferrable_key_triggers()
        .find(|trigger| Some(trigger.constraint) == identity)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "deferrable key \"{}\" has no recheck trigger",
                name.as_str()
            )
        })?;
    SqlName::parse(trigger.name().as_str())
}

/// The key `foreign_key` of `table` is attached to at the top of its
/// partition tree, or the key itself.
fn attached_root(
    storage: &Storage,
    txid: u32,
    mut table: usize,
    mut foreign_key: crate::storage::ForeignKey,
) -> Result<crate::storage::ForeignKey, SqlError> {
    while let Some(link) = foreign_key.inherited_from {
        let parent = storage
            .table_def(table, txid)
            .partition
            .attachment
            .map(|attachment| usize::from(attachment.parent))
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "attached foreign key's table is not a partition"
                )
            })?;
        foreign_key = storage
            .table_def(parent, txid)
            .fkeys()
            .iter()
            .find(|key| key.identity == Some(link))
            .copied()
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "attached foreign key's parent key is absent"
                )
            })?;
        table = parent;
    }
    Ok(foreign_key)
}

/// The name of a foreign key's RI trigger, which orders its queued check
/// among the row's AFTER triggers.
pub(super) fn foreign_key_trigger_name(
    foreign_key: &crate::storage::ForeignKey,
    trigger: crate::storage::ForeignKeyTrigger,
) -> Result<SqlName, SqlError> {
    let side = match trigger {
        crate::storage::ForeignKeyTrigger::ActionDelete
        | crate::storage::ForeignKeyTrigger::ActionUpdate => 'a',
        crate::storage::ForeignKeyTrigger::CheckInsert
        | crate::storage::ForeignKeyTrigger::CheckUpdate => 'c',
    };
    SqlName::parse(
        crate::stack_format!(
            64,
            "RI_ConstraintTrigger_{}_{}",
            side,
            foreign_key.trigger_oid(trigger).ok_or_else(|| sql_err!(
                sqlstate::INTERNAL_ERROR,
                "foreign key attached to its partition parent's has no action trigger"
            ))?
        )
        .as_str(),
    )
}

/// When a queued foreign key check fires: `None` once its constraint is gone.
/// A `RESTRICT` check and the rewriting actions are never deferred, as
/// PostgreSQL creates their triggers not deferrable.
pub(crate) fn key_check_event_mode(
    storage: &Storage,
    txn: &TxnState,
    identity: crate::sql::txn::ConstraintIdentity,
    check: crate::sql::txn::KeyCheck,
) -> Option<crate::sql::ast::ConstraintMode> {
    if !txn.constraint_identity_is_current(identity) {
        return None;
    }
    let timing = constraint_timing(storage, txn.current_constraint_identity(identity), txn.txid)?;
    if !check.deferrable() {
        return Some(crate::sql::ast::ConstraintMode::Immediate);
    }
    Some(txn.constraint_mode(identity, timing))
}

/// Runs the queued foreign key event `index`: a referential action or a
/// check (see [`fire_key_check_event`]). `action` keeps a referential
/// action's progress across a wait.
pub(super) fn fire_queued_key_check_event(
    context: &mut super::TriggerExecContext<'_, '_, '_>,
    index: u64,
    action: &mut ReferentialActionProgress,
) -> Result<(), SqlError> {
    let (event, _, _) = context.txn.trigger_event(index)?;
    match event.kind {
        crate::sql::txn::DeferredTriggerKind::KeyCheck {
            check: crate::sql::txn::KeyCheck::Action(_),
            ..
        } => fire_foreign_key_action(context, index, action),
        _ => fire_key_check_event(
            context.host.storage(),
            context.txn,
            index,
            context.arena,
            None,
        ),
    }
}

/// Keeps the validation position and selected files while this check's
/// input is cold. No row bytes or expression values escape the attempt.
pub(super) fn fire_commit_foreign_key_check(
    storage: &Storage,
    txn: &mut TxnState,
    index: u64,
    arena: &Arena,
    progress: &mut crate::sql::txn::CommitConstraintProgress,
) -> Result<(), SqlError> {
    if progress.snapshot.is_none() {
        let command = storage.commit_snapshot();
        let lease = storage.retain_statement_snapshot(txn.txid, |latest| command.min(latest))?;
        progress.snapshot = Some(crate::sql::txn::CommitConstraintSnapshot {
            command: lease,
            validation: storage.validation_read(),
        });
    }
    let snapshot = progress
        .snapshot
        .as_ref()
        .expect("commit validation snapshot");
    let mark = arena.mark();
    let result = {
        let _files = snapshot.command.enter_files(storage)?;
        let _snapshot =
            storage.cursor_snapshot(crate::storage::SNAPSHOT_ALL, snapshot.command.snapshot());
        fire_key_check_event(storage, txn, index, arena, Some(snapshot.validation))
    };
    // SAFETY: queue marks, locks and the snapshot own their state. The
    // check returns only an owned error or unit.
    unsafe { arena.rewind_to(mark) };
    if result.is_ok() {
        progress.snapshot = None;
    }
    result
}

/// Runs the queued foreign key check `index` and marks it fired. A check
/// that waits for a row lock runs again under the snapshot it started with.
fn fire_key_check_event(
    storage: &Storage,
    txn: &mut TxnState,
    index: u64,
    arena: &Arena,
    retained_read: Option<ValidationRead>,
) -> Result<(), SqlError> {
    let (event, _, fired) = txn.trigger_event(index)?;
    if fired {
        return Ok(());
    }
    let crate::sql::txn::DeferredTriggerKind::KeyCheck {
        identity,
        check,
        effective_table,
        rowid,
        written,
        ..
    } = event.kind
    else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "queued event is not a foreign key check"
        ));
    };
    if !txn.constraint_identity_is_current(identity) {
        return txn.fire_trigger_event(index);
    }
    let current = txn.current_constraint_identity(identity);
    let parent_check = crate::sql::txn::ParentCheck::Queued {
        index,
        constraint: current,
    };
    let awaited_read = txn.take_awaited_parent_read(parent_check);
    let read = retained_read
        .or(awaited_read)
        .unwrap_or_else(|| storage.validation_read());
    // A data-modifying `WITH` reads below its own command; its checks do not.
    let _own_changes = storage.own_changes_snapshot();
    let result = match check {
        crate::sql::txn::KeyCheck::Referencing | crate::sql::txn::KeyCheck::Unique => {
            validate_constraint_obligation(
                storage,
                current,
                rowid,
                // PostgreSQL's recheck of a unique or exclusion key skips a
                // row version a later write replaced (`unique_key_recheck`):
                // that write checked its own key.
                (check == crate::sql::txn::KeyCheck::Unique).then_some(written),
                txn.txid,
                txn.isolation,
                read,
                arena,
            )
            .map(|_| ())
        }
        crate::sql::txn::KeyCheck::Action(_) => Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a referential action was run as a check"
        )),
        crate::sql::txn::KeyCheck::Referenced { restrict } => {
            let old = event
                .old
                .map(|tuple| txn.trigger_event_tuple(tuple, arena))
                .transpose()?
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "a referenced-key check lost its old key"
                    )
                })?;
            check_referenced_key(
                storage,
                txn,
                current,
                restrict,
                usize::from(effective_table),
                old,
                read,
                arena,
            )
        }
    };
    if let Err(error) = result {
        if error.sqlstate == sqlstate::INTERNAL_LOCK_WAIT {
            txn.await_parent_read(parent_check, read);
        }
        return Err(error);
    }
    txn.fire_trigger_event(index)
}

/// Validates the current image of the row that created a deferred obligation.
/// A deleted row has discharged its obligation. This row scope is essential
/// for NOT VALID constraints, whose pre-existing rows are not retroactively
/// subject to ordinary DML enforcement.
#[expect(
    clippy::too_many_arguments,
    reason = "an obligation check names its row version, transaction and read"
)]
pub(crate) fn validate_constraint_obligation(
    storage: &Storage,
    constraint: crate::sql::txn::ConstraintIdentity,
    rowid: u64,
    written: Option<u32>,
    txid: u32,
    isolation: crate::sql::ast::TransactionIsolation,
    current: ValidationRead,
    arena: &Arena,
) -> Result<Option<crate::storage::ConstraintTiming>, SqlError> {
    let crate::sql::txn::ConstraintIdentity::Table { table, name, .. } = constraint else {
        return Ok(None);
    };
    let table_index = table as usize;
    if table_index >= storage.table_count() || !storage.table_slot_visible_to(table_index, txid) {
        return Ok(None);
    }
    let definition = storage.table_def(table_index, txid).clone();
    let mut schema = [ColType::Bool; MAX_COLUMNS];
    definition.schema(&mut schema);
    let schema = &schema[..definition.n_columns];
    let key = definition
        .uniques()
        .iter()
        .find(|key| key.name == name)
        .copied();
    let foreign_key = definition
        .fkeys()
        .iter()
        .find(|foreign_key| foreign_key.name == name)
        .copied();
    let exclusion = definition
        .exclusions()
        .iter()
        .find(|exclusion| exclusion.name == name)
        .copied();
    let timing = key
        .map(|key| key.timing)
        .or_else(|| foreign_key.map(|foreign_key| foreign_key.timing))
        .or_else(|| exclusion.map(|exclusion| exclusion.timing));
    let Some(timing) = timing else {
        return Ok(None);
    };
    let predicate = match &exclusion {
        Some(exclusion) => exclusion_predicate(storage, txid, &definition, exclusion, arena)?,
        None => None,
    };
    constraint_row_tables(storage, table_index, txid, |row_table| {
        let Some(state) = storage.row_state(row_table, rowid)? else {
            return Ok(());
        };
        if let Some(written) = written
            && state
                .pending_last()
                .is_some_and(|pending| pending.txid == txid && pending.cid > written)
        {
            return Ok(());
        }
        let Some(home) = storage.visible_row_home(row_table, rowid, state, txid)? else {
            return Ok(());
        };
        let decoder = crate::storage::RelationRowDecoder::new(
            &definition,
            &storage.table_def(row_table, txid),
        )?;
        storage.with_row_bytes(row_table, rowid, home, |bytes| {
            let mut values = [Datum::Null; MAX_COLUMNS];
            decoder.decode(bytes, &mut values)?;
            let values = &values[..definition.n_columns];
            if let Some(key) = key {
                let _ = enforce_key_uniqueness(
                    storage,
                    row_table,
                    &definition,
                    values,
                    Some(rowid),
                    txid,
                    key.columns(),
                    key.kind.nulls_not_distinct(),
                    key.name,
                    KeyConflict::Enforce(DuplicateKey::Write),
                    arena,
                )?;
            } else if let Some(foreign_key) = foreign_key {
                if foreign_key.validation.enforced()
                    && !foreign_key
                        .columns()
                        .iter()
                        .any(|&column| values[column as usize].is_null())
                {
                    check_fk_child_one_at(
                        storage,
                        &definition,
                        &foreign_key,
                        values,
                        txid,
                        ParentRead::Write { isolation, current },
                        arena,
                    )?;
                }
            } else if let Some(exclusion) = exclusion {
                let _ = enforce_exclusion_constraint(
                    storage,
                    row_table,
                    &definition,
                    schema,
                    values,
                    Some(rowid),
                    txid,
                    &exclusion,
                    predicate,
                    arena,
                    None,
                    KeyConflict::Enforce(DuplicateKey::Write),
                )?;
            }
            Ok(())
        })
    })?;
    Ok(Some(timing))
}

fn constraint_row_tables(
    storage: &Storage,
    table_index: usize,
    txid: u32,
    mut visit: impl FnMut(usize) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let definition = storage.table_def(table_index, txid);
    if !definition.partition.is_partitioned() {
        return visit(table_index);
    }
    for candidate in 0..storage.table_count() {
        if storage.table_slot_visible_to(candidate, txid)
            && !storage
                .table_def(candidate, txid)
                .partition
                .is_partitioned()
            && storage.partition_descends_from(candidate, table_index, txid)
        {
            visit(candidate)?;
        }
    }
    Ok(())
}

pub(crate) fn validate_foreign_key_constraint(
    storage: &Storage,
    table_index: usize,
    definition: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    foreign_key: &crate::storage::ForeignKey,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    let read = storage.validation_read();
    let mut schema = [ColType::Bool; MAX_COLUMNS];
    definition.schema(&mut schema);
    constraint_row_tables(storage, table_index, txid, |row_table| {
        // SAFETY: the callback returns only an owned validation result.
        unsafe {
            for_each_validation_row(
                storage,
                row_table,
                txid,
                read,
                &schema[..definition.n_columns],
                arena,
                &mut |_, values| {
                    if foreign_key
                        .columns()
                        .iter()
                        .any(|&column| values[column as usize].is_null())
                    {
                        return Ok(());
                    }
                    check_fk_child_one_at(
                        storage,
                        definition,
                        foreign_key,
                        values,
                        txid,
                        ParentRead::Validation(read),
                        arena,
                    )
                },
            )
        }
    })
}

pub(crate) fn validate_check_constraint(
    storage: &Storage,
    table_index: usize,
    definition: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    check: &crate::storage::CheckConstraint,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    let read = storage.validation_read();
    let expression = super::expression_bindings::bind_table_expression(
        crate::sql::parser::parse_expr(check.expression.as_str(), arena)?,
        storage,
        definition,
        crate::storage::ExpressionOwner::Check(check.name),
        txid,
        arena,
    )?;
    let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
    let hooks = EvalHooks {
        catalog: Some(&catalog),
        ..crate::sql::eval::NO_HOOKS
    };
    let mut schema = [ColType::Bool; MAX_COLUMNS];
    definition.schema(&mut schema);
    constraint_row_tables(storage, table_index, txid, |row_table| {
        // SAFETY: the expression and hooks precede the scan. Its callback
        // consumes every evaluated value before returning an owned result.
        unsafe {
            for_each_validation_row(
                storage,
                row_table,
                txid,
                read,
                &schema[..definition.n_columns],
                arena,
                &mut |_, values| {
                    let context = RowCtx {
                        table_oid: None,
                        def: crate::storage::RelationDefinition::from_definition(definition),
                        values,
                        alias: None,
                    };
                    if matches!(
                        eval_full(expression, arena, &[], &context, &hooks)?,
                        Datum::Bool(false)
                    ) {
                        return Err(sql_err!(
                            sqlstate::CHECK_VIOLATION,
                            "check constraint \"{}\" of relation \"{}\" is violated by some row",
                            check.name.as_str(),
                            definition.name.as_str()
                        ));
                    }
                    Ok(())
                },
            )
        }
    })
}

pub(crate) fn constraint_timing(
    storage: &Storage,
    constraint: crate::sql::txn::ConstraintIdentity,
    txid: u32,
) -> Option<crate::storage::ConstraintTiming> {
    let crate::sql::txn::ConstraintIdentity::Table { table, name, .. } = constraint else {
        let crate::sql::txn::ConstraintIdentity::Trigger { slot, .. } = constraint else {
            unreachable!()
        };
        let trigger = storage.trigger(usize::from(slot));
        return trigger.visible_to(txid).then(|| trigger.kind.timing());
    };
    let table_index = table as usize;
    if table_index >= storage.table_count() || !storage.table_slot_visible_to(table_index, txid) {
        return None;
    }
    let definition = storage.table_def(table_index, txid);
    definition
        .uniques()
        .iter()
        .find(|key| key.name == name)
        .map(|key| key.timing)
        .or_else(|| {
            definition
                .fkeys()
                .iter()
                .find(|foreign_key| foreign_key.name == name)
                .map(|foreign_key| foreign_key.timing)
        })
        .or_else(|| {
            definition
                .exclusions()
                .iter()
                .find(|exclusion| exclusion.name == name)
                .map(|exclusion| exclusion.timing)
        })
}

fn named_constraint_timing(
    definition: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    name: &str,
) -> Option<crate::storage::ConstraintTiming> {
    if let Some(key) = definition
        .uniques()
        .iter()
        .find(|key| key.name.as_str() == name)
    {
        return Some(key.timing);
    }
    if let Some(foreign_key) = definition
        .fkeys()
        .iter()
        .find(|foreign_key| foreign_key.name.as_str() == name)
    {
        return Some(foreign_key.timing);
    }
    if let Some(exclusion) = definition
        .exclusions()
        .iter()
        .find(|exclusion| exclusion.name.as_str() == name)
    {
        return Some(exclusion.timing);
    }
    if definition
        .checks()
        .iter()
        .any(|check| check.name.as_str() == name)
    {
        return Some(crate::storage::ConstraintTiming::NotDeferrable);
    }
    for (column, metadata) in definition.columns().iter().enumerate() {
        if (metadata.primary || metadata.unique)
            && definition
                .column_key_name(column)
                .is_some_and(|stored| stored.as_str() == name)
        {
            return Some(crate::storage::ConstraintTiming::NotDeferrable);
        }
    }
    None
}

/// Resolves a `SET CONSTRAINTS` name with PostgreSQL's first-schema search
/// rule while retaining every same-schema match.
pub(crate) fn resolve_constraint_name(
    storage: &Storage,
    written: &crate::sql::ast::QualName<'_>,
    mode: crate::sql::ast::ConstraintMode,
    txid: u32,
    output: &mut [crate::sql::txn::ConstraintIdentity],
) -> Result<usize, SqlError> {
    let mut collect_schema = |schema: &str| -> Result<(bool, usize), SqlError> {
        let mut found = false;
        let mut count = 0;
        for table in 0..storage.table_count() {
            if !storage.table_slot_visible_to(table, txid) {
                continue;
            }
            let definition = storage.table_def(table, txid);
            if definition.schema.as_str() != schema {
                continue;
            }
            if let Some(timing) = named_constraint_timing(&definition, written.name) {
                found = true;
                if !timing.is_deferrable() && mode == crate::sql::ast::ConstraintMode::Deferred {
                    return Err(sql_err!(
                        sqlstate::WRONG_OBJECT_TYPE,
                        "constraint \"{}\" is not deferrable",
                        written.name
                    ));
                }
                if timing.is_deferrable() {
                    if count == output.len() {
                        return Err(sql_err!(
                            sqlstate::PROGRAM_LIMIT_EXCEEDED,
                            "SET CONSTRAINTS matches more than {} constraints",
                            output.len()
                        ));
                    }
                    output[count] = crate::sql::txn::ConstraintIdentity::Table {
                        table: table as u32,
                        name: crate::storage::SqlName::parse(written.name)?,
                        generation: 0,
                    };
                    count += 1;
                }
            }
            for (slot, trigger) in storage.triggers_for_table(table, txid) {
                if trigger.name_to(txid).as_str() != written.name {
                    continue;
                }
                let crate::storage::TriggerKind::Constraint { timing, .. } = trigger.kind else {
                    continue;
                };
                found = true;
                if !timing.is_deferrable() && mode == crate::sql::ast::ConstraintMode::Deferred {
                    return Err(sql_err!(
                        sqlstate::WRONG_OBJECT_TYPE,
                        "constraint \"{}\" is not deferrable",
                        written.name
                    ));
                }
                if !timing.is_deferrable() {
                    continue;
                }
                if count == output.len() {
                    return Err(sql_err!(
                        sqlstate::PROGRAM_LIMIT_EXCEEDED,
                        "SET CONSTRAINTS matches more than {} constraints",
                        output.len()
                    ));
                }
                output[count] = crate::sql::txn::ConstraintIdentity::Trigger {
                    table: table as u32,
                    slot: slot as u16,
                };
                count += 1;
            }
        }
        Ok((found, count))
    };

    if let Some(schema) = written.schema {
        let (found, count) = collect_schema(schema)?;
        if found {
            return Ok(count);
        }
    } else {
        for entry in storage.path().entries() {
            let crate::storage::PathEntry::Schema(schema_slot) = entry else {
                continue;
            };
            let schema = storage.schema_def(*schema_slot as usize).name;
            let (found, count) = collect_schema(schema.as_str())?;
            if found {
                return Ok(count);
            }
        }
    }
    Err(sql_err!(
        sqlstate::UNDEFINED_OBJECT,
        "constraint \"{}\" does not exist",
        written.name
    ))
}

#[cfg(test)]
thread_local! {
    /// Parent rows the worker's foreign key checks examined.
    pub(crate) static PARENT_ROWS_VISITED: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Most rows one parent key hash names before a foreign key check scans the
/// parent instead: the hash of a unique key rarely collides.
const PARENT_KEY_CANDIDATES: usize = 16;

/// Visits the parent rows that can hold the child's key: the unique key
/// cache's candidates for its hash and the rows with pending changes.
/// Returns `false`, visiting nothing, when the cache cannot answer (no
/// complete cache for exactly these columns, a column type that hashes
/// differently in the child, or more candidates than
/// [`PARENT_KEY_CANDIDATES`]); the caller then scans the parent.
#[expect(
    clippy::too_many_arguments,
    reason = "a parent probe maps the child's key onto the parent's physical columns"
)]
fn parent_key_candidates(
    storage: &Storage,
    row_table: usize,
    parent_definition: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    parent_cols: &[u16],
    mapped: &[u16],
    key: &[Datum],
    key_types: &[ColType],
    txid: u32,
    visit: &mut crate::storage::RowReadVisitor<'_>,
) -> Result<bool, SqlError> {
    let mut values = [Datum::Null; MAX_COLUMNS];
    let mut collations = [crate::sql::ast::Collation::None; crate::storage::MAX_INDEX_COLS];
    if parent_cols.len() > collations.len() {
        return Ok(false);
    }
    for (position, &parent_column) in parent_cols.iter().enumerate() {
        let value = key[position];
        let column = &parent_definition.columns()[usize::from(parent_column)];
        if value.is_null() {
            return Ok(false);
        }
        // The cache hashes the referenced column's own values; a key of
        // another type probes with the equal value of that type.
        let probe = if key_types[position] == column.ctype
            || matches!(
                (key_types[position], column.ctype),
                (ColType::Text, ColType::Varchar)
            ) {
            Some(value)
        } else {
            match super::foreign_key_equality::referenced_probe_value(value, column.ctype) {
                Some(probe) => probe,
                None => return Ok(false),
            }
        };
        let Some(probe) = probe else {
            // No referenced value equals this key.
            return Ok(true);
        };
        values[usize::from(parent_column)] = probe;
        collations[position] = column.collation;
    }
    let hash = crate::sql::eval::hash_key_catalog(storage, txid, &values, parent_cols)?;
    let mut candidates = [0u64; PARENT_KEY_CANDIDATES];
    let mut count = 0usize;
    let mut overflow = false;
    // Durable candidates borrow an index block, so rows are read after the
    // probe returns.
    let served = storage.probe_value(row_table, mapped, hash, |rowid, _| {
        if count < candidates.len() {
            candidates[count] = rowid;
            count += 1;
        } else {
            overflow = true;
        }
        Ok(())
    })?;
    if !served || overflow {
        return Ok(false);
    }
    for &rowid in &candidates[..count] {
        if let Some(state) = storage.row_state(row_table, rowid)?
            && visit(rowid, state)?.is_break()
        {
            return Ok(true);
        }
    }
    // The cache holds committed keys; the transaction's own changes and
    // other in-progress ones are the rows whose pending images may hold it.
    let pending = crate::storage::PendingKeySignature::new(row_table, mapped)?;
    storage.for_each_pending_key_row(&pending, txid, hash, &mut |rowid| match storage
        .row_state(row_table, rowid)?
    {
        Some(state) => visit(rowid, state),
        None => Ok(core::ops::ControlFlow::Continue(())),
    })?;
    Ok(true)
}

/// Whether a parent row has, in `parent_cols`, a tuple equal to `key`: the
/// comparison values of a referencing row, of `key_types`. A write locks that
/// parent row (see [`ParentRead`]).
#[allow(clippy::too_many_arguments)]
fn parent_has_key(
    storage: &Storage,
    parent_index: usize,
    parent_cols: &[u16],
    key: &[Datum],
    key_types: &[ColType],
    txid: u32,
    read: ParentRead,
    arena: &Arena,
) -> Result<bool, SqlError> {
    use super::row_conflicts::{LockedVersion, concurrent_change, uses_transaction_snapshot};
    let parent_definition = storage.table_def(parent_index, txid).clone();
    // Read committed follows the latest committed parent, as PostgreSQL's
    // check query takes a new snapshot. The other levels keep theirs, except
    // for a partitioned parent: PostgreSQL's `RI_FKey_check` reads it with
    // a current snapshot (`detectNewRows`), so a parent deleted after the
    // transaction's snapshot is missing (`23503`) and a newer one counts.
    let partitioned_parent = parent_definition.partition.is_partitioned();
    let latest = match read {
        ParentRead::Validation(read) => Some(read),
        ParentRead::Write { isolation, current }
            if !uses_transaction_snapshot(isolation) || partitioned_parent =>
        {
            Some(current)
        }
        ParentRead::Write { .. } => None,
    };
    let key_matches = |physical: &crate::storage::TableDefinition<_>,
                       mapped: &[u16],
                       bytes: &[u8]|
     -> Result<bool, SqlError> {
        let mut schema = [ColType::Bool; MAX_COLUMNS];
        physical.schema(&mut schema);
        let mut prow = [Datum::Null; MAX_COLUMNS];
        rowenc::decode(bytes, &schema[..physical.n_columns], &mut prow)?;
        let mark = arena.mark();
        let mut equal = Ok(true);
        for ((&parent_column, &physical_column), child) in parent_cols.iter().zip(mapped).zip(key) {
            let parent = &prow[physical_column as usize];
            equal = if parent.is_null() {
                Ok(false)
            } else {
                key_value_equal(
                    storage,
                    txid,
                    parent_definition.columns()[parent_column as usize].collation,
                    child,
                    parent,
                )
            };
            if !matches!(equal, Ok(true)) {
                break;
            }
        }
        // SAFETY: the composite fields read after the mark do not escape.
        unsafe { arena.rewind_to(mark) };
        equal
    };
    let mut found = None;
    constraint_row_tables(storage, parent_index, txid, |row_table| {
        if found.is_some() {
            return Ok(());
        }
        let physical = storage.table_def(row_table, txid).clone();
        let mapped = super::remap_columns(&physical, &parent_definition, parent_cols)?;
        let mut visit = |rowid: u64, state: crate::storage::RowRead<'_>| {
            use core::ops::ControlFlow;
            #[cfg(test)]
            PARENT_ROWS_VISITED.with(|visited| visited.set(visited.get() + 1));
            let moved_out = state.committed.is_none() && state.committed_moved_out;
            let home = match latest {
                Some(read) => read.visible_row_home(storage, row_table, rowid, state, txid)?,
                None => storage.visible_row_home_at(
                    row_table,
                    rowid,
                    state,
                    txid,
                    crate::storage::SNAPSHOT_ALL,
                    storage.commit_snapshot(),
                )?,
            };
            let Some(home) = home else {
                // A matching parent the statement saw that another
                // transaction then moved to a different partition cannot be
                // followed: PostgreSQL's check query, which locked the row
                // under an older snapshot, fails with `40001`.
                if moved_out
                    && matches!(read, ParentRead::Write { isolation, .. } if !uses_transaction_snapshot(isolation))
                    && let Some(state) = storage.row_state(row_table, rowid)?
                    && let Some(selected) =
                        storage.visible_row_home(row_table, rowid, state, txid)?
                    && storage.with_row_bytes(row_table, rowid, selected, |bytes| {
                        key_matches(&physical, &mapped, bytes)
                    })?
                {
                    return Err(super::row_conflicts::moved_out(false));
                }
                return Ok(ControlFlow::Continue(()));
            };
            let seen = home.snapshot();
            if storage.with_row_bytes(row_table, rowid, home, |bytes| {
                key_matches(&physical, &mapped, bytes)
            })? {
                found = Some((row_table, rowid, seen));
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        };
        // A current read finds the key through the parent's unique key cache
        // and its pending changes instead of scanning every parent row.
        if latest.is_some()
            && !partitioned_parent
            && parent_key_candidates(
                storage,
                row_table,
                &parent_definition,
                parent_cols,
                &mapped[..parent_cols.len()],
                key,
                key_types,
                txid,
                &mut visit,
            )?
        {
            return Ok(());
        }
        match latest {
            Some(read) => read.for_each_row_state(storage, row_table, &mut visit)?,
            None => storage.for_each_row_state(row_table, &mut visit)?,
        }
        Ok(())
    })?;
    let Some((row_table, rowid, seen)) = found else {
        return Ok(false);
    };
    let ParentRead::Write { isolation, .. } = read else {
        return Ok(true);
    };
    let locked = super::row_conflicts::lock_selected_row(
        storage,
        txid,
        row_table,
        rowid,
        seen,
        crate::sql::ast::LockStrength::KeyShare,
        crate::sql::ast::LockWait::Wait,
    )?
    .ok_or_else(|| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a foreign key check skipped its locked parent row"
        )
    })?;
    let physical = storage.table_def(row_table, txid).clone();
    match locked {
        LockedVersion::Selected => Ok(true),
        LockedVersion::Deleted if uses_transaction_snapshot(isolation) => {
            Err(concurrent_change(false))
        }
        LockedVersion::Deleted => Ok(false),
        LockedVersion::Updated(home) if uses_transaction_snapshot(isolation) => {
            // A key share lock survives a committed change that kept every
            // unique key column, as PostgreSQL's tuple lock does.
            if super::row_conflicts::key_unchanged(storage, txid, row_table, rowid, seen, home)? {
                Ok(true)
            } else {
                Err(concurrent_change(false))
            }
        }
        LockedVersion::Updated(home) => {
            let mapped = super::remap_columns(&physical, &parent_definition, parent_cols)?;
            let latest = storage.row_bytes(row_table, rowid, home, arena)?;
            key_matches(&physical, &mapped, latest)
        }
    }
}

/// After a parent row is deleted (`new_parent` None) or its referenced key
/// updated (Some), queues every referencing foreign key's action among the
/// row's AFTER events, as PostgreSQL's `RI_ConstraintTrigger_a_*` triggers:
/// NO ACTION and RESTRICT check that the old key is no longer referenced;
/// CASCADE, SET NULL and SET DEFAULT delete or rewrite the referencing rows
/// (see [`fire_foreign_key_action`]). `old_parent` and `new_parent` are rows
/// of the parent table `parent_schema.parent_name`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_fk_parent_actions(
    storage: &Storage,
    txn: &mut TxnState,
    parent_schema: &str,
    parent_name: &str,
    old_parent: &[Datum],
    new_parent: Option<&[Datum]>,
    arena: &Arena,
) -> Result<(), SqlError> {
    // Each action is an RI trigger with its own firing mode: ORIGIN as
    // created, so `session_replication_role = replica` skips it.
    let role = crate::sql::guc::active_session_replication_role()?;
    let parent_index = storage
        .find_visible(parent_schema, parent_name, txn.txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_TABLE,
                "foreign key parent is not visible"
            )
        })?;
    let physical_parent = storage.table_def(parent_index, txn.txid).clone();
    for child_index in 0..storage.table_count() {
        if !storage.table_slot_visible_to(child_index, txn.txid) {
            continue;
        }
        let (_, cdef) = storage.select_table_definition(child_index, txn.txid);
        for fk_index in 0..cdef.n_fkeys {
            let fk = cdef.fkeys[fk_index];
            if !fk.validation.enforced() {
                continue;
            }
            if !references_parent(storage, &fk, parent_schema, parent_name, txn.txid) {
                continue;
            }
            let action_trigger = if new_parent.is_none() {
                crate::storage::ForeignKeyTrigger::ActionDelete
            } else {
                crate::storage::ForeignKeyTrigger::ActionUpdate
            };
            // A key attached to its partition parent's acts through the
            // topmost key's action trigger and its firing mode.
            let acting = attached_root(storage, txn.txid, child_index, fk)?;
            if !acting.trigger_enabled(action_trigger).fires_in(role) {
                continue;
            }
            let declared_parent = storage
                .find_visible(fk.parent_schema.as_str(), fk.parent.as_str(), txn.txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_TABLE,
                        "foreign key parent is not visible"
                    )
                })?;
            let declared_parent = storage.table_def(declared_parent, txn.txid).clone();
            let mapped =
                super::remap_columns(&physical_parent, &declared_parent, fk.parent_cols())?;
            let parent_columns = &mapped[..fk.parent_cols().len()];
            // An update triggers this key's action only when the key changed.
            if let Some(new_parent) = new_parent {
                let mut changed = false;
                for (&child_column, &parent_column) in fk.columns().iter().zip(parent_columns) {
                    let old = &old_parent[parent_column as usize];
                    let new = &new_parent[parent_column as usize];
                    if !compare_datums_collated(
                        storage,
                        txn.txid,
                        cdef.columns()[child_column as usize].collation,
                        old,
                        new,
                    )?
                    .is_eq()
                    {
                        changed = true;
                        break;
                    }
                }
                if !changed {
                    continue;
                }
            }
            let action = if new_parent.is_none() {
                fk.on_delete
            } else {
                fk.on_update
            };
            use crate::storage::FkAction as StorageFkAction;
            let (trigger, event) = if new_parent.is_none() {
                (
                    crate::storage::ForeignKeyTrigger::ActionDelete,
                    crate::sql::ast::TriggerEvents::DELETE,
                )
            } else {
                (
                    crate::storage::ForeignKeyTrigger::ActionUpdate,
                    crate::sql::ast::TriggerEvents::UPDATE,
                )
            };
            let check = match action {
                StorageFkAction::NoAction => {
                    crate::sql::txn::KeyCheck::Referenced { restrict: false }
                }
                StorageFkAction::Restrict => {
                    crate::sql::txn::KeyCheck::Referenced { restrict: true }
                }
                StorageFkAction::Cascade => {
                    crate::sql::txn::KeyCheck::Action(crate::sql::txn::ReferentialAction::Cascade)
                }
                StorageFkAction::SetNull => {
                    crate::sql::txn::KeyCheck::Action(crate::sql::txn::ReferentialAction::SetNull)
                }
                StorageFkAction::SetDefault => crate::sql::txn::KeyCheck::Action(
                    crate::sql::txn::ReferentialAction::SetDefault,
                ),
            };
            // A check keeps the old key alone; a cascaded update also the new
            // key (see [`decode_action_keys`]).
            let encoded = match check {
                crate::sql::txn::KeyCheck::Action(_) => encode_action_keys(
                    old_parent,
                    new_parent,
                    parent_columns,
                    physical_parent.n_columns,
                    arena,
                )?,
                _ => encode_referenced_key(
                    old_parent,
                    parent_columns,
                    physical_parent.n_columns,
                    arena,
                )?,
            };
            let identity = txn.constraint_identity(child_index as u32, fk.name);
            txn.pend_key_check_event(
                parent_index as u16,
                foreign_key_trigger_name(&acting, trigger)?,
                identity,
                check,
                parent_index as u16,
                event,
                0,
                txn.command_id(),
                Some(encoded),
            )?;
        }
    }
    Ok(())
}

/// A referential action's write kept across a wait: the invocation log of
/// the routine calls it and the triggers it fired completed, the rows it
/// changed, and where it started.
pub(super) struct ReferentialActionProgress {
    /// Whether the caller keeps this progress across a wait and runs the
    /// action again with it; otherwise a wait rolls the action back.
    resumable: bool,
    calls: Option<crate::sql::query::RoutineInvocationState>,
    rows: Option<super::RowProgress>,
    pending: Option<super::write_completion::PendingNestedWrite>,
    start: Option<(
        crate::sql::txn::StatementMark,
        crate::pg::overflow::OutputMark,
    )>,
}

impl ReferentialActionProgress {
    /// For a caller that keeps this progress until the action completes.
    pub(super) fn resumable() -> Self {
        Self {
            resumable: true,
            calls: None,
            rows: None,
            pending: None,
            start: None,
        }
    }

    /// For a caller that runs the action again from its start after a wait.
    pub(super) fn restarting() -> Self {
        Self {
            resumable: false,
            ..Self::resumable()
        }
    }

    /// Whether the action waits with progress it resumes from.
    pub(super) fn waiting(&self) -> bool {
        self.start.is_some()
    }

    fn clear(&mut self) {
        *self = Self {
            resumable: self.resumable,
            ..Self::restarting()
        };
    }
}

impl super::write_attempts::WriteRetention for ReferentialActionProgress {
    fn kept_calls(&mut self) -> &mut Option<crate::sql::query::RoutineInvocationState> {
        &mut self.calls
    }

    fn kept_progress(&mut self) -> &mut Option<super::RowProgress> {
        &mut self.rows
    }

    fn handed_off(&self) -> bool {
        self.pending.is_some()
    }
}

/// Runs a referential action's query with its own invocation log, as a
/// routine's write runs: a routine call in it or in a trigger it fires runs
/// on the engine and the query continues with its result. A wait keeps the
/// calls and rows a resumable `action` can continue with; otherwise the
/// action rolls back to its start and runs again from there.
///
/// A trigger body writing without the engine runs its write's actions as
/// part of its own firing: a routine call there moves the whole body to the
/// engine, which runs its write, and the actions, again with the log.
fn run_referential_write<'a>(
    context: &mut super::TriggerExecContext<'_, 'a, '_>,
    statement: &'a crate::sql::ast::Stmt<'a>,
    parameters: &'a [Datum<'a>],
    action: &mut ReferentialActionProgress,
) -> Result<(), SqlError> {
    let engine = match &context.host {
        super::PlpgsqlExecHost::Routine { engine, .. } => engine,
        super::PlpgsqlExecHost::Atomic { .. } => {
            return run_referential_write_in_firing(context, statement, parameters);
        }
    };
    let start = *action.start.get_or_insert_with(|| {
        (
            context.txn.statement_mark(
                engine.shared.wal.stage_mark(context.txn.txid),
                engine.shared.storage.lock_mark(),
            ),
            context.responder.mark(),
        )
    });
    let result = super::write_attempts::execute_procedural_write(
        context,
        action,
        true,
        &mut |context, action: &mut ReferentialActionProgress, progress| {
            super::execute_nested_data_modification(
                context,
                statement,
                parameters,
                None,
                None,
                &mut action.pending,
                progress,
            )
        },
    );
    // Its AFTER events belong to the statement that fired it.
    if action.pending.take().is_some() {
        action.clear();
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a referential action left its write unfinished"
        ));
    }
    match result {
        Err(error) if super::control_flow::is_execution_wait(&error) => {
            if !action.resumable || action.rows.is_none() {
                let super::PlpgsqlExecHost::Routine { engine, .. } = &mut context.host else {
                    unreachable!("the action's host is the statement executor");
                };
                engine.rollback_waiting_statement(context.txn, start.0);
                context.responder.truncate_to(start.1)?;
                action.clear();
            }
            Err(error)
        }
        result => {
            action.clear();
            result.map(|_| ())
        }
    }
}

/// A referential action that runs without the engine: in a trigger body's
/// write, whose firing decides where a routine call in the action runs, or
/// at the end of a statement attempt that writes through a view or a table
/// with rules, whose invocation log takes such a call.
fn run_referential_write_in_firing<'a>(
    context: &mut super::TriggerExecContext<'_, 'a, '_>,
    statement: &'a crate::sql::ast::Stmt<'a>,
    parameters: &'a [Datum<'a>],
) -> Result<(), SqlError> {
    if !super::engine_triggers::in_firing()
        && crate::sql::query::active_invocation_position().is_none()
    {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a referential action runs outside the statement executor, a trigger firing and an invocation log"
        ));
    }
    let mut pending = None;
    let result = super::execute_nested_data_modification(
        context,
        statement,
        parameters,
        None,
        None,
        &mut pending,
        None,
    );
    if pending.is_some() {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a referential action left its write unfinished"
        ));
    }
    result.map(|_| ())
}

/// Runs the queued referential action `index` (CASCADE, SET NULL or SET
/// DEFAULT) at the end of the statement that deleted or re-keyed the parent
/// row, as PostgreSQL's action trigger does: it runs the query
/// `ri_triggers.c` builds (`DELETE FROM ONLY child WHERE ...` or `UPDATE
/// ONLY child SET ...`) as the child table's owner. Rules rewrite it, the
/// child's BEFORE triggers fire, and its AFTER events join the queue of the
/// statement running this event. An error inside it names the query as
/// context.
fn fire_foreign_key_action(
    context: &mut super::TriggerExecContext<'_, '_, '_>,
    index: u64,
    progress: &mut ReferentialActionProgress,
) -> Result<(), SqlError> {
    use crate::storage::FkAction as StorageFkAction;
    let arena = context.arena;
    let (event, _, fired) = context.txn.trigger_event(index)?;
    if fired {
        return Ok(());
    }
    let crate::sql::txn::DeferredTriggerKind::KeyCheck {
        identity,
        check: crate::sql::txn::KeyCheck::Action(referential),
        effective_table,
        ..
    } = event.kind
    else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "queued event is not a referential action"
        ));
    };
    if !context.txn.constraint_identity_is_current(identity) {
        return context.txn.fire_trigger_event(index);
    }
    let current = context.txn.current_constraint_identity(identity);
    let crate::sql::txn::ConstraintIdentity::Table { table, name, .. } = current else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a referential action names a constraint trigger"
        ));
    };
    let txid = context.txn.txid;
    let child_index = table as usize;
    let parent_index = usize::from(effective_table);
    let storage = context.storage();
    if child_index >= storage.table_count()
        || !storage.table_slot_visible_to(child_index, txid)
        || parent_index >= storage.table_count()
        || !storage.table_slot_visible_to(parent_index, txid)
    {
        return context.txn.fire_trigger_event(index);
    }
    let (_, cdef) = storage.select_table_definition(child_index, txid);
    let Some(fk) = cdef.fkeys().iter().find(|fk| fk.name == name).copied() else {
        return context.txn.fire_trigger_event(index);
    };
    if !fk.validation.enforced() {
        return context.txn.fire_trigger_event(index);
    }
    let physical_parent = storage.table_def(parent_index, txid).clone();
    let declared_parent = storage
        .find_visible(fk.parent_schema.as_str(), fk.parent.as_str(), txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_TABLE,
                "foreign key parent is not visible"
            )
        })?;
    let declared_parent = storage.table_def(declared_parent, txid).clone();
    let mapped = super::remap_columns(&physical_parent, &declared_parent, fk.parent_cols())?;
    let parent_columns = &mapped[..fk.parent_cols().len()];
    let keys = event
        .old
        .map(|tuple| context.txn.trigger_event_tuple(tuple, arena))
        .transpose()?
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a referential action lost its old key"
            )
        })?;
    let storage = context.storage();
    let (old_bytes, old_parent, new_parent) = decode_action_keys(keys, &physical_parent, arena)?;
    let action = match referential {
        crate::sql::txn::ReferentialAction::Cascade => StorageFkAction::Cascade,
        crate::sql::txn::ReferentialAction::SetNull => StorageFkAction::SetNull,
        crate::sql::txn::ReferentialAction::SetDefault => StorageFkAction::SetDefault,
    };
    // PostgreSQL's referential queries read the latest committed rows; under
    // repeatable read a referencing row the transaction's snapshot does not
    // see in the same version is a concurrent change (its crosscheck
    // snapshot).
    if super::row_conflicts::uses_transaction_snapshot(context.txn.isolation) {
        crosscheck_referencing_rows(
            storage,
            txid,
            child_index,
            &cdef,
            &fk,
            &physical_parent,
            parent_columns,
            old_parent,
            arena,
        )?;
    }
    let query = referential_query(
        storage,
        txid,
        action,
        &cdef,
        &fk,
        &physical_parent,
        parent_columns,
        old_parent,
        new_parent,
        arena,
    )?;
    let statement = parse_referential_query(query.executable, arena)?;
    let untagged = rewrite_sets_no_tag(storage, child_index, statement, txid, arena)?;
    let owner = crate::storage::SessionIdentity::bound(storage.capture_role_slot(
        storage.object_owner(storage.table_access_object(child_index, txid), txid),
        txid,
    )?);
    let after_events = crate::sql::txn::AfterEventOwner {
        depth: context.txn.trigger_depth() + 1,
        owner_depth: context.txn.trigger_depth(),
        owner_command: context.txn.command_id(),
        latest_snapshot: true,
    };
    let previous = context.txn.replace_after_event_owner(Some(after_events));
    let frame = crate::sql::error_context::QueryFrame::new(
        query.display,
        crate::sql::error_context::QueryMode::Statement,
        false,
    );
    let result = crate::sql::error_context::within(&frame, || {
        crate::sql::error_position::with_internal_source(query.executable, || {
            super::with_bound_parameter_types(query.types, || {
                let _user = crate::sql::eval::funcs::system::enter_current_user(owner);
                let _security = crate::storage::enter_no_force_row_security();
                run_referential_write(context, statement, query.parameters, progress)
            })
        })
    });
    context.txn.replace_after_event_owner(previous);
    result?;
    if untagged {
        return Err(crate::sql::error_position::with_hint(
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "referential integrity query on \"{}\" from constraint \"{}\" on \"{}\" gave unexpected result",
                declared_parent.name.as_str(),
                fk.name.as_str(),
                cdef.name.as_str()
            ),
            "This is most likely due to a rule having rewritten the query.",
        ));
    }
    // A SET DEFAULT that left a row referencing the deleted key (the default
    // was that key) fails as NO ACTION would (`ri_set`).
    if action == StorageFkAction::SetDefault {
        let storage = context.storage();
        check_referenced_key(
            storage,
            context.txn,
            current,
            false,
            parent_index,
            old_bytes,
            storage.validation_read(),
            arena,
        )?;
    }
    context.txn.fire_trigger_event(index)
}

/// Fails with PostgreSQL's crosscheck error when a row referencing the old
/// key at the latest committed state is not the version the transaction's
/// snapshot sees.
#[expect(
    clippy::too_many_arguments,
    reason = "the scan carries the key and both relations"
)]
fn crosscheck_referencing_rows(
    storage: &Storage,
    txid: u32,
    child_index: usize,
    cdef: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    fk: &crate::storage::ForeignKey,
    parent: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    parent_columns: &[u16],
    old_parent: &[Datum],
    arena: &Arena,
) -> Result<(), SqlError> {
    let mut cschema = [ColType::Bool; MAX_COLUMNS];
    cdef.schema(&mut cschema);
    let cschema = &cschema[..cdef.n_columns];
    let latest = storage.validation_read();
    latest.for_each_row_state(storage, child_index, &mut |rowid, state| {
        use core::ops::ControlFlow;
        let Some(home) = latest.visible_row_home(storage, child_index, rowid, state, txid)? else {
            return Ok(ControlFlow::Continue(()));
        };
        let seen = home.snapshot();
        let refers = storage.with_row_bytes(child_index, rowid, home, |bytes| {
            let mut crow = [Datum::Null; MAX_COLUMNS];
            rowenc::decode(bytes, cschema, &mut crow)?;
            referencing_key_matches(
                storage,
                txid,
                cdef,
                fk,
                parent,
                parent_columns,
                old_parent,
                &crow[..cdef.n_columns],
                arena,
            )
        })?;
        if !refers {
            return Ok(ControlFlow::Continue(()));
        }
        let snapshot_version = match storage.row_state(child_index, rowid)? {
            Some(state) => storage
                .visible_row_home_at(
                    child_index,
                    rowid,
                    state,
                    txid,
                    crate::storage::SNAPSHOT_ALL,
                    storage.commit_snapshot(),
                )?
                .map(|home| home.snapshot().row_version()),
            None => None,
        };
        if snapshot_version != Some(seen.row_version()) {
            return Err(super::row_conflicts::concurrent_change(false));
        }
        Ok(ControlFlow::Continue(()))
    })
}

/// A referential action's query: the text PostgreSQL 18.6's `ri_triggers.c`
/// builds, which errors report as context; the text pos3ql runs, without
/// the casts to polymorphic operator inputs it cannot write; and the key
/// parameters with their declared types.
struct ReferentialQuery<'a> {
    display: &'a str,
    executable: &'a str,
    parameters: &'a [Datum<'a>],
    types: &'a [i32],
}

const REFERENTIAL_QUERY_BYTES: usize = 32 * 1024;

#[expect(
    clippy::too_many_arguments,
    reason = "the query carries the key, both relations and the action"
)]
fn referential_query<'a>(
    storage: &Storage,
    txid: u32,
    action: crate::storage::FkAction,
    cdef: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    fk: &crate::storage::ForeignKey,
    parent: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    parent_columns: &[u16],
    old_parent: &[Datum<'a>],
    new_parent: Option<&[Datum<'a>]>,
    arena: &'a Arena,
) -> Result<ReferentialQuery<'a>, SqlError> {
    use crate::storage::FkAction as StorageFkAction;
    use core::fmt::Write;
    let keys = fk.columns().len();
    let cascade_update = action == StorageFkAction::Cascade && new_parent.is_some();
    let count = if cascade_update { keys * 2 } else { keys };
    let parameters = arena
        .alloc_slice_with(count, |_| Datum::Null)
        .map_err(|_| crate::sql::eval::arena_full())?;
    let types = arena
        .alloc_slice_with(count, |_| 0i32)
        .map_err(|_| crate::sql::eval::arena_full())?;
    let mut display = crate::util::StackStr::<REFERENTIAL_QUERY_BYTES>::new();
    let mut executable = crate::util::StackStr::<REFERENTIAL_QUERY_BYTES>::new();
    let quote = write_quoted;
    // `ON DELETE SET NULL (columns)` changes only the columns it names.
    let set_columns = if new_parent.is_none() && !fk.delete_set_cols().is_empty() {
        fk.delete_set_cols()
    } else {
        fk.columns()
    };
    let only = if cdef.partition.is_partitioned() {
        ""
    } else {
        "ONLY "
    };
    let declared_type = |column: &crate::storage::ColumnMeta| {
        storage
            .routine_type_oid(column.ctype, column.user_type, txid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "foreign key column type has no OID"
                )
            })
    };
    for out in [&mut display, &mut executable] {
        let out: &mut dyn Write = out;
        let mut write = || -> core::fmt::Result {
            if action == StorageFkAction::Cascade && new_parent.is_none() {
                write!(out, "DELETE FROM {only}")?;
            } else {
                write!(out, "UPDATE {only}")?;
            }
            quote(out, cdef.schema.as_str())?;
            out.write_char('.')?;
            quote(out, cdef.name.as_str())?;
            if action == StorageFkAction::Cascade && new_parent.is_none() {
                return Ok(());
            }
            out.write_str(" SET")?;
            for (key, &child_column) in set_columns.iter().enumerate() {
                out.write_str(if key == 0 { " " } else { ", " })?;
                quote(out, cdef.columns()[usize::from(child_column)].name.as_str())?;
                match action {
                    StorageFkAction::Cascade => write!(out, " = ${}", key + 1)?,
                    StorageFkAction::SetNull => out.write_str(" = NULL")?,
                    _ => out.write_str(" = DEFAULT")?,
                }
            }
            Ok(())
        };
        write().map_err(|_| referential_query_full())?;
    }
    let first_key_parameter = if cascade_update { keys } else { 0 };
    for (key, (&child_column, &parent_column)) in
        fk.columns().iter().zip(parent_columns).enumerate()
    {
        let child_column = &cdef.columns()[usize::from(child_column)];
        let parent_meta = &parent.columns()[usize::from(parent_column)];
        let pk_type = declared_type(parent_meta)?;
        let fk_type = declared_type(child_column)?;
        if let Some(new_parent) = new_parent.filter(|_| cascade_update) {
            parameters[key] = new_parent[usize::from(parent_column)];
            types[key] = pk_type;
        }
        let parameter = first_key_parameter + key;
        parameters[parameter] = old_parent[usize::from(parent_column)];
        types[parameter] = pk_type;
        let operator =
            super::foreign_key_equality::key_operators(child_column.ctype, parent_meta.ctype)[0];
        let (left, right) =
            super::foreign_key_equality::operator_inputs(operator).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "foreign key equality operator {} is not catalogued",
                    operator
                )
            })?;
        for (out, executable) in [(&mut display, false), (&mut executable, true)] {
            let out: &mut dyn Write = out;
            let mut write = || -> core::fmt::Result {
                write!(
                    out,
                    " {} ${}",
                    if key == 0 { "WHERE" } else { "AND" },
                    parameter + 1
                )?;
                write_cast(out, pk_type, left, executable)?;
                out.write_str(" OPERATOR(pg_catalog.=) ")?;
                quote(out, child_column.name.as_str())?;
                write_cast(out, fk_type, right, executable)
            };
            write().map_err(|_| referential_query_full())?;
        }
    }
    if display.is_truncated() || executable.is_truncated() {
        return Err(referential_query_full());
    }
    let display = arena
        .alloc_str(display.as_str())
        .map_err(|_| crate::sql::eval::arena_full())?;
    let executable = arena
        .alloc_str(executable.as_str())
        .map_err(|_| crate::sql::eval::arena_full())?;
    Ok(ReferentialQuery {
        display,
        executable,
        parameters,
        types,
    })
}

fn referential_query_full() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "referential action query exceeds {} bytes",
        REFERENTIAL_QUERY_BYTES
    )
}

/// PostgreSQL's `generate_operator_clause` cast of an operand whose type is
/// not the operator's input type, spelled `::pg_catalog.typname`. pos3ql
/// runs the query without casts to polymorphic inputs, which compare their
/// operands' own types.
fn write_cast(
    out: &mut dyn core::fmt::Write,
    operand: i32,
    input: i32,
    executable: bool,
) -> core::fmt::Result {
    if operand == input {
        return Ok(());
    }
    let name = match input {
        2277 => "anyarray",
        3500 => "anyenum",
        3831 => "anyrange",
        4537 => "anymultirange",
        2249 => "record",
        input => {
            return match ColType::from_oid(input) {
                Some(input) => write!(out, "::pg_catalog.{}", input.catalog_name()),
                None => Err(core::fmt::Error),
            };
        }
    };
    if executable {
        return Ok(());
    }
    write!(out, "::pg_catalog.{name}")
}

fn parse_referential_query<'a>(
    text: &'a str,
    arena: &'a Arena,
) -> Result<&'a crate::sql::ast::Stmt<'a>, SqlError> {
    let mut parser = crate::sql::parser::Parser::new(text, arena)
        .map_err(|error| crate::sql::parse_error_to_sql(&error))?;
    let statement = parser
        .next_stmt()
        .map_err(|error| crate::sql::parse_error_to_sql(&error))?
        .ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a referential action query is empty"
            )
        })?;
    arena
        .alloc(statement)
        .map(|statement| &*statement)
        .map_err(|_| crate::sql::eval::arena_full())
}

/// Whether the child's rules leave no query to report the action's result:
/// an unconditional INSTEAD rule removes the query and no INSTEAD action of
/// the same command replaces it (PostgreSQL's `canSetTag`), which
/// `ri_PerformCheck` reports as an unexpected result.
fn rewrite_sets_no_tag(
    storage: &Storage,
    child_index: usize,
    statement: &crate::sql::ast::Stmt<'_>,
    txid: u32,
    arena: &Arena,
) -> Result<bool, SqlError> {
    let event = match statement {
        crate::sql::ast::Stmt::Update(_) => crate::storage::RewriteEvent::Update,
        _ => crate::storage::RewriteEvent::Delete,
    };
    let target = crate::storage::RuleTarget::Table(child_index as u16);
    let mut suppressed = false;
    let mut replaced = false;
    let replication_role = crate::sql::guc::active_session_replication_role()?;
    for (_, rule) in storage.firing_rules_for(target, event, replication_role, txid) {
        let definition = rule.definition_for(txid);
        if definition.mode != crate::storage::RewriteMode::Instead {
            continue;
        }
        suppressed |= definition.condition.is_none();
        for action in definition.action_sql() {
            let mark = arena.mark();
            let same = crate::sql::parser::Parser::new(action, arena)
                .ok()
                .and_then(|mut parser| parser.next_stmt().ok().flatten())
                .is_some_and(|action| {
                    let action = match action {
                        crate::sql::ast::Stmt::With { statement, .. } => *statement,
                        action => action,
                    };
                    core::mem::discriminant(&action) == core::mem::discriminant(statement)
                });
            // SAFETY: the parsed action does not escape this probe.
            unsafe { arena.rewind_to(mark) };
            replaced |= same;
        }
    }
    Ok(suppressed && !replaced)
}

/// A queued action's keys: the old parent row with only its referenced key,
/// and for an update the new one, each encoded at the parent's width after
/// the old row's length.
#[inline(never)]
fn encode_action_keys<'a>(
    old_parent: &[Datum],
    new_parent: Option<&[Datum]>,
    parent_columns: &[u16],
    n_columns: usize,
    arena: &'a Arena,
) -> Result<&'a [u8], SqlError> {
    let mut old = [Datum::Null; MAX_COLUMNS];
    let mut new = [Datum::Null; MAX_COLUMNS];
    for &column in parent_columns {
        old[usize::from(column)] = old_parent[usize::from(column)];
        if let Some(new_parent) = new_parent {
            new[usize::from(column)] = new_parent[usize::from(column)];
        }
    }
    let (old, new) = (&old[..n_columns], &new[..n_columns]);
    let old_length = rowenc::encoded_len(old);
    let new_length = if new_parent.is_some() {
        rowenc::encoded_len(new)
    } else {
        0
    };
    let length = u32::try_from(old_length).map_err(|_| crate::sql::eval::arena_full())?;
    let encoded = arena
        .alloc_slice_with(4 + old_length + new_length, |_| 0u8)
        .map_err(|_| crate::sql::eval::arena_full())?;
    encoded[..4].copy_from_slice(&length.to_le_bytes());
    rowenc::encode(old, &mut encoded[4..4 + old_length]);
    if new_parent.is_some() {
        rowenc::encode(new, &mut encoded[4 + old_length..]);
    }
    Ok(encoded)
}

/// The encoded old key row, the old key and the new key of
/// [`encode_action_keys`], decoded at the parent's width.
#[allow(clippy::type_complexity)]
fn decode_action_keys<'a>(
    keys: &'a [u8],
    parent: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    arena: &'a Arena,
) -> Result<(&'a [u8], &'a [Datum<'a>], Option<&'a [Datum<'a>]>), SqlError> {
    let corrupt = || {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a referential action's keys are malformed"
        )
    };
    let (length, rest) = keys.split_first_chunk::<4>().ok_or_else(corrupt)?;
    let length = usize::try_from(u32::from_le_bytes(*length)).map_err(|_| corrupt())?;
    let (old, new) = rest.split_at_checked(length).ok_or_else(corrupt)?;
    let mut schema = [ColType::Bool; MAX_COLUMNS];
    parent.schema(&mut schema);
    let schema = &schema[..parent.n_columns];
    let decode = |bytes: &'a [u8]| -> Result<&'a [Datum<'a>], SqlError> {
        let values = arena
            .alloc_slice_with(parent.n_columns, |_| Datum::Null)
            .map_err(|_| crate::sql::eval::arena_full())?;
        rowenc::decode(bytes, schema, values)?;
        Ok(values)
    };
    let old_values = decode(old)?;
    let new_values = if new.is_empty() {
        None
    } else {
        Some(decode(new)?)
    };
    Ok((old, old_values, new_values))
}

/// The old parent row with only its referenced key, as a queued check keeps
/// it. Kept out of the recursive cascade's frame.
#[inline(never)]
fn encode_referenced_key<'a>(
    old_parent: &[Datum],
    parent_columns: &[u16],
    n_columns: usize,
    arena: &'a Arena,
) -> Result<&'a [u8], SqlError> {
    let mut key = [Datum::Null; MAX_COLUMNS];
    for &column in parent_columns {
        key[column as usize] = old_parent[column as usize];
    }
    let key = &key[..n_columns];
    let encoded = arena
        .alloc_slice_with(rowenc::encoded_len(key), |_| 0u8)
        .map_err(|_| crate::sql::eval::arena_full())?;
    rowenc::encode(key, encoded);
    Ok(encoded)
}

/// Whether `child_row` references the parent key `old_parent` (a row of
/// `parent`) through `fk` (MATCH SIMPLE: a NULL on either side matches
/// nothing).
#[allow(clippy::too_many_arguments)]
fn referencing_key_matches(
    storage: &Storage,
    txid: u32,
    child: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    fk: &crate::storage::ForeignKey,
    parent: &crate::storage::TableDefinition<impl crate::storage::DefinitionBacking>,
    parent_columns: &[u16],
    old_parent: &[Datum],
    child_row: &[Datum],
    arena: &Arena,
) -> Result<bool, SqlError> {
    let mark = arena.mark();
    let result = (|| {
        for (&child_column, &parent_column) in fk.columns().iter().zip(parent_columns) {
            let referencing = child_row[usize::from(child_column)];
            let referenced = &old_parent[usize::from(parent_column)];
            if referencing.is_null() || referenced.is_null() {
                return Ok(false);
            }
            let parent_column = &parent.columns()[usize::from(parent_column)];
            let equality = super::foreign_key_equality::stored_key_equality(
                child.columns()[usize::from(child_column)].ctype,
                parent_column.ctype,
            )?;
            let referencing =
                super::foreign_key_equality::comparison_value(equality, referencing, arena)?;
            if !key_value_equal(
                storage,
                txid,
                parent_column.collation,
                &referencing,
                referenced,
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    })();
    // SAFETY: the comparison values allocated after the mark do not escape;
    // only the owned answer is returned.
    unsafe { arena.rewind_to(mark) };
    result
}

/// Whether a referencing key value equals a referenced one. Two composite
/// values compare field by field (PostgreSQL's `record_eq`), also when their
/// types differ, the referenced value on the left as in PostgreSQL's
/// referential queries.
fn key_value_equal(
    storage: &Storage,
    txid: u32,
    collation: crate::sql::ast::Collation,
    referencing: &Datum,
    referenced: &Datum,
) -> Result<bool, SqlError> {
    Ok(compare_datums_collated(storage, txid, collation, referenced, referencing)?.is_eq())
}

/// A queued NO ACTION or RESTRICT check of a deleted or re-keyed parent row:
/// fails when a row of the child table still references the old key. NO
/// ACTION first looks for another parent row providing that key, as
/// PostgreSQL's `ri_Check_Pk_Match` does; RESTRICT does not. The referencing
/// row found is locked `FOR KEY SHARE`, as PostgreSQL's check query locks it.
#[expect(
    clippy::too_many_arguments,
    reason = "the check carries the queued key and the snapshot it started with"
)]
fn check_referenced_key(
    storage: &Storage,
    txn: &TxnState,
    identity: crate::sql::txn::ConstraintIdentity,
    restrict: bool,
    parent_index: usize,
    old: &[u8],
    read: ValidationRead,
    arena: &Arena,
) -> Result<(), SqlError> {
    let crate::sql::txn::ConstraintIdentity::Table { table, name, .. } = identity else {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a referenced-key check names a constraint trigger"
        ));
    };
    let txid = txn.txid;
    let child_index = table as usize;
    if child_index >= storage.table_count()
        || !storage.table_slot_visible_to(child_index, txid)
        || parent_index >= storage.table_count()
        || !storage.table_slot_visible_to(parent_index, txid)
    {
        return Ok(());
    }
    let (_, child) = storage.select_table_definition(child_index, txid);
    let Some(fk) = child.fkeys().iter().find(|fk| fk.name == name).copied() else {
        return Ok(());
    };
    if !fk.validation.enforced() {
        return Ok(());
    }
    let mut child_schema = [ColType::Bool; MAX_COLUMNS];
    child.schema(&mut child_schema);
    let child_schema = &child_schema[..child.n_columns];
    let physical_parent = storage.table_def(parent_index, txid).clone();
    let mut parent_schema = [ColType::Bool; MAX_COLUMNS];
    physical_parent.schema(&mut parent_schema);
    let mut old_parent = [Datum::Null; MAX_COLUMNS];
    rowenc::decode(
        old,
        &parent_schema[..physical_parent.n_columns],
        &mut old_parent,
    )?;
    let old_parent = &old_parent[..physical_parent.n_columns];
    let declared_index = storage
        .find_visible(fk.parent_schema.as_str(), fk.parent.as_str(), txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_TABLE,
                "foreign key parent is not visible"
            )
        })?;
    let declared_parent = storage.table_def(declared_index, txid).clone();
    let mapped = super::remap_columns(&physical_parent, &declared_parent, fk.parent_cols())?;
    let parent_columns = &mapped[..fk.parent_cols().len()];
    if parent_columns
        .iter()
        .any(|column| old_parent[*column as usize].is_null())
    {
        return Ok(());
    }
    let mut old_key = [Datum::Null; crate::storage::MAX_INDEX_COLS];
    let mut old_key_types = [ColType::Bool; crate::storage::MAX_INDEX_COLS];
    for (position, &column) in parent_columns.iter().enumerate() {
        old_key[position] = old_parent[usize::from(column)];
        old_key_types[position] = parent_schema[usize::from(column)];
    }
    if !restrict
        && parent_has_key(
            storage,
            declared_index,
            fk.parent_cols(),
            &old_key[..parent_columns.len()],
            &old_key_types[..parent_columns.len()],
            txid,
            ParentRead::Write {
                isolation: txn.isolation,
                current: read,
            },
            arena,
        )?
    {
        return Ok(());
    }
    let referenced = loop {
        let mut found = None;
        read.for_each_row_state(storage, child_index, &mut |rowid, state| {
            use core::ops::ControlFlow;
            let Some(home) = read.visible_row_home(storage, child_index, rowid, state, txid)?
            else {
                return Ok(ControlFlow::Continue(()));
            };
            let seen = home.snapshot();
            storage.with_row_bytes(child_index, rowid, home, |bytes| {
                let mut row = [Datum::Null; MAX_COLUMNS];
                rowenc::decode(bytes, child_schema, &mut row)?;
                if referencing_key_matches(
                    storage,
                    txid,
                    &child,
                    &fk,
                    &physical_parent,
                    parent_columns,
                    old_parent,
                    &row[..child.n_columns],
                    arena,
                )? {
                    found = Some((rowid, seen));
                    return Ok(ControlFlow::Break(()));
                }
                Ok(ControlFlow::Continue(()))
            })
        })?;
        let Some((rowid, seen)) = found else {
            break false;
        };
        match super::row_conflicts::lock_selected_row(
            storage,
            txid,
            child_index,
            rowid,
            seen,
            crate::sql::ast::LockStrength::KeyShare,
            crate::sql::ast::LockWait::Wait,
        )? {
            Some(super::row_conflicts::LockedVersion::Selected) => break true,
            Some(_) => continue,
            None => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "a foreign key check skipped a locked row"
                ));
            }
        }
    };
    if !referenced {
        return Ok(());
    }
    // The partition's own clone of the key fires for a row of a referenced
    // partition, and the report names it.
    let reported = if parent_index == declared_index {
        fk.name
    } else {
        fk.identity
            .and_then(|identity| {
                child
                    .fkey_clone(identity, storage.table_position(parent_index))
                    .map(|clone| clone.name)
            })
            .unwrap_or(fk.name)
    };
    // PostgreSQL 18 words a RESTRICT violation without "still".
    let still = if restrict { "" } else { "still " };
    let detail = if key_values_visible(
        storage,
        parent_index,
        txid,
        &mut parent_columns.iter().map(|column| Some(*column)),
    ) {
        key_detail(
            &mut parent_columns
                .iter()
                .map(|column| physical_parent.columns()[*column as usize].name.as_str()),
            &mut parent_columns
                .iter()
                .map(|column| old_parent[*column as usize]),
            format_args!(
                " is {still}referenced from table \"{}\".",
                child.name.as_str()
            ),
        )?
    } else {
        crate::sql::error_text::ErrorText::format(format_args!(
            "Key is {still}referenced from table \"{}\".",
            child.name.as_str()
        ))
        .map_err(crate::sql::error_text::TextExhausted::error)?
    };
    crate::sql::eval::stash_object_diagnostic(
        Some(detail.as_str()),
        crate::sql::eval::ErrorObjects::table_constraint(
            child.schema.as_str(),
            child.name.as_str(),
            reported.as_str(),
        ),
    );
    // PostgreSQL names the RESTRICT setting (ri_ReportViolation).
    let (code, setting) = if restrict {
        (sqlstate::RESTRICT_VIOLATION, "RESTRICT setting of ")
    } else {
        (sqlstate::FOREIGN_KEY_VIOLATION, "")
    };
    Err(sql_err!(
        code,
        "update or delete on table \"{}\" violates {}foreign key constraint \"{}\" on table \"{}\"",
        physical_parent.name.as_str(),
        setting,
        reported.as_str(),
        child.name.as_str()
    ))
}

/// A key referencing a partitioned relation also protects mutations directed
/// at one of its leaves. Ordinary inheritance does not extend REFERENCES.
fn references_parent(
    storage: &Storage,
    foreign_key: &crate::storage::ForeignKey,
    schema: &str,
    name: &str,
    txid: u32,
) -> bool {
    if foreign_key.parent_schema.as_str() == schema && foreign_key.parent.as_str() == name {
        return true;
    }
    let Some(actual) = storage.find_visible(schema, name, txid) else {
        return false;
    };
    let Some(parent) = storage.find_visible(
        foreign_key.parent_schema.as_str(),
        foreign_key.parent.as_str(),
        txid,
    ) else {
        return false;
    };
    let partitioned = storage.table_def(parent, txid).partition.is_partitioned();
    partitioned && storage.partition_descends_from(actual, parent, txid)
}

/// Whether any visible table has a foreign key referencing `name`.
pub(crate) fn table_is_referenced(storage: &Storage, schema: &str, name: &str, txid: u32) -> bool {
    for column_index in 0..storage.table_count() {
        if !storage.table_slot_visible_to(column_index, txid) {
            continue;
        }
        if storage
            .table_def(column_index, txid)
            .fkeys()
            .iter()
            .any(|fk| references_parent(storage, fk, schema, name, txid))
        {
            return true;
        }
    }
    false
}

/// Whether an update to `parent_name` changed any column referenced by some
/// child foreign key (so referential integrity must be re-checked).
pub(crate) fn referenced_key_changed(
    storage: &Storage,
    parent_schema: &str,
    parent_name: &str,
    old: &[Datum],
    new: &[Datum],
    txid: u32,
) -> Result<bool, SqlError> {
    let parent_index = storage
        .find_visible(parent_schema, parent_name, txid)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_TABLE,
                "foreign key parent is not visible"
            )
        })?;
    let physical_parent = storage.table_def(parent_index, txid).clone();
    for column_index in 0..storage.table_count() {
        if !storage.table_slot_visible_to(column_index, txid) {
            continue;
        }
        let cdef = storage.table_def(column_index, txid).clone();
        for fk in cdef.fkeys() {
            if !references_parent(storage, fk, parent_schema, parent_name, txid) {
                continue;
            }
            let declared_parent = storage
                .find_visible(fk.parent_schema.as_str(), fk.parent.as_str(), txid)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_TABLE,
                        "foreign key parent is not visible"
                    )
                })?;
            let declared_parent = storage.table_def(declared_parent, txid).clone();
            let mapped =
                super::remap_columns(&physical_parent, &declared_parent, fk.parent_cols())?;
            for (&child_column, &pc) in fk.columns().iter().zip(&mapped) {
                let i = pc as usize;
                let (a, b) = (&old[i], &new[i]);
                if !compare_datums_collated(
                    storage,
                    txid,
                    cdef.columns()[child_column as usize].collation,
                    a,
                    b,
                )?
                .is_eq()
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;

    #[test]
    fn indexed_tuple_limit_is_checked_before_checkpoint() {
        assert!(check_index_tuple_size(&[0], &[Datum::Text("small")]).is_ok());
        let text = "x".repeat(crate::store::VALUE_INDEX_KEY_MAX);
        let error = check_index_tuple_size(&[0], &[Datum::Text(&text)]).unwrap_err();
        assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        assert!(error.message.as_str().contains("index row size"));

        let payload = "y".repeat(crate::store::VALUE_INDEX_TUPLE_MAX);
        let error = check_index_tuple_size_with_include(
            &[0],
            &[1],
            &[Datum::Int4(1), Datum::Text(&payload)],
        )
        .unwrap_err();
        assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        assert!(error.message.as_str().contains("index row size"));
    }

    #[test]
    fn malformed_index_column_is_an_error_instead_of_a_panic() {
        let error = check_index_tuple_size(&[1], &[Datum::Int4(7)]).unwrap_err();
        assert_eq!(error.sqlstate, sqlstate::INTERNAL_ERROR);
        assert!(error.message.as_str().contains("outside row width 1"));

        let error = check_index_tuple_size_with_include(&[0], &[1], &[Datum::Int4(7)]).unwrap_err();
        assert_eq!(error.sqlstate, sqlstate::INTERNAL_ERROR);
        assert!(error.message.as_str().contains("outside row width 1"));
    }
}

/// PostgreSQL's `ATDetachCheckNoForeignKeyRefs`: detaching `partition` from
/// a referenced partitioned table fails while a row of a referencing table
/// still points at one of its keys, naming the partition's clone of the key.
pub(crate) fn check_partition_removal(
    storage: &Storage,
    partition: usize,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    let position = storage.table_position(partition);
    let partition_definition = storage.table_def(partition, txid).clone();
    for table in 0..storage.table_count() {
        if !storage.relation_visible_to_current_session(table, txid) {
            continue;
        }
        let definition = storage.table_def(table, txid).clone();
        for key in definition.fkeys() {
            let Some(clone) = key
                .identity
                .and_then(|identity| definition.fkey_clone(identity, position))
                .copied()
            else {
                continue;
            };
            let Some(referenced) =
                storage.find_visible(key.parent_schema.as_str(), key.parent.as_str(), txid)
            else {
                continue;
            };
            let referenced_definition = storage.table_def(referenced, txid).clone();
            let mapped = super::remap_columns(
                &partition_definition,
                &referenced_definition,
                key.parent_cols(),
            )?;
            let partition_columns = &mapped[..key.parent_cols().len()];
            let mut key_types = [ColType::Bool; crate::storage::MAX_INDEX_COLS];
            for (target, &column) in key_types.iter_mut().zip(partition_columns) {
                *target = partition_definition.columns()[usize::from(column)].ctype;
            }
            let key_types = &key_types[..partition_columns.len()];
            let read = storage.validation_read();
            let mut schema = [ColType::Bool; MAX_COLUMNS];
            definition.schema(&mut schema);
            constraint_row_tables(storage, table, txid, |row_table| {
                // SAFETY: the callback returns only an owned result.
                unsafe {
                    for_each_validation_row(
                        storage,
                        row_table,
                        txid,
                        read,
                        &schema[..definition.n_columns],
                        arena,
                        &mut |_, values| {
                            let mut row_key = [Datum::Null; crate::storage::MAX_INDEX_COLS];
                            for (target, &column) in row_key.iter_mut().zip(key.columns()) {
                                *target = values[usize::from(column)];
                            }
                            let row_key = &row_key[..key.columns().len()];
                            if row_key.iter().any(Datum::is_null)
                                || !parent_has_key(
                                    storage,
                                    partition,
                                    partition_columns,
                                    row_key,
                                    key_types,
                                    txid,
                                    ParentRead::Validation(read),
                                    arena,
                                )?
                            {
                                return Ok(());
                            }
                            let detail = key_detail(
                                &mut partition_columns.iter().map(|&column| {
                                    partition_definition.columns()[usize::from(column)]
                                        .name
                                        .as_str()
                                }),
                                &mut row_key.iter().copied(),
                                format_args!(
                                    " is still referenced from table \"{}\".",
                                    definition.name.as_str()
                                ),
                            )?;
                            crate::sql::eval::stash_object_diagnostic(
                                Some(detail.as_str()),
                                crate::sql::eval::ErrorObjects::table_constraint(
                                    definition.schema.as_str(),
                                    definition.name.as_str(),
                                    clone.name.as_str(),
                                ),
                            );
                            Err(sql_err!(
                                sqlstate::FOREIGN_KEY_VIOLATION,
                                "removing partition \"{}\" violates foreign key constraint \"{}\"",
                                partition_definition.name.as_str(),
                                clone.name.as_str()
                            ))
                        },
                    )
                }
            })?;
        }
    }
    Ok(())
}
