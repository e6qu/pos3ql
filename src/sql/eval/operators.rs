//! Binary-operator evaluation split out of the expression evaluator: the array
//! set operators (`@> <@ &&`) and the range predicate and set operators. These
//! take already-evaluated `Datum`s (they do not walk the AST), so they depend
//! only on the value modules, not on `eval_full`.

use crate::mem::arena::Arena;
use crate::sql::ast::{BinaryOp, Collation, UnaryOp};
use crate::sql::numeric::{self, Numeric};
use crate::sql::types::{Datum, Interval, RangeKind, RecordField};
use crate::sql::{array, datetime, range};
use crate::sql_err;
use core::cmp::Ordering;

use super::cast_to;
use crate::sql::types::ColType;

use super::{
    SqlError, arena_full, as_f64, as_i64, bad_text, cast_to_text, concat, datum_f64, datum_numeric,
    division_by_zero, interval_cmp_value, json_exists, json_get, json_path, jsonb_concat,
    jsonb_delete, jsonb_delete_path, jsonpath_operator, like_match, num_factor, out_of_range,
    overflow, parse_bool, parse_uuid, sqlstate, to_numeric, type_name_of, validate_bits,
};

/// Only ordering and equality can enter the collated comparator. Quantified
/// LIKE/ILIKE expressions use pattern evaluation instead.
#[derive(Clone, Copy)]
pub(crate) enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

impl Comparison {
    pub(crate) fn from_binary(operator: BinaryOp) -> Option<Self> {
        Some(match operator {
            BinaryOp::Eq => Self::Equal,
            BinaryOp::NotEq => Self::NotEqual,
            BinaryOp::Lt => Self::Less,
            BinaryOp::LtEq => Self::LessEqual,
            BinaryOp::Gt => Self::Greater,
            BinaryOp::GtEq => Self::GreaterEqual,
            _ => return None,
        })
    }

    /// Whether two values in `ordering` satisfy this comparison.
    pub(crate) fn holds(self, ordering: core::cmp::Ordering) -> bool {
        match self {
            Self::Equal => ordering.is_eq(),
            Self::NotEqual => ordering.is_ne(),
            Self::Less => ordering.is_lt(),
            Self::LessEqual => ordering.is_le(),
            Self::Greater => ordering.is_gt(),
            Self::GreaterEqual => ordering.is_ge(),
        }
    }

    fn binary(self) -> BinaryOp {
        match self {
            Self::Equal => BinaryOp::Eq,
            Self::NotEqual => BinaryOp::NotEq,
            Self::Less => BinaryOp::Lt,
            Self::LessEqual => BinaryOp::LtEq,
            Self::Greater => BinaryOp::Gt,
            Self::GreaterEqual => BinaryOp::GtEq,
        }
    }
}

/// Byte ordering is correct only for bytewise collations. The default identity
/// delegates to the startup-owned comparator, not the process-global locale.
pub(crate) fn compare_text_collated<'a>(
    operator: Comparison,
    l: Datum<'a>,
    r: Datum<'a>,
    l_unknown: bool,
    r_unknown: bool,
    collation: Collation,
    catalog: Option<&dyn super::CatalogAccess>,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let l = if l_unknown { coerce_unknown(l, &r)? } else { l };
    let r = if r_unknown { coerce_unknown(r, &l)? } else { r };
    let (left, right) = match (l, r) {
        (Datum::Text(left), Datum::Text(right)) => (left, right),
        (Datum::Bpchar(left), Datum::Bpchar(right)) => {
            (left.trim_end_matches(' '), right.trim_end_matches(' '))
        }
        (Datum::Bpchar(left), Datum::Text(right)) => (left.trim_end_matches(' '), right),
        (Datum::Text(left), Datum::Bpchar(right)) => (left, right.trim_end_matches(' ')),
        _ => return compare(operator.binary(), l, r, false, false),
    };
    let ordering = match collation {
        Collation::None
        | Collation::C
        | Collation::Posix
        | Collation::UcsBasic
        | Collation::PgUnicodeFast => left.cmp(right),
        Collation::Default | Collation::Catalog(_) => catalog
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "database collation comparator is unavailable"
                )
            })?
            .compare_text(collation, left, right)?,
    };
    Ok(Datum::Bool(operator.holds(ordering)))
}

/// An unknown-type literal facing an array operand takes the array's type, the
/// way [`coerce_unknown`] gives it the type of a scalar one. It cannot live in
/// `coerce_unknown` itself: building an array value needs an arena, and the
/// callers that want an order rather than an operator do not have one.
fn coerce_unknown_array<'a>(
    v: Datum<'a>,
    other: &Datum,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    match (v, other) {
        (Datum::Text(_), Datum::Array { element, .. }) => {
            cast_to(v, ColType::Array(*element), arena)
        }
        _ => Ok(v),
    }
}

fn acl_contains(left: Datum<'_>, right: Datum<'_>) -> Result<Datum<'static>, SqlError> {
    if left.is_null() || right.is_null() {
        return Ok(Datum::Null);
    }
    let Datum::Array {
        element: crate::sql::types::ArrElem::AclItem,
        raw,
    } = left
    else {
        return Err(super::operand_type_mismatch(&left));
    };
    crate::sql::acl::validate_array_shape(raw)?;
    let right_item = match right {
        Datum::AclItem(item) => Some(item),
        Datum::Text(_) => None,
        _ => return Err(super::operand_type_mismatch(&right)),
    };
    let right_text = match right {
        Datum::Text(value) => Some(crate::sql::acl::parse(value)?),
        _ => None,
    };
    for value in array::elements(raw, crate::sql::types::ArrElem::AclItem) {
        if !matches!(value, Datum::Text(_) | Datum::AclItem(_)) {
            return Err(sql_err!(
                sqlstate::NULL_VALUE_NOT_ALLOWED,
                "ACL arrays must not contain null values"
            ));
        }
    }
    for value in array::elements(raw, crate::sql::types::ArrElem::AclItem) {
        let contains = match (value, right_item, right_text) {
            (Datum::AclItem(value), Some(right), _) => {
                value.grantee() == right.grantee()
                    && value.grantor() == right.grantor()
                    && value.privileges() & right.privileges() == right.privileges()
                    && value.grant_options() & right.grant_options() == right.grant_options()
            }
            (Datum::Text(value), _, Some(right)) => crate::sql::acl::parse(value)?.contains(right),
            (Datum::Text(_) | Datum::AclItem(_), _, _) => false,
            _ => unreachable!("ACL array was validated before containment"),
        };
        if contains {
            return Ok(Datum::Bool(true));
        }
    }
    Ok(Datum::Bool(false))
}

pub(crate) fn array_set_op<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    catalog: Option<&dyn super::CatalogAccess>,
) -> Result<Datum<'a>, SqlError> {
    use BinaryOp::{ContainedBy, Contains, Overlaps};
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let (
        Datum::Array {
            element: le,
            raw: lr,
        },
        Datum::Array {
            element: re,
            raw: rr,
        },
    ) = (l, r)
    else {
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator requires two arrays"
        ));
    };
    // PostgreSQL looks up the element equality before it reads either array.
    if !le.to_coltype().has_default_equality() {
        return Err(could_not_identify_equality(le.to_coltype()));
    }
    let member = |needle: &Datum<'a>, elem, raw: &'a [u8]| -> Result<bool, SqlError> {
        if needle.is_null() {
            return Ok(false);
        }
        for v in array::elements(raw, elem) {
            if !v.is_null()
                && compare_datums_with_catalog(Collation::C, catalog, needle, &v)?.is_eq()
            {
                return Ok(true);
            }
        }
        Ok(false)
    };
    // Every element of `sub` is a member of `sup`.
    let subset =
        |sub_elem, sub_raw: &'a [u8], sup_elem, sup_raw: &'a [u8]| -> Result<bool, SqlError> {
            for v in array::elements(sub_raw, sub_elem) {
                // PostgreSQL's containment does not consider a NULL element
                // equal to another NULL element.
                if v.is_null() || !member(&v, sup_elem, sup_raw)? {
                    return Ok(false);
                }
            }
            Ok(true)
        };
    let result = match operator {
        Contains => subset(re, rr, le, lr)?,
        ContainedBy => subset(le, lr, re, rr)?,
        Overlaps => {
            let mut any = false;
            for v in array::elements(lr, le) {
                if member(&v, re, rr)? {
                    any = true;
                    break;
                }
            }
            any
        }
        _ => unreachable!("array_set_op only handles @>, <@, &&"),
    };
    Ok(Datum::Bool(result))
}

/// `jsonb @> jsonb` (`Contains`) and `jsonb <@ jsonb` (`ContainedBy`) — deep
/// containment. Both operands must be `jsonb`; plain `json` has no containment
/// operator (PostgreSQL rejects it), so a non-jsonb operand errors.
pub(crate) fn jsonb_contains<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    l_unknown: bool,
    r_unknown: bool,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    // A jsonb operand contributes its stored text; an unknown string literal
    // coerces to jsonb (validated by the parse below). Anything else — a plain
    // `json`, a text column — has no containment operator.
    let jsonb_text = |d: &Datum<'a>, unknown: bool| -> Result<&'a str, SqlError> {
        match d {
            Datum::Json { text, jsonb: true } => Ok(text),
            Datum::Text(text) if unknown => Ok(text),
            _ => Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "operator does not exist: jsonb {} json — cast to jsonb",
                if operator == BinaryOp::Contains {
                    "@>"
                } else {
                    "<@"
                }
            )),
        }
    };
    let (container_text, contained_text) = if operator == BinaryOp::Contains {
        (jsonb_text(&l, l_unknown)?, jsonb_text(&r, r_unknown)?)
    } else {
        (jsonb_text(&r, r_unknown)?, jsonb_text(&l, l_unknown)?)
    };
    let container = crate::sql::json::parse(container_text, arena)?;
    let contained = crate::sql::json::parse(contained_text, arena)?;
    Ok(Datum::Bool(crate::sql::json::contains(
        &container, &contained,
    )))
}

pub(crate) fn range_op<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    use BinaryOp::{Adjacent, ContainedBy, Contains, NotLeftOf, NotRightOf, Overlaps, Shl, Shr};
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    match operator {
        Contains => range_contains(l, r, arena),
        ContainedBy => range_contains(r, l, arena),
        _ => {
            let (lt, lk) = as_range(&l)?;
            let (rt, rk) = as_range(&r)?;
            if lk != rk {
                return Err(range_mismatch());
            }
            Ok(Datum::Bool(match operator {
                Overlaps => range::overlaps(lt, rt, lk)?,
                Shl => range::strictly_before(lt, rt, lk)?,
                Shr => range::strictly_after(lt, rt, lk)?,
                NotRightOf => range::not_right_of(lt, rt, lk)?,
                NotLeftOf => range::not_left_of(lt, rt, lk)?,
                Adjacent => range::adjacent(lt, rt, lk)?,
                _ => unreachable!("range_op only handles range predicates"),
            }))
        }
    }
}

/// Range set operators returning a range: `+` (union), `-` (difference), `*`
/// (intersection). Both operands must be ranges of the same kind.
pub(crate) fn range_setop<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let (lt, lk) = as_range(&l)?;
    let (rt, rk) = as_range(&r)?;
    if lk != rk {
        return Err(range_mismatch());
    }
    let text = match operator {
        BinaryOp::Add => range::union(lt, rt, lk, arena)?,
        BinaryOp::Sub => range::difference(lt, rt, lk, arena)?,
        BinaryOp::Mul => range::intersect(lt, rt, lk, arena)?,
        _ => return Err(super::operand_type_mismatch(&l)),
    };
    Ok(Datum::Range { text, kind: lk })
}

pub(crate) fn range_mismatch() -> SqlError {
    sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "operator requires matching range types"
    )
}

/// Whether `container` (a range) contains `contained` (a range of the same kind
/// or a bare element).
fn range_contains<'a>(
    container: Datum<'a>,
    contained: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let (container_text, container_kind) = as_range(&container)?;
    match contained {
        Datum::Range { text, kind } => {
            if kind != container_kind {
                return Err(range_mismatch());
            }
            Ok(Datum::Bool(range::contains_range(
                container_text,
                text,
                container_kind,
            )?))
        }
        element => {
            let element_text = arena.alloc_str_display(element).map_err(|_| arena_full())?;
            Ok(Datum::Bool(range::contains_elem(
                container_text,
                container_kind,
                element_text,
            )?))
        }
    }
}

fn as_range<'a>(d: &Datum<'a>) -> Result<(&'a str, RangeKind), SqlError> {
    match d {
        Datum::Range { text, kind } => Ok((text, *kind)),
        other => Err(super::operand_type_mismatch(other)),
    }
}

/// Extracts the `'0'`/`'1'` characters of a bit-string operand, coercing an
/// unknown text literal (`'101'`) but rejecting any other type.
fn bit_operand<'a>(d: &Datum<'a>) -> Result<&'a str, SqlError> {
    match d {
        Datum::Bit { bits, .. } => Ok(bits),
        Datum::Text(s) => validate_bits(s),
        other => Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: bit vs {}",
            type_name_of(other)
        )),
    }
}

/// True when a bit operand reports as `varbit`; a concatenation or bitwise
/// combination is `varbit` if either input is.
fn bit_is_varying(d: &Datum) -> bool {
    matches!(d, Datum::Bit { varying: true, .. })
}

/// `bit || bit`: concatenation, always `varbit`.
pub(crate) fn bit_concat<'a>(
    l: Datum<'a>,
    r: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let (a, b) = (bit_operand(&l)?, bit_operand(&r)?);
    let out = arena
        .alloc_slice_with(a.len() + b.len(), |i| {
            if i < a.len() {
                a.as_bytes()[i]
            } else {
                b.as_bytes()[i - a.len()]
            }
        })
        .map_err(|_| arena_full())?;
    Ok(Datum::Bit {
        bits: unsafe { core::str::from_utf8_unchecked(out) },
        varying: true,
    })
}

/// `bit & bit`, `bit | bit`, `bit # bit`: per-position boolean combination.
/// Both operands must have equal length (PostgreSQL rejects a size mismatch).
pub(crate) fn bit_bitwise<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let (a, b) = (bit_operand(&l)?, bit_operand(&r)?);
    if a.len() != b.len() {
        let verb = match operator {
            BinaryOp::BitAnd => "AND",
            BinaryOp::BitOr => "OR",
            _ => "XOR",
        };
        return Err(sql_err!(
            sqlstate::STRING_DATA_LENGTH_MISMATCH,
            "cannot {} bit strings of different sizes",
            verb
        ));
    }
    let varying = bit_is_varying(&l) || bit_is_varying(&r);
    let out = arena
        .alloc_slice_with(a.len(), |i| {
            let (x, y) = (a.as_bytes()[i] == b'1', b.as_bytes()[i] == b'1');
            let bit = match operator {
                BinaryOp::BitAnd => x && y,
                BinaryOp::BitOr => x || y,
                _ => x ^ y,
            };
            if bit { b'1' } else { b'0' }
        })
        .map_err(|_| arena_full())?;
    Ok(Datum::Bit {
        bits: unsafe { core::str::from_utf8_unchecked(out) },
        varying,
    })
}

/// `bit << n` / `bit >> n`: length-preserving shift, zero-filled. A negative
/// count shifts the other way, matching PostgreSQL.
pub(crate) fn bit_shift<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let Datum::Bit { bits, varying } = l else {
        return Err(super::operand_type_mismatch(&l));
    };
    let count = as_i64(&r).ok_or_else(|| super::operand_type_mismatch(&r))?;
    // `<<` moves bits toward the most-significant (left) end.
    let left = if matches!(operator, BinaryOp::Shl) {
        count
    } else {
        -count
    };
    let len = bits.len() as i64;
    let src = bits.as_bytes();
    let out = arena
        .alloc_slice_with(bits.len(), |i| {
            let from = i as i64 + left;
            if (0..len).contains(&from) {
                src[from as usize]
            } else {
                b'0'
            }
        })
        .map_err(|_| arena_full())?;
    Ok(Datum::Bit {
        bits: unsafe { core::str::from_utf8_unchecked(out) },
        varying,
    })
}

/// Comparison of two bit strings: PostgreSQL compares bit-by-bit, and when one
/// is a prefix of the other the shorter sorts first — exactly the lexicographic
/// order of the `'0'`/`'1'` strings.
pub(crate) fn compare_bits<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let (a, b) = (bit_operand(&l)?, bit_operand(&r)?);
    let ordering = a.cmp(b);
    Ok(Datum::Bool(match operator {
        BinaryOp::Eq => ordering.is_eq(),
        BinaryOp::NotEq => ordering.is_ne(),
        BinaryOp::Lt => ordering.is_lt(),
        BinaryOp::LtEq => ordering.is_le(),
        BinaryOp::Gt => ordering.is_gt(),
        _ => ordering.is_ge(),
    }))
}

/// Total order used by comparisons and ORDER BY. NULL handling differs
/// between the two, so NULL never reaches here.
/// Exact comparison between a Numeric and an integer, allocation-free.
fn compare_numeric_int(l: &Datum, r: &Datum) -> Result<core::cmp::Ordering, SqlError> {
    let mut buffer = [0u8; 20];
    match (l, r) {
        (Datum::Numeric(n), other) => {
            let interval = as_i64(other).expect("integer side");
            let t = Numeric::from_i64_stack(interval, &mut buffer);
            Ok(numeric::compare(n, &t))
        }
        (other, Datum::Numeric(n)) => {
            let interval = as_i64(other).expect("integer side");
            let t = Numeric::from_i64_stack(interval, &mut buffer);
            Ok(numeric::compare(&t, n))
        }
        _ => unreachable!("compare_numeric_int only for numeric/int pairs"),
    }
}

/// PostgreSQL's `array_cmp`: contents first, element by element with
/// `compare_elements` (NULL equals NULL and follows present values), then
/// element count, dimensionality, dimension lengths and lower bounds.
fn compare_array_values(
    ra: &[u8],
    rb: &[u8],
    element: crate::sql::types::ArrElem,
    compare_elements: &mut dyn FnMut(&Datum<'_>, &Datum<'_>) -> Result<Ordering, SqlError>,
) -> Result<Ordering, SqlError> {
    let (length_a, length_b) = (array::len(ra), array::len(rb));
    if element == crate::sql::types::ArrElem::Record {
        // Record elements keep their structure, which `record_cmp` needs;
        // their decoded form is rendered text.
        for (x, y) in array::element_payloads(ra).zip(array::element_payloads(rb)) {
            let c = match (array::record_element(x), array::record_element(y)) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(x), Some(y)) => {
                    crate::sql::exec::compare_projected_values(x, y, compare_elements)?
                }
            };
            if !c.is_eq() {
                return Ok(c);
            }
        }
    } else {
        for (x, y) in array::elements(ra, element).zip(array::elements(rb, element)) {
            let c = match (x, y) {
                (Datum::Null, Datum::Null) => Ordering::Equal,
                (Datum::Null, _) => Ordering::Greater,
                (_, Datum::Null) => Ordering::Less,
                _ => compare_elements(&x, &y)?,
            };
            if !c.is_eq() {
                return Ok(c);
            }
        }
    }
    let content = length_a.cmp(&length_b);
    if !content.is_eq() {
        return Ok(content);
    }
    let shape_a = array::shape(ra).expect("array datum invariant");
    let shape_b = array::shape(rb).expect("array datum invariant");
    let dimensions = shape_a.dimension_count().cmp(&shape_b.dimension_count());
    if !dimensions.is_eq() {
        return Ok(dimensions);
    }
    for index in 0..shape_a.dimension_count() {
        let dimensions = shape_a.dimension(index).cmp(&shape_b.dimension(index));
        if !dimensions.is_eq() {
            return Ok(dimensions);
        }
    }
    for index in 0..shape_a.dimension_count() {
        let bounds = shape_a.lower_bound(index).cmp(&shape_b.lower_bound(index));
        if !bounds.is_eq() {
            return Ok(bounds);
        }
    }
    Ok(Ordering::Equal)
}

/// PostgreSQL's error when an array operation needs equality on an element
/// type that has none (`json`, `refcursor`).
pub(crate) fn could_not_identify_equality(element: ColType) -> SqlError {
    sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "could not identify an equality operator for type {}",
        element.name()
    )
}

pub fn compare_datums(l: &Datum, r: &Datum) -> Result<core::cmp::Ordering, SqlError> {
    // ORDER BY, DISTINCT and the aggregates ask for an order, not for a named
    // operator; `=` is what PostgreSQL reports when one of those meets two
    // types it has no comparison for.
    compare_datums_as("=", l, r)
}

fn date_midnight(date: i32) -> i128 {
    match date {
        datetime::DATE_INFINITY => i128::MAX,
        datetime::DATE_NEG_INFINITY => i128::MIN,
        finite => i128::from(finite) * 86_400_000_000,
    }
}

fn timestamp_order(timestamp: i64) -> i128 {
    match timestamp {
        datetime::TIMESTAMP_INFINITY => i128::MAX,
        datetime::TIMESTAMP_NEG_INFINITY => i128::MIN,
        finite => i128::from(finite),
    }
}

/// A finite date outside the timestamp range still sorts between the
/// two infinities.
fn date_timestamp_order(date: i32, timestamp: i64, zoned: bool) -> Result<Ordering, SqlError> {
    let micros = date_midnight(date);
    let date = if zoned
        && let Ok(local) = i64::try_from(micros)
        && crate::sql::datetime_input::finite_timestamp_is_valid(local)
    {
        i128::from(local_timestamp_for_compare(local)?)
    } else {
        micros
    };
    Ok(date.cmp(&timestamp_order(timestamp)))
}

fn local_timestamp_for_compare(timestamp: i64) -> Result<i64, SqlError> {
    if matches!(
        timestamp,
        crate::sql::datetime::TIMESTAMP_INFINITY | crate::sql::datetime::TIMESTAMP_NEG_INFINITY
    ) {
        return Ok(timestamp);
    }
    crate::sql::timezone::session()
        .resolve_local(timestamp)
        .ok_or_else(|| sql_err!(sqlstate::DATETIME_FIELD_OVERFLOW, "timestamp out of range"))
}

/// Compares values under a resolved SQL collation.  Text and blank-padded char
/// share the database comparator; every other type retains its native order.
pub fn compare_datums_collated(
    storage: &crate::storage::Storage,
    txid: u32,
    collation: Collation,
    left: &Datum<'_>,
    right: &Datum<'_>,
) -> Result<core::cmp::Ordering, SqlError> {
    if needs_catalog_order(left, right) {
        return storage.with_comparison_scratch(|scratch| {
            compare_stored(storage, txid, collation, scratch, left, right)
        });
    }
    compare_collated_leaf(storage, txid, collation, left, right)
}

/// [`compare_datums_collated`] for values that hold no stored named composite.
fn compare_collated_leaf(
    storage: &crate::storage::Storage,
    txid: u32,
    collation: Collation,
    left: &Datum<'_>,
    right: &Datum<'_>,
) -> Result<core::cmp::Ordering, SqlError> {
    if matches!((left, right), (Datum::Enum { .. }, Datum::Enum { .. })) {
        return Ok(super::super::enum_values::sort(*left, storage, txid)?
            .total_cmp(&super::super::enum_values::sort(*right, storage, txid)?));
    }
    let (left, right) = match (left, right) {
        (Datum::Text(left), Datum::Text(right)) => (*left, *right),
        (Datum::PgNodeTree(left), Datum::PgNodeTree(right)) => (left.as_str(), right.as_str()),
        (Datum::PgNodeTree(left), Datum::Text(right)) => (left.as_str(), *right),
        (Datum::Text(left), Datum::PgNodeTree(right)) => (*left, right.as_str()),
        (Datum::Bpchar(left), Datum::Bpchar(right)) => {
            (left.trim_end_matches(' '), right.trim_end_matches(' '))
        }
        (Datum::Bpchar(left), Datum::Text(right)) => (left.trim_end_matches(' '), *right),
        (Datum::Text(left), Datum::Bpchar(right)) => (*left, right.trim_end_matches(' ')),
        _ => return compare_datums(left, right),
    };
    storage.compare_text(collation, left, right)
}

/// Whether ordering two values needs the catalog. A named composite stored
/// as text (alone, as an array element, or inside a record field) orders
/// field by field by PostgreSQL's `record_cmp`, and only the catalog knows
/// its fields; its text order puts `(10,1)` before `(9,1)`.
pub(crate) fn needs_catalog_order(left: &Datum<'_>, right: &Datum<'_>) -> bool {
    holds_composite_text(left) || holds_composite_text(right)
}

fn holds_composite_text(value: &Datum<'_>) -> bool {
    match value {
        Datum::CompositeText { .. } => true,
        Datum::Array { element, .. } => {
            matches!(element.to_coltype(), ColType::Composite(_))
        }
        Datum::Record(fields) | Datum::Composite { fields, .. } => fields
            .iter()
            .any(|field| holds_composite_text(&field.value)),
        _ => false,
    }
}

fn catalog_order_unavailable() -> SqlError {
    sql_err!(
        sqlstate::FEATURE_NOT_SUPPORTED,
        "named composite catalog access is unavailable"
    )
}

/// Orders values that may hold stored named composites, decoding each one's
/// fields into `scratch` when the comparison reaches it. Records follow
/// `record_cmp` with their fields under the default collation (the one a row
/// type's attributes carry); arrays compare element by element as
/// [`compare_array_values`] does, each element's decoded fields released once
/// the element is compared.
fn compare_stored(
    storage: &crate::storage::Storage,
    txid: u32,
    collation: Collation,
    scratch: &crate::mem::arena::Arena,
    left: &Datum<'_>,
    right: &Datum<'_>,
) -> Result<core::cmp::Ordering, SqlError> {
    fn decode<'s>(
        storage: &crate::storage::Storage,
        txid: u32,
        scratch: &'s crate::mem::arena::Arena,
        value: &Datum<'_>,
    ) -> Result<Option<Datum<'s>>, SqlError> {
        let Datum::CompositeText {
            slot,
            physical_fields,
            text,
        } = *value
        else {
            return Ok(None);
        };
        let text = scratch
            .alloc_str(text)
            .map_err(|_| comparison_scratch_full())?;
        crate::sql::exec::decode_stored_composite_text(
            text,
            slot,
            physical_fields,
            storage,
            txid,
            scratch,
        )
        .map(Some)
    }
    if let Some(left) = decode(storage, txid, scratch, left)? {
        return compare_stored(storage, txid, collation, scratch, &left, right);
    }
    if let Some(right) = decode(storage, txid, scratch, right)? {
        return compare_stored(storage, txid, collation, scratch, left, &right);
    }
    match (left, right) {
        (
            Datum::Record(a) | Datum::Composite { fields: a, .. },
            Datum::Record(b) | Datum::Composite { fields: b, .. },
        ) => {
            for (column, (x, y)) in a.iter().zip(b.iter()).enumerate() {
                check_record_field_types(
                    x.type_oid,
                    y.type_oid,
                    column,
                    false,
                    &builtin_record_field_type_name,
                )?;
                let ordering = match (x.value.is_null(), y.value.is_null()) {
                    (true, true) => core::cmp::Ordering::Equal,
                    (true, false) => core::cmp::Ordering::Greater,
                    (false, true) => core::cmp::Ordering::Less,
                    (false, false) => compare_stored(
                        storage,
                        txid,
                        Collation::Default,
                        scratch,
                        &x.value,
                        &y.value,
                    )?,
                };
                if !ordering.is_eq() {
                    return Ok(ordering);
                }
            }
            if a.len() != b.len() {
                return Err(sql_err!(
                    sqlstate::DATATYPE_MISMATCH,
                    "cannot compare record types with different numbers of columns"
                ));
            }
            Ok(core::cmp::Ordering::Equal)
        }
        (
            Datum::Array {
                element,
                raw: left_raw,
            },
            Datum::Array {
                element: right_element,
                raw: right_raw,
            },
        ) if needs_catalog_order(left, right) => {
            if element != right_element {
                return compare_datums(left, right);
            }
            compare_array_values(left_raw, right_raw, *element, &mut |x, y| {
                let mark = scratch.mark();
                let ordering = compare_stored(storage, txid, collation, scratch, x, y);
                // SAFETY: only the ordering leaves this element comparison;
                // nothing allocated above the mark is referenced afterward.
                unsafe { scratch.rewind_to(mark) };
                ordering
            })
        }
        _ => compare_collated_leaf(storage, txid, collation, left, right),
    }
}

fn comparison_scratch_full() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "named composite comparison exceeds its reserved scratch memory"
    )
}

/// The evaluator-facing form of [`compare_datums_collated`].  Aggregate and
/// expression execution have a catalog capability rather than a `Storage`
/// reference, but must retain exactly the same default-collation contract.
pub fn compare_datums_with_catalog(
    collation: Collation,
    catalog: Option<&dyn super::CatalogAccess>,
    left: &Datum<'_>,
    right: &Datum<'_>,
) -> Result<core::cmp::Ordering, SqlError> {
    if needs_catalog_order(left, right) {
        return catalog
            .ok_or_else(catalog_order_unavailable)?
            .compare_stored(collation, left, right);
    }
    let (left, right) = match (left, right) {
        (Datum::Text(left), Datum::Text(right)) => (*left, *right),
        (Datum::PgNodeTree(left), Datum::PgNodeTree(right)) => (left.as_str(), right.as_str()),
        (Datum::PgNodeTree(left), Datum::Text(right)) => (left.as_str(), *right),
        (Datum::Text(left), Datum::PgNodeTree(right)) => (*left, right.as_str()),
        (Datum::Bpchar(left), Datum::Bpchar(right)) => {
            (left.trim_end_matches(' '), right.trim_end_matches(' '))
        }
        (Datum::Bpchar(left), Datum::Text(right)) => (left.trim_end_matches(' '), *right),
        (Datum::Text(left), Datum::Bpchar(right)) => (*left, right.trim_end_matches(' ')),
        _ => return compare_datums(left, right),
    };
    match collation {
        Collation::None
        | Collation::C
        | Collation::Posix
        | Collation::UcsBasic
        | Collation::PgUnicodeFast => Ok(left.cmp(right)),
        Collation::Default | Collation::Catalog(_) => catalog
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "database collation comparator is unavailable"
                )
            })?
            .compare_text(collation, left, right),
    }
}

/// Hashes a key tuple for the value index (the uniqueness/foreign-key probe
/// accelerator). The hash MUST agree with [`compare_datums`] equality — equal
/// values hash equal — so the index never misses a true collision; unequal
/// values that happen to share a hash are only false positives, re-verified by
/// the caller against the actual row. Types whose canonical form is subtle
/// (arrays, composites, multiranges, non-jsonb json) hash to a per-type
/// constant: correct, but every value collides and is verified by the
/// caller; the common key types (integers, text, char, uuid, dates/times,
/// bytea, bit, jsonb, float, numeric, interval, ranges) hash precisely. Writes are
/// little-endian so the hash is identical across platforms (the simulator
/// replays bit-for-bit).
pub fn hash_key(values: &[Datum], columns: &[u16]) -> u64 {
    use core::hash::Hasher as _;
    let mut hasher = crate::mem::fixed_map::Fnv1aHasher::default();
    for &col in columns {
        hash_datum(&values[col as usize], &mut hasher);
    }
    hasher.finish()
}

/// Hashes a key tuple for an equality probe. Every collation is
/// deterministic, so text equal under any collation is equal bytes: a text
/// key hashes by its bytes whatever its collation. An enum hashes by its
/// member's stable identity, which survives label and ordering edits.
pub(crate) fn hash_key_catalog(
    storage: &crate::storage::Storage,
    txid: u32,
    values: &[Datum],
    columns: &[u16],
) -> Result<u64, SqlError> {
    use core::hash::Hasher;
    let mut hasher = crate::mem::fixed_map::Fnv1aHasher::default();
    for &column in columns {
        let datum = &values[usize::from(column)];
        if let Datum::Enum {
            slot,
            member,
            label,
            ..
        } = datum
        {
            let member = match member {
                Some(member) => member.ordinal(),
                None => super::super::enum_values::legacy_identity(*slot, label, storage, txid)?,
            };
            hasher.write(&[31]);
            hasher.write(&member.to_le_bytes());
        } else {
            hash_datum(datum, &mut hasher);
        }
    }
    Ok(hasher.finish())
}

fn hash_integer(value: i64, hasher: &mut crate::mem::fixed_map::Fnv1aHasher) {
    use core::hash::Hasher as _;
    // int2/int4 convert to OID through their unsigned 32-bit representation.
    // Equal integer widths and OID aliases must share a hash. The overlap of
    // negative signed values and positive OIDs introduces permitted collisions.
    let value = if (i64::from(i32::MIN)..0).contains(&value) {
        i64::from(value as u32)
    } else {
        value
    };
    hasher.write(&[2]);
    hasher.write(&value.to_le_bytes());
}

fn hash_datum(datum: &Datum, hasher: &mut crate::mem::fixed_map::Fnv1aHasher) {
    use core::hash::Hasher as _;
    // Canonical float bits: -0.0 and 0.0 are equal, and PostgreSQL's btree
    // treats every NaN as equal to every other, so both collapse to one form.
    let canon_float = |f: f64| -> u64 {
        if f == 0.0 {
            0
        } else if f.is_nan() {
            f64::NAN.to_bits()
        } else {
            f.to_bits()
        }
    };
    // A per-variant tag keeps distinct types from aliasing in a multi-column
    // key. Types that compare equal across representations share a tag on
    // purpose (an int is an int at any width; text and blank-stripped char
    // compare equal; a timestamp and timestamptz denote the same instant).
    match datum {
        Datum::Null => hasher.write(&[0]),
        Datum::PgDdlCommand => hasher.write(&[36]),
        Datum::PgNodeTree(node) => {
            hasher.write(&[50]);
            hasher.write(node.as_str().as_bytes());
        }
        Datum::Bool(b) => hasher.write(&[1, *b as u8]),
        Datum::Int2(v) => hash_integer(i64::from(*v), hasher),
        Datum::Int4(v) => hash_integer(i64::from(*v), hasher),
        Datum::Oid(v) => hash_integer(i64::from(*v), hasher),
        Datum::Xid8(v) => {
            hasher.write(&[44]);
            hasher.write(&v.to_le_bytes());
        }
        Datum::Snapshot { .. } => hasher.write(&[45]),
        Datum::PgLsn(v) => {
            hasher.write(&[41]);
            hasher.write(&v.to_le_bytes());
        }
        Datum::Money(v) => {
            hasher.write(&[46]);
            hasher.write(&v.to_le_bytes());
        }
        Datum::Tid(v) => {
            hasher.write(&[47]);
            hasher.write(&v.block.to_le_bytes());
            hasher.write(&v.offset.to_le_bytes());
        }
        Datum::Cid(v) => {
            hasher.write(&[48]);
            hasher.write(&v.to_le_bytes());
        }
        Datum::Int8(v) => hash_integer(*v, hasher),
        Datum::Float4(f) => {
            hasher.write(&[3]);
            hasher.write(&canon_float(*f as f64).to_le_bytes());
        }
        Datum::Float8(f) => {
            hasher.write(&[3]);
            hasher.write(&canon_float(*f).to_le_bytes());
        }
        Datum::Char(value) => hasher.write(&[40, *value]),
        Datum::Text(s) => {
            hasher.write(&[4]);
            hasher.write(s.as_bytes());
        }
        Datum::AclItem(item) => {
            hasher.write(&[49]);
            hasher.write(&item.grantee().to_le_bytes());
            hasher.write(&item.grantor().to_le_bytes());
            hasher.write(&item.privileges().to_le_bytes());
            hasher.write(&item.grant_options().to_le_bytes());
        }
        Datum::Bpchar(s) => {
            hasher.write(&[4]);
            hasher.write(s.trim_end_matches(' ').as_bytes());
        }
        Datum::Regtype { referenced_oid, .. } | Datum::RegObject { referenced_oid, .. } => {
            hash_integer(i64::from(*referenced_oid as u32), hasher)
        }
        Datum::Date(v) => {
            hasher.write(&[5]);
            hasher.write(&(*v as i64).to_le_bytes());
        }
        Datum::Timestamp(v) | Datum::Timestamptz(v) => {
            hasher.write(&[6]);
            hasher.write(&v.to_le_bytes());
        }
        Datum::Time(v) => {
            hasher.write(&[7]);
            hasher.write(&v.to_le_bytes());
        }
        Datum::Uuid(b) => {
            hasher.write(&[8]);
            hasher.write(b);
        }
        Datum::Bytea(b) => {
            hasher.write(&[9]);
            hasher.write(b);
        }
        Datum::Bit { bits, .. } => {
            hasher.write(&[10]);
            hasher.write(bits.as_bytes());
        }
        Datum::Json { text, jsonb: true } => {
            hasher.write(&[11]);
            hasher.write(text.as_bytes());
        }
        Datum::TsVector(text) => {
            hasher.write(&[37]);
            hasher.write(text.as_bytes());
        }
        Datum::TsQuery(text) => {
            hasher.write(&[38]);
            crate::sql::full_text::emit_query_hash(text.as_str(), |bytes| hasher.write(bytes));
        }
        // Equal numerics hash alike at any scale (`hash_numeric`).
        Datum::Numeric(value) => {
            hasher.write(&[20]);
            hasher.write(&crate::sql::query::join_exec::numeric_hash(value).to_le_bytes());
        }
        // Intervals compare by their span with 30-day months
        // (`interval_cmp_value`).
        Datum::Interval(interval) => {
            let span = i128::from(interval.micros)
                + i128::from(interval.days) * 86_400_000_000
                + i128::from(interval.months) * 30 * 86_400_000_000;
            hasher.write(&[21]);
            hasher.write(&span.to_le_bytes());
        }
        // `timetz` values are equal when both their time and zone are.
        Datum::Timetz(micros, offset) => {
            hasher.write(&[22]);
            hasher.write(&micros.to_le_bytes());
            hasher.write(&offset.to_le_bytes());
        }
        // Subtle-canonical or non-comparable types: one constant per type. Every
        // value collides, so the caller verifies each candidate — correct, just
        // not accelerated for these column types.
        // A stored range that does not parse hashes to the type's constant;
        // comparing it with a candidate reports the fault.
        Datum::Range { text, kind } => {
            hasher.write(&[23]);
            if let Ok(key) = crate::sql::range::range_hash_key(text, *kind) {
                hasher.write(&key);
            }
        }
        Datum::Multirange { .. } => hasher.write(&[24]),
        Datum::Geometry { .. } => hasher.write(&[39]),
        Datum::Array { .. } => hasher.write(&[25]),
        Datum::Int2Vector { raw, lower_bound } => {
            hasher.write(&[32]);
            hasher.write(&lower_bound.to_le_bytes());
            hasher.write(raw);
        }
        Datum::OidVector { raw, .. } => {
            hasher.write(&[33]);
            hasher.write(raw);
        }
        Datum::Record(_) | Datum::Composite { .. } | Datum::CompositeText { .. } => {
            hasher.write(&[26])
        }
        Datum::Json { jsonb: false, .. } => hasher.write(&[27]),
        Datum::Xml(_) => hasher.write(&[43]),
        Datum::JsonPath(_) => hasher.write(&[42]),
        // Network addresses hash by their comparison key (family, address,
        // mask), so equal values hash equal and distinct ones rarely collide.
        Datum::Inet(net) | Datum::Cidr(net) => {
            hasher.write(&[28]);
            hasher.write(&net.cmp_key());
        }
        Datum::Macaddr(b) => {
            hasher.write(&[29]);
            hasher.write(b);
        }
        Datum::Macaddr8(b) => {
            hasher.write(&[30]);
            hasher.write(b);
        }
        // Labels and sort positions can change independently of stored row
        // bytes. A type-constant hash cannot exclude an equal historical key;
        // the catalog-aware comparator verifies each collision.
        Datum::Enum { .. } => {
            hasher.write(&[31]);
        }
    }
}

/// [`compare_datums`], reporting an undefined comparison under the operator the
/// query actually wrote — `true < 1` is `boolean < integer`, not `boolean =
/// integer`.
pub(crate) fn compare_datums_as(
    operator: &str,
    l: &Datum,
    r: &Datum,
) -> Result<core::cmp::Ordering, SqlError> {
    if needs_catalog_order(l, r) {
        return Err(catalog_order_unavailable());
    }
    if l.catalog_oid().is_some() || r.catalog_oid().is_some() {
        let operand =
            |value: &Datum| -> Result<Option<u32>, SqlError> {
                if let Some(oid) = value.catalog_oid() {
                    return Ok(Some(oid));
                }
                Ok(match value {
                    Datum::Int2(value) => Some(*value as u32),
                    Datum::Int4(value) => Some(*value as u32),
                    Datum::Int8(value) => Some(u32::try_from(*value).map_err(|_| {
                        sql_err!(sqlstate::NUMERIC_OUT_OF_RANGE, "OID out of range")
                    })?),
                    _ => None,
                })
            };
        if let (Some(left), Some(right)) = (operand(l)?, operand(r)?) {
            return Ok(left.cmp(&right));
        }
    }
    let ord = match (l, r) {
        (
            Datum::Int2Vector {
                raw: a,
                lower_bound: a_bound,
            },
            Datum::Int2Vector {
                raw: b,
                lower_bound: b_bound,
            },
        ) => a
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| i16::from_le_bytes(*bytes))
            .cmp(
                b.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|bytes| i16::from_le_bytes(*bytes)),
            )
            .then_with(|| a_bound.cmp(b_bound)),
        // PostgreSQL btoidvectorcmp sorts by length first and ignores bounds.
        (Datum::OidVector { raw: a, .. }, Datum::OidVector { raw: b, .. }) => {
            a.len().cmp(&b.len()).then_with(|| {
                a.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|bytes| u32::from_le_bytes(*bytes))
                    .cmp(
                        b.as_chunks::<4>()
                            .0
                            .iter()
                            .map(|bytes| u32::from_le_bytes(*bytes)),
                    )
            })
        }
        (Datum::Bool(a), Datum::Bool(b)) => a.cmp(b),
        (Datum::Xid8(a), Datum::Xid8(b)) => a.cmp(b),
        (Datum::PgLsn(a), Datum::PgLsn(b)) => a.cmp(b),
        (Datum::Money(a), Datum::Money(b)) => a.cmp(b),
        (Datum::Tid(a), Datum::Tid(b)) => a.cmp(b),
        (Datum::Cid(a), Datum::Cid(b)) => a.cmp(b),
        (Datum::Char(a), Datum::Char(b)) => a.cmp(b),
        (Datum::Text(a), Datum::Text(b)) => a.cmp(b),
        // pg_node_tree compares through its implicit binary cast to text.
        (Datum::PgNodeTree(a), Datum::PgNodeTree(b)) => a.as_str().cmp(b.as_str()),
        (Datum::PgNodeTree(a), Datum::Text(b)) => a.as_str().cmp(b),
        (Datum::Text(a), Datum::PgNodeTree(b)) => (*a).cmp(b.as_str()),
        (Datum::AclItem(a), Datum::AclItem(b)) => (
            a.grantee(),
            a.grantor(),
            a.privileges(),
            a.grant_options(),
        )
            .cmp(&(b.grantee(), b.grantor(), b.privileges(), b.grant_options())),
        (Datum::TsVector(a), Datum::TsVector(b)) => {
            crate::sql::full_text::compare_vector(a.as_str(), b.as_str())
        }
        (Datum::TsQuery(a), Datum::TsQuery(b)) => {
            crate::sql::full_text::compare_query(a.as_str(), b.as_str())
        }
        (Datum::Bpchar(a), Datum::Bpchar(b)) => {
            a.trim_end_matches(' ').cmp(b.trim_end_matches(' '))
        }
        (Datum::Bpchar(a), Datum::Text(b)) => a.trim_end_matches(' ').cmp(*b),
        (Datum::Text(a), Datum::Bpchar(b)) => (*a).cmp(b.trim_end_matches(' ')),
        (Datum::Date(a), Datum::Date(b)) => a.cmp(b),
        (Datum::Timestamp(a), Datum::Timestamp(b))
        | (Datum::Timestamptz(a), Datum::Timestamptz(b)) => a.cmp(b),
        (Datum::Timestamp(a), Datum::Timestamptz(b)) => local_timestamp_for_compare(*a)?.cmp(b),
        (Datum::Timestamptz(a), Datum::Timestamp(b)) => a.cmp(&local_timestamp_for_compare(*b)?),
        (Datum::Time(a), Datum::Time(b)) => a.cmp(b),
        // PostgreSQL orders by the instant each denotes, then by zone, so two
        // values naming the same instant in different zones are ordered but
        // never equal — `12:00+00` and `13:00+01` are both 12:00 UTC, and the
        // first sorts after. The zone tiebreak runs on PostgreSQL's westward
        // sign, the negation of the stored offset.
        (Datum::Timetz(a, za), Datum::Timetz(b, zb)) => (a - *za as i64 * 1_000_000)
            .cmp(&(b - *zb as i64 * 1_000_000))
            .then_with(|| (-za).cmp(&-zb)),
        // Only `jsonb` compares; `json` keeps its original text, so equal
        // documents can differ byte for byte and PostgreSQL offers no operator.
        (
            Datum::Json {
                text: a,
                jsonb: true,
            },
            Datum::Json {
                text: b,
                jsonb: true,
            },
        ) => crate::sql::json::compare_jsonb(a, b),
        (Datum::Json { jsonb: false, .. }, Datum::Json { .. })
        | (Datum::Json { .. }, Datum::Json { jsonb: false, .. }) => {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "operator does not exist: json = json"
            ));
        }
        (
            Datum::Record(a) | Datum::Composite { fields: a, .. },
            Datum::Record(b) | Datum::Composite { fields: b, .. },
        ) => record_ordering(a, b, false, &builtin_record_field_type_name)?,
        (Datum::Array { element, raw: ra }, Datum::Array { raw: rb, .. }) => {
            let element_type = element.to_coltype();
            if matches!(operator, "=" | "<>") && !element_type.has_default_equality() {
                // PostgreSQL's array_eq answers "not equal" for different
                // shapes before it needs the element equality operator.
                let shape_a = array::shape(ra).expect("array datum invariant");
                let shape_b = array::shape(rb).expect("array datum invariant");
                let same_shape = shape_a.dimension_count() == shape_b.dimension_count()
                    && (0..shape_a.dimension_count()).all(|index| {
                        shape_a.dimension(index) == shape_b.dimension(index)
                            && shape_a.lower_bound(index) == shape_b.lower_bound(index)
                    });
                if !same_shape {
                    return Ok(Ordering::Less);
                }
                return Err(could_not_identify_equality(element_type));
            }
            if !matches!(operator, "=" | "<>") && !element_type.has_builtin_ordering() {
                return Err(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "could not identify a comparison function for type {}",
                    element_type.name()
                ));
            }
            compare_array_values(ra, rb, *element, &mut |x, y| compare_datums(x, y))?
        }
        (Datum::Date(a), Datum::Timestamp(b)) => date_timestamp_order(*a, *b, false)?,
        (Datum::Timestamp(a), Datum::Date(b)) => date_timestamp_order(*b, *a, false)?.reverse(),
        (Datum::Date(a), Datum::Timestamptz(b)) => date_timestamp_order(*a, *b, true)?,
        (Datum::Timestamptz(a), Datum::Date(b)) => date_timestamp_order(*b, *a, true)?.reverse(),
        (Datum::Uuid(a), Datum::Uuid(b)) => a.cmp(b),
        (Datum::Bytea(a), Datum::Bytea(b)) => a.cmp(b),
        // Network addresses compare common network bits before mask width and
        // remaining host bits. `inet` and `cidr` compare across.
        (Datum::Inet(a) | Datum::Cidr(a), Datum::Inet(b) | Datum::Cidr(b)) => {
            crate::sql::net::network_cmp(a, b).cmp(&0)
        }
        (Datum::Macaddr(a), Datum::Macaddr(b)) => a.cmp(b),
        (Datum::Macaddr8(a), Datum::Macaddr8(b)) => a.cmp(b),
        // Enum values order by their member sort key (PostgreSQL's
        // enumsortorder), never by label text. The planner rejects comparing
        // two different enum types, so equal sorts here mean equal members.
        (Datum::Enum { sort: a, .. }, Datum::Enum { sort: b, .. }) => a.total_cmp(b),
        // Intervals compare by canonical microsecond value (PostgreSQL's
        // interval_cmp_value: months count as 30 days, days as 24 hours), so
        // `1 month` = `30 days` = `720 hours`.
        (Datum::Interval(a), Datum::Interval(b)) => {
            interval_cmp_value(*a).cmp(&interval_cmp_value(*b))
        }
        // Bit strings compare bit-by-bit, shorter-is-prefix sorting first —
        // exactly lexicographic order of the '0'/'1' characters.
        (Datum::Bit { bits: a, .. }, Datum::Bit { bits: b, .. }) => a.cmp(b),
        (Datum::Numeric(a), Datum::Numeric(b)) => numeric::compare(a, b),
        (Datum::Range { text: a, kind: ka }, Datum::Range { text: b, kind: kb }) => {
            if ka != kb {
                return Err(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator does not exist: {} {} {}",
                    ka.name(),
                    operator,
                    kb.name()
                ));
            }
            range::cmp_ranges(a, b, *ka)?
        }
        (Datum::Multirange { text: a, kind: ka }, Datum::Multirange { text: b, kind: kb }) => {
            if ka != kb {
                return Err(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator does not exist: {} {} {}",
                    ka.multirange_name(),
                    operator,
                    kb.multirange_name()
                ));
            }
            range::cmp_multiranges(a, b, *ka)?
        }
        // Numeric vs integer: compare exactly via numeric.
        (Datum::Numeric(_), Datum::Int2(_) | Datum::Int4(_) | Datum::Oid(_) | Datum::Int8(_))
        | (Datum::Int2(_) | Datum::Int4(_) | Datum::Oid(_) | Datum::Int8(_), Datum::Numeric(_)) => {
            // Fall through to the float comparison below only if exactness is
            // not required; integers convert to numeric exactly.
            return compare_numeric_int(l, r);
        }
        _ => {
            if let (Some(a), Some(b)) = (as_i64(l), as_i64(r)) {
                a.cmp(&b)
            } else if let (Some(a), Some(b)) = (as_f64(l), as_f64(r)) {
                // PostgreSQL float comparison treats NaN as largest.
                return Ok(a
                    .partial_cmp(&b)
                    .unwrap_or_else(|| match (a.is_nan(), b.is_nan()) {
                        (true, false) => Ordering::Greater,
                        (false, true) => Ordering::Less,
                        _ => Ordering::Equal,
                    }));
            } else {
                // PostgreSQL reports incompatible comparisons as
                // "operator does not exist" (42883), not a datatype mismatch.
                return Err(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator does not exist: {} {} {}",
                    type_name_of(l),
                    operator,
                    type_name_of(r)
                ));
            }
        }
    };
    Ok(ord)
}

/// PostgreSQL's unknown-literal rule, approximated: a text value meeting a
/// typed value in a comparison or arithmetic context converts to the typed
/// side (text parameters and quoted literals are "unknown", not text).
pub(crate) fn coerce_unknown<'a>(v: Datum<'a>, other: &Datum) -> Result<Datum<'a>, SqlError> {
    let Datum::Text(s) = v else {
        return Ok(v);
    };
    Ok(match other {
        Datum::Int2(_) => {
            let x: i64 = s.trim().parse().map_err(|_| bad_text(s, "smallint"))?;
            Datum::Int2(i16::try_from(x).map_err(|_| overflow("smallint"))?)
        }
        Datum::Int4(_) => Datum::Int4(s.trim().parse().map_err(|_| bad_text(s, "integer"))?),
        Datum::Oid(_) => Datum::Oid(super::cast::parse_oid(s)?),
        Datum::Int8(_) => Datum::Int8(s.trim().parse().map_err(|_| bad_text(s, "bigint"))?),
        Datum::Money(_) => Datum::Money(crate::sql::money::parse(s)?),
        Datum::Tid(_) => Datum::Tid(crate::sql::identity::parse_tid(s)?),
        Datum::Cid(_) => Datum::Cid(crate::sql::identity::parse_cid(s)?),
        Datum::Float8(_) => Datum::Float8(
            s.trim()
                .parse()
                .map_err(|_| bad_text(s, "double precision"))?,
        ),
        Datum::Float4(_) => {
            let t = s.trim();
            let x: f32 = t.parse().map_err(|_| bad_text(s, "real"))?;
            if x.is_infinite() && !super::cast::is_infinity_text(t) {
                return Err(out_of_range(t, "real"));
            }
            Datum::Float4(x)
        }
        Datum::Bool(_) => Datum::Bool(parse_bool(s)?),
        Datum::Char(_) => Datum::Char(s.as_bytes().first().copied().unwrap_or(0)),
        Datum::Date(_) => Datum::Date(datetime::parse_date(s)?),
        Datum::Timestamp(_) => Datum::Timestamp(datetime::parse_timestamp(s, false)?),
        Datum::Timestamptz(_) => Datum::Timestamptz(datetime::parse_timestamp(s, true)?),
        Datum::Uuid(_) => Datum::Uuid(parse_uuid(s)?),
        Datum::PgLsn(_) => Datum::PgLsn(crate::sql::lsn::parse(s)?),
        Datum::Bpchar(_) => Datum::Bpchar(s),
        Datum::Time(_) => Datum::Time(datetime::parse_time(s)?),
        Datum::Timetz(..) => {
            let time = datetime::parse_timetz(s)?;
            Datum::Timetz(time.micros, time.east)
        }
        Datum::Interval(_) => Datum::Interval(datetime::parse_interval(s)?),
        Datum::Inet(_) => {
            Datum::Inet(crate::sql::net::parse_inet(s).ok_or_else(|| bad_text(s, "inet"))?)
        }
        Datum::Cidr(_) => {
            Datum::Cidr(crate::sql::net::parse_cidr(s).ok_or_else(|| bad_text(s, "cidr"))?)
        }
        Datum::Macaddr(_) => {
            Datum::Macaddr(crate::sql::net::parse_macaddr(s).ok_or_else(|| bad_text(s, "macaddr"))?)
        }
        Datum::Macaddr8(_) => Datum::Macaddr8(
            crate::sql::net::parse_macaddr8(s).ok_or_else(|| bad_text(s, "macaddr8"))?,
        ),
        _ => v,
    })
}

/// Range comparison operators (`=`, `<>`, `<`, `<=`, `>`, `>=`). Both operands
/// must be ranges of the same kind; ordering follows PostgreSQL `range_cmp`.
pub(crate) fn compare_ranges<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let sym = match operator {
        BinaryOp::Eq => "=",
        BinaryOp::NotEq => "<>",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::GtEq => ">=",
        _ => unreachable!(),
    };
    let (Datum::Range { text: lt, kind: lk }, Datum::Range { text: rt, kind: rk }) = (l, r) else {
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: {} {} {}",
            type_name_of(&l),
            sym,
            type_name_of(&r)
        ));
    };
    if lk != rk {
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: {} {} {}",
            lk.name(),
            sym,
            rk.name()
        ));
    }
    let ord = range::cmp_ranges(lt, rt, lk)?;
    let out = match operator {
        BinaryOp::Eq => ord.is_eq(),
        BinaryOp::NotEq => ord.is_ne(),
        BinaryOp::Lt => ord.is_lt(),
        BinaryOp::LtEq => ord.is_le(),
        BinaryOp::Gt => ord.is_gt(),
        BinaryOp::GtEq => ord.is_ge(),
        _ => unreachable!(),
    };
    Ok(Datum::Bool(out))
}

pub(crate) fn compare<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    l_unknown: bool,
    r_unknown: bool,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let l = if l_unknown { coerce_unknown(l, &r)? } else { l };
    let r = if r_unknown { coerce_unknown(r, &l)? } else { r };
    let symbol = match operator {
        BinaryOp::Eq => "=",
        BinaryOp::NotEq => "<>",
        BinaryOp::Lt => "<",
        BinaryOp::LtEq => "<=",
        BinaryOp::Gt => ">",
        _ => ">=",
    };
    if matches!((&l, &r), (Datum::Cid(_), Datum::Cid(_))) && operator != BinaryOp::Eq {
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: cid {} cid",
            symbol
        ));
    }
    let ord = compare_datums_as(symbol, &l, &r)?;
    let out = match operator {
        BinaryOp::Eq => ord.is_eq(),
        BinaryOp::NotEq => ord.is_ne(),
        BinaryOp::Lt => ord.is_lt(),
        BinaryOp::LtEq => ord.is_le(),
        BinaryOp::Gt => ord.is_gt(),
        BinaryOp::GtEq => ord.is_ge(),
        _ => unreachable!(),
    };
    Ok(Datum::Bool(out))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn arithmetic<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    l_unknown: bool,
    r_unknown: bool,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    // PostgreSQL has no `+` between two timestamps or two times, so an
    // untyped operand of `+` beside one is an interval. `date` and `timetz`
    // have several `+` candidates and the call is ambiguous.
    let (mut l, mut r) = (l, r);
    if operator == BinaryOp::Add {
        for (unknown_left, unknown, other) in [(true, l_unknown, r), (false, r_unknown, l)] {
            if !unknown {
                continue;
            }
            let ambiguous = match other {
                Datum::Date(_) => Some("date"),
                Datum::Timetz(..) => Some("time with time zone"),
                _ => None,
            };
            if let Some(type_name) = ambiguous {
                return Err(sql_err!(
                    sqlstate::AMBIGUOUS_FUNCTION,
                    "operator is not unique: {}",
                    if unknown_left {
                        crate::stack_format!(64, "unknown + {}", type_name)
                    } else {
                        crate::stack_format!(64, "{} + unknown", type_name)
                    }
                ));
            }
            let value = if unknown_left { &mut l } else { &mut r };
            if let (
                Datum::Timestamp(_) | Datum::Timestamptz(_) | Datum::Time(_),
                Datum::Text(text),
            ) = (other, *value)
            {
                *value = Datum::Interval(datetime::parse_interval(text)?);
            }
        }
    }
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let l = if l_unknown { coerce_unknown(l, &r)? } else { l };
    let r = if r_unknown { coerce_unknown(r, &l)? } else { r };
    match (operator, l, r) {
        (BinaryOp::Sub, Datum::PgLsn(left), Datum::PgLsn(right)) => {
            return crate::sql::lsn::difference(left, right, arena).map(Datum::Numeric);
        }
        (BinaryOp::Add | BinaryOp::Sub, Datum::PgLsn(value), offset)
            if matches!(
                offset,
                Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_) | Datum::Numeric(_)
            ) =>
        {
            let offset = to_numeric(&offset, arena)?;
            return crate::sql::lsn::shift(value, &offset, operator == BinaryOp::Sub, arena)
                .map(Datum::PgLsn);
        }
        (BinaryOp::Add, offset, Datum::PgLsn(value))
            if matches!(
                offset,
                Datum::Int2(_) | Datum::Int4(_) | Datum::Int8(_) | Datum::Numeric(_)
            ) =>
        {
            let offset = to_numeric(&offset, arena)?;
            return crate::sql::lsn::shift(value, &offset, false, arena).map(Datum::PgLsn);
        }
        (BinaryOp::Add, Datum::Money(left), Datum::Money(right)) => {
            return crate::sql::money::add(left, right).map(Datum::Money);
        }
        (BinaryOp::Sub, Datum::Money(left), Datum::Money(right)) => {
            return crate::sql::money::sub(left, right).map(Datum::Money);
        }
        (BinaryOp::Div, Datum::Money(left), Datum::Money(right)) => {
            return crate::sql::money::ratio(left, right).map(Datum::Float8);
        }
        (BinaryOp::Mul | BinaryOp::Div, Datum::Money(value), factor)
            if as_i64(&factor).is_some() =>
        {
            let factor = as_i64(&factor).expect("guarded integer");
            return if operator == BinaryOp::Mul {
                crate::sql::money::mul_integer(value, factor)
            } else {
                crate::sql::money::div_integer(value, factor)
            }
            .map(Datum::Money);
        }
        (BinaryOp::Mul, factor, Datum::Money(value)) if as_i64(&factor).is_some() => {
            return crate::sql::money::mul_integer(
                value,
                as_i64(&factor).expect("guarded integer"),
            )
            .map(Datum::Money);
        }
        (BinaryOp::Mul | BinaryOp::Div, Datum::Money(value), Datum::Float4(factor)) => {
            return crate::sql::money::scale_float(
                value,
                f64::from(factor),
                operator == BinaryOp::Div,
            )
            .map(Datum::Money);
        }
        (BinaryOp::Mul | BinaryOp::Div, Datum::Money(value), Datum::Float8(factor)) => {
            return crate::sql::money::scale_float(value, factor, operator == BinaryOp::Div)
                .map(Datum::Money);
        }
        (BinaryOp::Mul, Datum::Float4(factor), Datum::Money(value)) => {
            return crate::sql::money::scale_float(value, f64::from(factor), false)
                .map(Datum::Money);
        }
        (BinaryOp::Mul, Datum::Float8(factor), Datum::Money(value)) => {
            return crate::sql::money::scale_float(value, factor, false).map(Datum::Money);
        }
        _ => {}
    }
    // Date arithmetic (PostgreSQL): `date + int` / `date - int` -> date;
    // `date - date` -> int (days). Handled before the generic integer path,
    // which would otherwise coerce a date to a bare day count.
    // Interval arithmetic: date/timestamp ± interval -> timestamp; interval
    // ± interval -> interval. Months add calendar months (day clamped).
    match (operator, l, r) {
        (BinaryOp::Add | BinaryOp::Sub, Datum::Interval(a), Datum::Interval(b)) => {
            let left_sign = datetime::interval_infinity_sign(a);
            let mut right_sign = datetime::interval_infinity_sign(b);
            if operator == BinaryOp::Sub {
                right_sign = -right_sign;
            }
            if left_sign != 0 || right_sign != 0 {
                if left_sign != 0 && right_sign != 0 && left_sign != right_sign {
                    return Err(sql_err!(
                        sqlstate::DATETIME_FIELD_OVERFLOW,
                        "interval out of range"
                    ));
                }
                return Ok(Datum::Interval(if left_sign > 0 || right_sign > 0 {
                    datetime::INTERVAL_INFINITY
                } else {
                    datetime::INTERVAL_NEG_INFINITY
                }));
            }
            let combine_i32 = if operator == BinaryOp::Sub {
                i32::checked_sub
            } else {
                i32::checked_add
            };
            let combine_i64 = if operator == BinaryOp::Sub {
                i64::checked_sub
            } else {
                i64::checked_add
            };
            return Ok(Datum::Interval(Interval {
                months: combine_i32(a.months, b.months).ok_or_else(|| {
                    sql_err!(sqlstate::DATETIME_FIELD_OVERFLOW, "interval out of range")
                })?,
                days: combine_i32(a.days, b.days).ok_or_else(|| {
                    sql_err!(sqlstate::DATETIME_FIELD_OVERFLOW, "interval out of range")
                })?,
                micros: combine_i64(a.micros, b.micros).ok_or_else(|| {
                    sql_err!(sqlstate::DATETIME_FIELD_OVERFLOW, "interval out of range")
                })?,
            }));
        }
        // `interval * number` / `number * interval` / `interval / number`.
        (BinaryOp::Mul, Datum::Interval(interval), _) if num_factor(&r).is_some() => {
            return datetime::interval_scale(interval, num_factor(&r).expect("checked"), false)
                .map(Datum::Interval);
        }
        (BinaryOp::Mul, _, Datum::Interval(interval)) if num_factor(&l).is_some() => {
            return datetime::interval_scale(interval, num_factor(&l).expect("checked"), false)
                .map(Datum::Interval);
        }
        (BinaryOp::Div, Datum::Interval(interval), _) if num_factor(&r).is_some() => {
            return datetime::interval_scale(interval, num_factor(&r).expect("checked"), true)
                .map(Datum::Interval);
        }
        (
            BinaryOp::Add | BinaryOp::Sub,
            dt @ (Datum::Timestamp(_) | Datum::Timestamptz(_) | Datum::Date(_)),
            Datum::Interval(interval),
        )
        | (
            BinaryOp::Add,
            Datum::Interval(interval),
            dt @ (Datum::Timestamp(_) | Datum::Timestamptz(_) | Datum::Date(_)),
        ) => {
            let base = match dt {
                Datum::Timestamp(t) | Datum::Timestamptz(t) => t,
                Datum::Date(d) => super::cast::date_to_timestamp(d)?,
                _ => unreachable!(),
            };
            let signed = if operator == BinaryOp::Sub {
                Interval {
                    months: interval.months.checked_neg().ok_or_else(|| {
                        sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
                    })?,
                    days: interval.days.checked_neg().ok_or_else(|| {
                        sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
                    })?,
                    micros: interval.micros.checked_neg().ok_or_else(|| {
                        sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
                    })?,
                }
            } else {
                interval
            };
            let out = match dt {
                Datum::Timestamptz(_) => datetime::checked_add_timestamptz(base, signed),
                _ => datetime::checked_add_interval(base, signed),
            }
            .ok_or_else(|| sql_err!(sqlstate::DATETIME_FIELD_OVERFLOW, "timestamp out of range"))?;
            // date ± interval yields timestamp in PostgreSQL; timestamptz stays timezone.
            return Ok(match dt {
                Datum::Timestamptz(_) => Datum::Timestamptz(out),
                _ => Datum::Timestamp(out),
            });
        }
        // A time of day takes only the interval's time part and wraps within
        // the day; a timetz keeps the zone it already had.
        (BinaryOp::Add | BinaryOp::Sub, Datum::Time(t), Datum::Interval(interval))
        | (BinaryOp::Add, Datum::Interval(interval), Datum::Time(t)) => {
            let delta = if operator == BinaryOp::Sub {
                interval.micros.checked_neg().ok_or_else(|| {
                    sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
                })?
            } else {
                interval.micros
            };
            return Ok(Datum::Time(
                t.checked_add(delta)
                    .map(|value| value.rem_euclid(86_400_000_000))
                    .ok_or_else(|| {
                        sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
                    })?,
            ));
        }
        (BinaryOp::Add | BinaryOp::Sub, Datum::Timetz(t, zone), Datum::Interval(interval))
        | (BinaryOp::Add, Datum::Interval(interval), Datum::Timetz(t, zone)) => {
            let delta = if operator == BinaryOp::Sub {
                interval.micros.checked_neg().ok_or_else(|| {
                    sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
                })?
            } else {
                interval.micros
            };
            return Ok(Datum::Timetz(
                t.checked_add(delta)
                    .map(|value| value.rem_euclid(86_400_000_000))
                    .ok_or_else(|| {
                        sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
                    })?,
                zone,
            ));
        }
        _ => {}
    }
    match (operator, l, r) {
        (BinaryOp::Sub, Datum::Date(a), Datum::Date(b)) => {
            if matches!(a, datetime::DATE_INFINITY | datetime::DATE_NEG_INFINITY)
                || matches!(b, datetime::DATE_INFINITY | datetime::DATE_NEG_INFINITY)
            {
                return Err(sql_err!(
                    sqlstate::DATETIME_FIELD_OVERFLOW,
                    "cannot subtract infinite dates"
                ));
            }
            return Ok(Datum::Int4(a.checked_sub(b).ok_or_else(|| {
                sql_err!(sqlstate::NUMERIC_OUT_OF_RANGE, "integer out of range")
            })?));
        }
        (BinaryOp::Sub, Datum::Time(a), Datum::Time(b)) => {
            return Ok(Datum::Interval(Interval {
                months: 0,
                days: 0,
                micros: a - b,
            }));
        }
        (BinaryOp::Add, Datum::Date(date), Datum::Time(time))
        | (BinaryOp::Add, Datum::Time(time), Datum::Date(date)) => {
            let base = super::cast::date_to_timestamp(date)?;
            if matches!(
                base,
                datetime::TIMESTAMP_INFINITY | datetime::TIMESTAMP_NEG_INFINITY
            ) {
                return Ok(Datum::Timestamp(base));
            }
            return base.checked_add(time).map(Datum::Timestamp).ok_or_else(|| {
                sql_err!(sqlstate::DATETIME_FIELD_OVERFLOW, "timestamp out of range")
            });
        }
        (BinaryOp::Add, Datum::Date(date), Datum::Timetz(time, offset))
        | (BinaryOp::Add, Datum::Timetz(time, offset), Datum::Date(date)) => {
            let base = super::cast::date_to_timestamp(date)?;
            if matches!(
                base,
                datetime::TIMESTAMP_INFINITY | datetime::TIMESTAMP_NEG_INFINITY
            ) {
                return Ok(Datum::Timestamptz(base));
            }
            return base
                .checked_add(time)
                .and_then(|local| local.checked_sub(i64::from(offset) * 1_000_000))
                .map(Datum::Timestamptz)
                .ok_or_else(|| {
                    sql_err!(sqlstate::DATETIME_FIELD_OVERFLOW, "timestamp out of range")
                });
        }
        // timestamp - timestamp -> interval (days + time, no month folding).
        (BinaryOp::Sub, Datum::Timestamp(a), Datum::Timestamp(b))
        | (BinaryOp::Sub, Datum::Timestamptz(a), Datum::Timestamptz(b)) => {
            if matches!(
                a,
                datetime::TIMESTAMP_INFINITY | datetime::TIMESTAMP_NEG_INFINITY
            ) || matches!(
                b,
                datetime::TIMESTAMP_INFINITY | datetime::TIMESTAMP_NEG_INFINITY
            ) {
                return Err(sql_err!(
                    sqlstate::DATETIME_FIELD_OVERFLOW,
                    "cannot subtract infinite timestamps"
                ));
            }
            let diff = a.checked_sub(b).ok_or_else(|| {
                sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
            })?;
            return Ok(Datum::Interval(Interval {
                months: 0,
                days: (diff / 86_400_000_000) as i32,
                micros: diff % 86_400_000_000,
            }));
        }
        (BinaryOp::Add | BinaryOp::Sub, Datum::Date(a), _) if as_i64(&r).is_some() => {
            let days = as_i64(&r).expect("checked");
            return date_shift(a, days, operator == BinaryOp::Sub);
        }
        // `int + date` is commutative with `date + int`; `int - date` is not
        // defined in PostgreSQL, so only Add is accepted here.
        (BinaryOp::Add, _, Datum::Date(b)) if as_i64(&l).is_some() => {
            let days = as_i64(&l).expect("checked");
            return date_shift(b, days, false);
        }
        _ => {}
    }
    // PostgreSQL numeric-promotion: int operator int -> int; if either side is
    // numeric (and neither is a float) -> numeric; real operator real -> real
    // (single precision); any other float pairing -> float8 (real mixed with
    // int/float8/numeric all widen to double precision).
    let either_numeric = matches!(l, Datum::Numeric(_)) || matches!(r, Datum::Numeric(_));
    let either_float = matches!(l, Datum::Float8(_) | Datum::Float4(_))
        || matches!(r, Datum::Float8(_) | Datum::Float4(_));
    // Integer operator integer stays integral.
    if let (Some(a), Some(b)) = (as_i64(&l), as_i64(&r)) {
        let out = match operator {
            BinaryOp::Add => a.checked_add(b),
            BinaryOp::Sub => a.checked_sub(b),
            BinaryOp::Mul => a.checked_mul(b),
            BinaryOp::Div => {
                if b == 0 {
                    return Err(division_by_zero());
                }
                a.checked_div(b)
            }
            BinaryOp::Mod => {
                if b == 0 {
                    return Err(division_by_zero());
                }
                // Unlike division, PostgreSQL defines MIN % -1 as zero: the
                // mathematical quotient is unrepresentable but the remainder
                // is exact and representable.
                if a == i64::MIN && b == -1 {
                    Some(0)
                } else {
                    a.checked_rem(b)
                }
            }
            _ => unreachable!(),
        };
        let v = out.ok_or_else(|| overflow("bigint"))?;
        return narrow_int(v, &l, &r);
    }
    if either_numeric && !either_float {
        let a = to_numeric(&l, arena)?;
        let b = to_numeric(&r, arena)?;
        let out = match operator {
            BinaryOp::Add => numeric::add(&a, &b, arena)?,
            BinaryOp::Sub => numeric::sub(&a, &b, arena)?,
            BinaryOp::Mul => numeric::mul(&a, &b, arena)?,
            BinaryOp::Div => numeric::div(&a, &b, arena)?,
            BinaryOp::Mod => numeric::rem(&a, &b, arena)?,
            _ => unreachable!(),
        };
        return Ok(Datum::Numeric(out));
    }
    // PostgreSQL defines no modulo operator for double precision, so `%` with
    // a float8 operand is undefined even though `+`/`-`/`*`/`/` are not.
    if operator == BinaryOp::Mod && either_float {
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: {} % {}",
            type_name_of(&l),
            type_name_of(&r)
        ));
    }
    // real operator real stays single precision (f32 arithmetic). Any other
    // float pairing falls through to the double-precision path below.
    if let (Datum::Float4(a), Datum::Float4(b)) = (l, r) {
        let out = match operator {
            BinaryOp::Add => a + b,
            BinaryOp::Sub => a - b,
            BinaryOp::Mul => a * b,
            BinaryOp::Div => {
                if b == 0.0 && !a.is_nan() {
                    return Err(division_by_zero());
                }
                a / b
            }
            _ => unreachable!("Mod on floats rejected above"),
        };
        if out.is_infinite() && a.is_finite() && b.is_finite() {
            return Err(sql_err!(
                sqlstate::NUMERIC_OUT_OF_RANGE,
                "value out of range: overflow"
            ));
        }
        if out == 0.0
            && a != 0.0
            && b != 0.0
            && a.is_finite()
            && b.is_finite()
            && matches!(operator, BinaryOp::Mul | BinaryOp::Div)
        {
            return Err(sql_err!(
                sqlstate::NUMERIC_OUT_OF_RANGE,
                "value out of range: underflow"
            ));
        }
        return Ok(Datum::Float4(out));
    }
    if let (Some(a), Some(b)) = (as_f64(&l), as_f64(&r)) {
        let out = match operator {
            BinaryOp::Add => a + b,
            BinaryOp::Sub => a - b,
            BinaryOp::Mul => a * b,
            BinaryOp::Div => {
                if b == 0.0 && !a.is_nan() {
                    return Err(division_by_zero());
                }
                a / b
            }
            BinaryOp::Mod => {
                if b == 0.0 {
                    return Err(division_by_zero());
                }
                a % b
            }
            _ => unreachable!(),
        };
        if out.is_infinite() && a.is_finite() && b.is_finite() {
            return Err(sql_err!(
                sqlstate::NUMERIC_OUT_OF_RANGE,
                "value out of range: overflow"
            ));
        }
        if out == 0.0
            && a != 0.0
            && b != 0.0
            && a.is_finite()
            && b.is_finite()
            && matches!(operator, BinaryOp::Mul | BinaryOp::Div)
        {
            return Err(sql_err!(
                sqlstate::NUMERIC_OUT_OF_RANGE,
                "value out of range: underflow"
            ));
        }
        return Ok(Datum::Float8(out));
    }
    // No arithmetic operator is defined for this operand pair (e.g. int - date,
    // text + int). PostgreSQL reports this as "operator does not exist" (42883).
    let sym = match operator {
        BinaryOp::Add => "+",
        BinaryOp::Sub => "-",
        BinaryOp::Mul => "*",
        BinaryOp::Div => "/",
        BinaryOp::Mod => "%",
        _ => "?",
    };
    Err(sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "operator does not exist: {} {} {}",
        type_name_of(&l),
        sym,
        type_name_of(&r)
    ))
}

/// Shift a date (days since the PostgreSQL epoch) by `days`, subtracting when
/// `sub` is set. Out-of-range results error like PostgreSQL (22008).
fn date_shift<'a>(date: i32, days: i64, sub: bool) -> Result<Datum<'a>, SqlError> {
    if matches!(date, datetime::DATE_INFINITY | datetime::DATE_NEG_INFINITY) {
        return Ok(Datum::Date(date));
    }
    let delta = if sub {
        days.checked_neg()
            .ok_or_else(|| sql_err!(sqlstate::DATETIME_FIELD_OVERFLOW, "date out of range"))?
    } else {
        days
    };
    let shifted = i64::from(date)
        .checked_add(delta)
        .and_then(|v| i32::try_from(v).ok());
    match shifted {
        Some(d) => Ok(Datum::Date(d)),
        None => Err(sql_err!(
            sqlstate::DATETIME_FIELD_OVERFLOW,
            "date out of range"
        )),
    }
}

/// int4 operator int4 yields int4 (with range check), as in PostgreSQL.
fn narrow_int<'a>(v: i64, l: &Datum, r: &Datum) -> Result<Datum<'a>, SqlError> {
    // The result type is the wider operand's — smallint op smallint stays
    // smallint and raises 22003 at ±32767, exactly PostgreSQL's rule.
    let width = |d: &Datum| match d {
        Datum::Int2(_) => 2u8,
        Datum::Int4(_) => 4,
        _ => 8,
    };
    match width(l).max(width(r)) {
        2 => match i16::try_from(v) {
            Ok(small) => Ok(Datum::Int2(small)),
            Err(_) => Err(overflow("smallint")),
        },
        4 => match i32::try_from(v) {
            Ok(small) => Ok(Datum::Int4(small)),
            Err(_) => Err(overflow("integer")),
        },
        _ => Ok(Datum::Int8(v)),
    }
}

fn as_multirange<'a>(d: &Datum<'a>) -> Result<(&'a str, RangeKind), SqlError> {
    match d {
        Datum::Multirange { text, kind } => Ok((text, *kind)),
        other => Err(super::operand_type_mismatch(other)),
    }
}

/// Views a range or multirange as multirange text (a range is wrapped as a
/// one-element multirange), for operators that accept either.
fn as_multirange_coerce<'a>(
    d: &Datum<'a>,
    arena: &'a Arena,
) -> Result<(&'a str, RangeKind), SqlError> {
    match d {
        Datum::Multirange { text, kind } => Ok((text, *kind)),
        Datum::Range { text, kind } => {
            Ok((range::multirange_from_range(text, *kind, arena)?, *kind))
        }
        other => Err(super::operand_type_mismatch(other)),
    }
}

/// Multirange set operators returning a multirange: `+` (union), `-`
/// (difference), `*` (intersection). Both operands must be multiranges of the
/// same subtype.
pub(crate) fn multirange_setop<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let (lt, lk) = as_multirange(&l)?;
    let (rt, rk) = as_multirange(&r)?;
    if lk != rk {
        return Err(range_mismatch());
    }
    let text = match operator {
        BinaryOp::Add => range::multirange_union(lt, rt, lk, arena)?,
        BinaryOp::Sub => range::multirange_difference(lt, rt, lk, arena)?,
        BinaryOp::Mul => range::multirange_intersect(lt, rt, lk, arena)?,
        _ => return Err(super::operand_type_mismatch(&l)),
    };
    Ok(Datum::Multirange { text, kind: lk })
}

/// Multirange predicate operators. Cross range/multirange forms are normalized
/// to multiranges at this boundary; element containment remains asymmetric.
pub(crate) fn multirange_op<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    use BinaryOp::{Adjacent, ContainedBy, Contains, NotLeftOf, NotRightOf, Overlaps, Shl, Shr};
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    match operator {
        Contains => multirange_contains(l, r, arena),
        ContainedBy => multirange_contains(r, l, arena),
        Overlaps => {
            let (lt, lk) = as_multirange_coerce(&l, arena)?;
            let (rt, rk) = as_multirange_coerce(&r, arena)?;
            if lk != rk {
                return Err(range_mismatch());
            }
            Ok(Datum::Bool(range::multirange_overlaps(lt, rt, lk)?))
        }
        Shl | Shr | NotRightOf | NotLeftOf | Adjacent => {
            let (lt, lk) = as_multirange_coerce(&l, arena)?;
            let (rt, rk) = as_multirange_coerce(&r, arena)?;
            if lk != rk {
                return Err(range_mismatch());
            }
            let predicate = match operator {
                Shl => range::MultirangePosition::Before,
                Shr => range::MultirangePosition::After,
                NotRightOf => range::MultirangePosition::NotRightOf,
                NotLeftOf => range::MultirangePosition::NotLeftOf,
                Adjacent => range::MultirangePosition::Adjacent,
                _ => unreachable!(),
            };
            Ok(Datum::Bool(range::multirange_position(
                lt, rt, lk, predicate,
            )?))
        }
        _ => Err(super::operand_type_mismatch(&l)),
    }
}

/// Whether `container` (a multirange) holds `contained` — a multirange, a range,
/// or a bare element.
fn multirange_contains<'a>(
    container: Datum<'a>,
    contained: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let (ct, ck) = as_multirange_coerce(&container, arena)?;
    let held = match contained {
        Datum::Multirange { text, kind } => {
            if kind != ck {
                return Err(range_mismatch());
            }
            range::multirange_contains_multirange(ct, text, ck, arena)?
        }
        Datum::Range { text, kind } => {
            if kind != ck {
                return Err(range_mismatch());
            }
            let mr = range::multirange_from_range(text, ck, arena)?;
            range::multirange_contains_multirange(ct, mr, ck, arena)?
        }
        element => {
            let element_text = arena.alloc_str_display(element).map_err(|_| arena_full())?;
            range::multirange_contains_elem(ct, ck, element_text)?
        }
    };
    Ok(Datum::Bool(held))
}

/// Integer bitwise operators (`& | # << >>`). Both operands must be integers.
pub(crate) fn bitwise<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
) -> Result<Datum<'a>, SqlError> {
    use BinaryOp::*;
    let int = |d: &Datum| -> Result<i64, SqlError> {
        match d {
            Datum::Int2(v) => Ok(i64::from(*v)),
            Datum::Int4(v) => Ok(i64::from(*v)),
            Datum::Int8(v) => Ok(*v),
            other => Err(super::operand_type_mismatch(other)),
        }
    };
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let (a, b) = (int(&l)?, int(&r)?);
    let v = match operator {
        BitAnd => a & b,
        BitOr => a | b,
        BitXor => a ^ b,
        Shl => a << (b & 63),
        Shr => a >> (b & 63),
        _ => unreachable!("bitwise only"),
    };
    let width = |d: &Datum| match d {
        Datum::Int2(_) => 2u8,
        Datum::Int4(_) => 4,
        _ => 8,
    };
    // A shift keeps its left operand's type (`1::int2 << 15` is smallint
    // -32768, truncating silently); the pairwise operators follow the wider
    // operand. Truncation, not overflow: PostgreSQL's C-level bit operators.
    let out_width = match operator {
        Shl | Shr => width(&l),
        _ => width(&l).max(width(&r)),
    };
    Ok(match out_width {
        2 => Datum::Int2(v as i16),
        4 => Datum::Int4(v as i32),
        _ => Datum::Int8(v),
    })
}

pub(crate) fn unary<'a>(
    operator: UnaryOp,
    v: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    match (operator, v) {
        (_, Datum::Null) => Ok(Datum::Null),
        // ~bit flips every bit, preserving length and type.
        (UnaryOp::BitNot, Datum::Bit { bits, varying }) => {
            let out = arena
                .alloc_slice_with(bits.len(), |i| {
                    if bits.as_bytes()[i] == b'1' {
                        b'0'
                    } else {
                        b'1'
                    }
                })
                .map_err(|_| arena_full())?;
            Ok(Datum::Bit {
                bits: unsafe { core::str::from_utf8_unchecked(out) },
                varying,
            })
        }
        (UnaryOp::Neg, Datum::Int2(x)) => x
            .checked_neg()
            .map(Datum::Int2)
            .ok_or_else(|| overflow("smallint")),
        (UnaryOp::Neg, Datum::Int4(x)) => x
            .checked_neg()
            .map(Datum::Int4)
            .ok_or_else(|| overflow("integer")),
        (UnaryOp::Neg, Datum::Int8(x)) => x
            .checked_neg()
            .map(Datum::Int8)
            .ok_or_else(|| overflow("bigint")),
        (UnaryOp::Neg, Datum::Float4(x)) => Ok(Datum::Float4(-x)),
        (UnaryOp::Neg, Datum::Float8(x)) => Ok(Datum::Float8(-x)),
        (UnaryOp::Neg, Datum::Numeric(n)) => Ok(Datum::Numeric(Numeric {
            // Negating zero stays positive (no negative zero).
            sign: if n.is_zero() {
                numeric::Sign::Pos
            } else {
                match n.sign {
                    numeric::Sign::Pos => numeric::Sign::Neg,
                    numeric::Sign::Neg => numeric::Sign::Pos,
                    numeric::Sign::PosInf => numeric::Sign::NegInf,
                    numeric::Sign::NegInf => numeric::Sign::PosInf,
                    numeric::Sign::NaN => numeric::Sign::NaN,
                }
            },
            ..n
        })),
        (UnaryOp::Neg, Datum::Interval(interval)) => Ok(Datum::Interval(
            match datetime::interval_infinity_sign(interval) {
                1 => datetime::INTERVAL_NEG_INFINITY,
                -1 => datetime::INTERVAL_INFINITY,
                _ => Interval {
                    months: interval.months.checked_neg().ok_or_else(|| {
                        sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
                    })?,
                    days: interval.days.checked_neg().ok_or_else(|| {
                        sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
                    })?,
                    micros: interval.micros.checked_neg().ok_or_else(|| {
                        sql_err!(sqlstate::INTERVAL_FIELD_OVERFLOW, "interval out of range")
                    })?,
                },
            },
        )),
        (UnaryOp::Not, Datum::Bool(b)) => Ok(Datum::Bool(!b)),
        (UnaryOp::TextSearchNot, Datum::TsQuery(query)) => {
            crate::sql::full_text::not_query(query.as_str(), arena)
                .map(crate::sql::full_text::restore_query)
                .map(Datum::TsQuery)
        }
        (UnaryOp::BitNot, Datum::Int2(x)) => Ok(Datum::Int2(!x)),
        (UnaryOp::BitNot, Datum::Int4(x)) => Ok(Datum::Int4(!x)),
        (UnaryOp::BitNot, Datum::Int8(x)) => Ok(Datum::Int8(!x)),
        // ~inet inverts every address bit, preserving family and mask.
        (UnaryOp::BitNot, Datum::Inet(n) | Datum::Cidr(n)) => Ok(Datum::Inet(network_not(&n))),
        (UnaryOp::BitNot, Datum::Macaddr(mut bytes)) => {
            bytes.iter_mut().for_each(|byte| *byte = !*byte);
            Ok(Datum::Macaddr(bytes))
        }
        (UnaryOp::BitNot, Datum::Macaddr8(mut bytes)) => {
            bytes.iter_mut().for_each(|byte| *byte = !*byte);
            Ok(Datum::Macaddr8(bytes))
        }
        (UnaryOp::Neg, other) => Err(super::operand_type_mismatch(&other)),
        (UnaryOp::Not, other) => match super::boolean_argument(other, "NOT")? {
            Datum::Bool(b) => Ok(Datum::Bool(!b)),
            _ => Ok(Datum::Null),
        },
        (UnaryOp::BitNot, other) => Err(super::operand_type_mismatch(&other)),
        (UnaryOp::TextSearchNot, other) => Err(super::operand_type_mismatch(&other)),
        // The prefix arithmetic operators are evaluated through the functions
        // they compute, so a datum never reaches here wearing one.
        (UnaryOp::SquareRoot | UnaryOp::CubeRoot | UnaryOp::AbsoluteValue, _) => {
            unreachable!("prefix arithmetic operators evaluate through their function")
        }
    }
}

/// PostgreSQL's comparison between two row constructors (`(a,b) = (c,d)`,
/// `<`, …): three-valued and short-circuiting, unlike a record value
/// comparison ([`record_compare`]). Equality scans every pair — a definite inequality is `false`, an
/// all-equal row is `true`, and an otherwise-equal row with a NULL pair is
/// NULL. Ordering walks left to right — the first non-equal pair decides, and a
/// NULL pair reached before then yields NULL. The rows must have equal arity.
pub(crate) fn row_constructor_compare<'a>(
    operator: BinaryOp,
    a: &[RecordField<'a>],
    b: &[RecordField<'a>],
    catalog: Option<&dyn super::CatalogAccess>,
) -> Result<Datum<'a>, SqlError> {
    let field_ordering = |x: &Datum<'_>, y: &Datum<'_>, equality: bool| {
        if needs_catalog_order(x, y) {
            compare_datums_with_catalog(Collation::Default, catalog, x, y)
        } else {
            record_field_ordering(x, y, equality, &builtin_record_field_type_name)
        }
    };
    use BinaryOp::*;
    if a.len() != b.len() {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "unequal number of entries in row expressions"
        ));
    }
    match operator {
        Eq | NotEq => {
            let mut saw_null = false;
            for (x, y) in a.iter().zip(b) {
                if x.value.is_null() || y.value.is_null() {
                    saw_null = true;
                } else if !field_ordering(&x.value, &y.value, true)?.is_eq() {
                    return Ok(Datum::Bool(operator == NotEq));
                }
            }
            if saw_null {
                Ok(Datum::Null)
            } else {
                Ok(Datum::Bool(operator == Eq))
            }
        }
        _ => {
            for (x, y) in a.iter().zip(b) {
                if x.value.is_null() || y.value.is_null() {
                    return Ok(Datum::Null);
                }
                let ordering = field_ordering(&x.value, &y.value, false)?;
                if !ordering.is_eq() {
                    return Ok(Datum::Bool(match operator {
                        Lt | LtEq => ordering.is_lt(),
                        _ => ordering.is_gt(),
                    }));
                }
            }
            Ok(Datum::Bool(matches!(operator, LtEq | GtEq)))
        }
    }
}

/// PostgreSQL's comparison of two record values (`record_eq`, `record_lt`, …)
/// as opposed to a comparison between two row constructors: two NULL fields
/// are equal and a NULL field sorts after any value, so the result is never
/// NULL. Fields must have identical types, and records of different widths
/// are comparable only when an earlier field already decided the result.
pub(crate) fn record_compare<'a>(
    operator: BinaryOp,
    a: &[RecordField<'a>],
    b: &[RecordField<'a>],
    type_name: &dyn Fn(i32) -> Result<crate::util::StackStr<260>, SqlError>,
) -> Result<Datum<'a>, SqlError> {
    use BinaryOp::*;
    let ordering = record_ordering(a, b, matches!(operator, Eq | NotEq), type_name)?;
    Ok(Datum::Bool(match operator {
        Eq => ordering.is_eq(),
        NotEq => !ordering.is_eq(),
        Lt => ordering.is_lt(),
        LtEq => ordering.is_le(),
        Gt => ordering.is_gt(),
        GtEq => ordering.is_ge(),
        _ => unreachable!("record comparison received a non-comparison operator"),
    }))
}

/// The `record_cmp` order behind [`record_compare`]; `equality` selects the
/// error PostgreSQL reports for a field type without the needed operator.
fn record_ordering(
    a: &[RecordField<'_>],
    b: &[RecordField<'_>],
    equality: bool,
    type_name: &dyn Fn(i32) -> Result<crate::util::StackStr<260>, SqlError>,
) -> Result<core::cmp::Ordering, SqlError> {
    let mut ordering = core::cmp::Ordering::Equal;
    for (column, (x, y)) in a.iter().zip(b).enumerate() {
        check_record_field_types(x.type_oid, y.type_oid, column, equality, type_name)?;
        ordering = match (x.value.is_null(), y.value.is_null()) {
            (true, true) => core::cmp::Ordering::Equal,
            (true, false) => core::cmp::Ordering::Greater,
            (false, true) => core::cmp::Ordering::Less,
            (false, false) => record_field_ordering(&x.value, &y.value, equality, type_name)?,
        };
        if !ordering.is_eq() {
            break;
        }
    }
    if ordering.is_eq() && a.len() != b.len() {
        return Err(sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "cannot compare record types with different numbers of columns"
        ));
    }
    Ok(ordering)
}

/// The per-column type check of `record_eq`/`record_cmp`: both records'
/// column `column` (zero-based) must have one type, and that type needs the
/// operator; `equality` selects which operator the error names.
pub(crate) fn check_record_field_types(
    left: i32,
    right: i32,
    column: usize,
    equality: bool,
    type_name: &dyn Fn(i32) -> Result<crate::util::StackStr<260>, SqlError>,
) -> Result<(), SqlError> {
    if left != right && left != 0 && right != 0 {
        return Err(sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "cannot compare dissimilar column types {} and {} at record column {}",
            type_name(left)?.as_str(),
            type_name(right)?.as_str(),
            column + 1
        ));
    }
    if left == crate::sql::types::oid::UNKNOWN {
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "could not identify {} for type unknown",
            if equality {
                "an equality operator"
            } else {
                "a comparison function"
            }
        ));
    }
    Ok(())
}

/// Orders two non-NULL field values; nested records use the record operators.
fn record_field_ordering(
    x: &Datum<'_>,
    y: &Datum<'_>,
    equality: bool,
    type_name: &dyn Fn(i32) -> Result<crate::util::StackStr<260>, SqlError>,
) -> Result<core::cmp::Ordering, SqlError> {
    match (x, y) {
        (
            Datum::Record(a) | Datum::Composite { fields: a, .. },
            Datum::Record(b) | Datum::Composite { fields: b, .. },
        ) => record_ordering(a, b, equality, type_name),
        _ => compare_datums(x, y),
    }
}

/// Names a built-in record field type for an error raised without catalog
/// access.
pub(crate) fn builtin_record_field_type_name(
    type_oid: i32,
) -> Result<crate::util::StackStr<260>, SqlError> {
    crate::sql::exec::builtin_type_name_fixed(type_oid)
        .ok_or_else(|| sql_err!(sqlstate::UNDEFINED_OBJECT, "type identity is unavailable"))
}

/// SQL equality as the membership tests need it: three-valued, returning
/// `None` for unknown. Record members compare as record values, so their NULL
/// fields equal each other; row-constructor lists compare field by field
/// before reaching here.
pub(crate) fn membership_eq<'a>(
    l: &Datum<'a>,
    r: &Datum<'a>,
    catalog: Option<&dyn super::CatalogAccess>,
) -> Result<Option<bool>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(None);
    }
    if needs_catalog_order(l, r) {
        return Ok(Some(
            compare_datums_with_catalog(Collation::Default, catalog, l, r)?.is_eq(),
        ));
    }
    if let (
        Datum::Composite { fields: a, .. },
        Datum::Record(b) | Datum::Composite { fields: b, .. },
    )
    | (Datum::Record(a), Datum::Composite { fields: b, .. }) = (l, r)
    {
        return Ok(
            match record_compare(BinaryOp::Eq, a, b, &builtin_record_field_type_name)? {
                Datum::Bool(equal) => Some(equal),
                _ => None,
            },
        );
    }
    Ok(Some(compare_datums(l, r)?.is_eq()))
}

// --- network address operators ---------------------------------------------

use crate::sql::net::NetAddr;

/// Whether the first `bits` bits of two 16-byte addresses are equal.
fn bits_prefix_eq(a: &[u8; 16], b: &[u8; 16], bits: u8) -> bool {
    let full = (bits / 8) as usize;
    if a[..full] != b[..full] {
        return false;
    }
    let rem = bits % 8;
    if rem == 0 {
        return true;
    }
    let mask = 0xffu8 << (8 - rem);
    (a[full] & mask) == (b[full] & mask)
}

/// Whether network `sup` contains address `sub` (same family, `sup` is the
/// same size or larger, and they agree on `sup`'s masked prefix).
fn net_contains(sup: &NetAddr, sub: &NetAddr) -> bool {
    sup.family() == sub.family()
        && sup.bits() <= sub.bits()
        && bits_prefix_eq(sup.addr(), sub.addr(), sup.bits())
}

/// The network containment/overlap predicates (`<<`, `>>`, `<<=`, `>>=`, `&&`).
pub(crate) fn network_relop(operator: BinaryOp, l: &NetAddr, r: &NetAddr) -> bool {
    use BinaryOp::*;
    match operator {
        Shl => net_contains(r, l) && r.bits() < l.bits(),
        Shr => net_contains(l, r) && l.bits() < r.bits(),
        NetContainedEq => net_contains(r, l),
        NetContainsEq => net_contains(l, r),
        Overlaps => net_contains(l, r) || net_contains(r, l),
        _ => unreachable!("non-network operator routed to network_relop"),
    }
}

/// `inet & inet` / `inet | inet`: bytewise over the address, result mask the
/// larger of the two. Different families are an error.
pub(crate) fn network_bitwise(
    operator: BinaryOp,
    l: &NetAddr,
    r: &NetAddr,
) -> Result<NetAddr, SqlError> {
    if l.family() != r.family() {
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "cannot AND/OR inet values of different sizes"
        ));
    }
    let mut addr = [0; 16];
    for ((out, left), right) in addr.iter_mut().zip(l.addr()).zip(r.addr()) {
        *out = match operator {
            BinaryOp::BitAnd => *left & *right,
            BinaryOp::BitOr => *left | *right,
            _ => unreachable!("non-bitwise operator routed to network_bitwise"),
        };
    }
    NetAddr::new(l.family(), l.bits().max(r.bits()), addr).ok_or_else(|| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "network operator produced invalid address"
        )
    })
}

/// `~inet`: invert every address bit (over the family's byte width).
pub(crate) fn network_not(n: &NetAddr) -> NetAddr {
    let mut addr = *n.addr();
    for byte in addr[..n.addr_len()].iter_mut() {
        *byte = !*byte;
    }
    NetAddr::new(n.family(), n.bits(), addr).expect("network complement preserves invariants")
}

/// Adds a signed delta to an address (big-endian over the family width),
/// preserving the mask. `None` on overflow past the family's range.
pub(crate) fn addr_offset(n: &NetAddr, delta: i64) -> Option<NetAddr> {
    let len = n.addr_len();
    let mut addr = *n.addr();
    let magnitude = delta.unsigned_abs();
    if delta >= 0 {
        let mut carry = magnitude;
        for byte in addr[..len].iter_mut().rev() {
            let sum = u64::from(*byte) + (carry & 0xff);
            *byte = sum as u8;
            carry = (carry >> 8) + (sum >> 8);
        }
        if carry != 0 {
            return None;
        }
    } else {
        let mut borrow = magnitude;
        for byte in addr[..len].iter_mut().rev() {
            let sub = i64::from(*byte) - (borrow & 0xff) as i64;
            if sub < 0 {
                *byte = (sub + 256) as u8;
                borrow = (borrow >> 8) + 1;
            } else {
                *byte = sub as u8;
                borrow >>= 8;
            }
        }
        if borrow != 0 {
            return None;
        }
    }
    NetAddr::new(n.family(), n.bits(), addr)
}

/// `inet - inet`: the signed distance between two addresses as int8. Both must
/// be the same family; a v6 distance beyond int8 overflows loudly.
pub(crate) fn network_distance(l: &NetAddr, r: &NetAddr) -> Result<i64, SqlError> {
    if l.family() != r.family() {
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "cannot subtract inet values of different sizes"
        ));
    }
    let len = l.addr_len();
    let mut result: i64 = 0;
    for i in 0..len {
        let diff = i64::from(l.addr()[i]) - i64::from(r.addr()[i]);
        result = result
            .checked_mul(256)
            .and_then(|v| v.checked_add(diff))
            .ok_or_else(|| sql_err!(sqlstate::NUMERIC_OUT_OF_RANGE, "result is out of range"))?;
    }
    Ok(result)
}

/// Dispatches a binary network operator, given at least one network operand.
fn network_op<'a>(operator: BinaryOp, l: Datum<'a>, r: Datum<'a>) -> Result<Datum<'a>, SqlError> {
    use BinaryOp::*;
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let net = |d: &Datum| match d {
        Datum::Inet(n) | Datum::Cidr(n) => Some(*n),
        _ => None,
    };
    match operator {
        Shl | Shr | NetContainedEq | NetContainsEq | Overlaps => {
            let (Some(a), Some(b)) = (net(&l), net(&r)) else {
                return Err(net_operand_error(operator, &l, &r));
            };
            Ok(Datum::Bool(network_relop(operator, &a, &b)))
        }
        BitAnd | BitOr => {
            let (Some(a), Some(b)) = (net(&l), net(&r)) else {
                return Err(net_operand_error(operator, &l, &r));
            };
            Ok(Datum::Inet(network_bitwise(operator, &a, &b)?))
        }
        Add | Sub => {
            match (net(&l), net(&r)) {
                // inet - inet -> int8 distance.
                (Some(a), Some(b)) if operator == Sub => Ok(Datum::Int8(network_distance(&a, &b)?)),
                // inet ± integer.
                (Some(a), None) => {
                    let delta = as_i64(&r).ok_or_else(|| net_operand_error(operator, &l, &r))?;
                    let signed = if operator == Sub {
                        delta.checked_neg().ok_or_else(|| {
                            sql_err!(sqlstate::NUMERIC_OUT_OF_RANGE, "result is out of range")
                        })?
                    } else {
                        delta
                    };
                    addr_offset(&a, signed).map(Datum::Inet).ok_or_else(|| {
                        sql_err!(sqlstate::NUMERIC_OUT_OF_RANGE, "result is out of range")
                    })
                }
                // integer + inet.
                (None, Some(b)) if operator == Add => {
                    let delta = as_i64(&l).ok_or_else(|| net_operand_error(operator, &l, &r))?;
                    addr_offset(&b, delta).map(Datum::Inet).ok_or_else(|| {
                        sql_err!(sqlstate::NUMERIC_OUT_OF_RANGE, "result is out of range")
                    })
                }
                _ => Err(net_operand_error(operator, &l, &r)),
            }
        }
        _ => Err(net_operand_error(operator, &l, &r)),
    }
}

/// The "operator does not exist" error for an unsupported network operand pair.
fn net_operand_error(operator: BinaryOp, l: &Datum, r: &Datum) -> SqlError {
    sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "operator does not exist: {} {} {}",
        type_name_of(l),
        operator.operator_name().unwrap_or("?"),
        type_name_of(r)
    )
}

/// Whether a datum is an `inet` or `cidr`.
fn is_network(d: &Datum) -> bool {
    matches!(d, Datum::Inet(_) | Datum::Cidr(_))
}

fn is_mac(d: &Datum) -> bool {
    matches!(d, Datum::Macaddr(_) | Datum::Macaddr8(_))
}

fn mac_bitwise<'a>(operator: BinaryOp, l: Datum<'a>, r: Datum<'a>) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    let apply = |left: u8, right: u8| match operator {
        BinaryOp::BitAnd => left & right,
        BinaryOp::BitOr => left | right,
        _ => unreachable!("non-bitwise operator routed to mac_bitwise"),
    };
    match (l, r) {
        (Datum::Macaddr(mut left), Datum::Macaddr(right)) => {
            for (left, right) in left.iter_mut().zip(right) {
                *left = apply(*left, right);
            }
            Ok(Datum::Macaddr(left))
        }
        (Datum::Macaddr8(mut left), Datum::Macaddr8(right)) => {
            for (left, right) in left.iter_mut().zip(right) {
                *left = apply(*left, right);
            }
            Ok(Datum::Macaddr8(left))
        }
        (left, right) => Err(net_operand_error(operator, &left, &right)),
    }
}

/// Internal catalog characters coerce to text for a typed text comparison.
/// Unknown literals instead resolve to the character overload.
pub(crate) fn coerce_comparison_text<'a>(
    mut left: Datum<'a>,
    mut right: Datum<'a>,
    left_unknown: bool,
    right_unknown: bool,
    arena: &'a Arena,
) -> Result<(Datum<'a>, Datum<'a>), SqlError> {
    if (matches!(left, Datum::Char(_))
        && !right_unknown
        && matches!(right, Datum::Text(_) | Datum::Bpchar(_)))
        || (matches!(right, Datum::Char(_))
            && !left_unknown
            && matches!(left, Datum::Text(_) | Datum::Bpchar(_)))
    {
        left = cast_to(left, ColType::Text, arena)?;
        right = cast_to(right, ColType::Text, arena)?;
    }
    Ok((left, right))
}

pub(crate) fn binary<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    l_unknown: bool,
    r_unknown: bool,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    use BinaryOp::*;
    let (mut l, mut r) = (l, r);
    // Every range and multirange operator has a variant taking the same type
    // on both sides, so PostgreSQL reads an untyped operand as the other
    // operand's type (`int4range @> '[2,3)'` compares two ranges).
    if r_unknown && matches!(r, Datum::Text(_)) {
        match l {
            Datum::Range { kind, .. } => r = cast_to(r, ColType::Range(kind), arena)?,
            Datum::Multirange { kind, .. } => r = cast_to(r, ColType::Multirange(kind), arena)?,
            _ => {}
        }
    }
    if l_unknown && matches!(l, Datum::Text(_)) {
        match r {
            Datum::Range { kind, .. } => l = cast_to(l, ColType::Range(kind), arena)?,
            Datum::Multirange { kind, .. } => l = cast_to(l, ColType::Multirange(kind), arena)?,
            _ => {}
        }
    }
    // One unknown string beside a built-in scalar takes the input type of the
    // operator PostgreSQL's candidate selection chooses (`numeric * '2'`,
    // `interval * '2'`, `now() - '1 day'`).
    if let Some(name) = operator.operator_name()
        && l_unknown != r_unknown
    {
        let (unknown, peer, unknown_left) = if l_unknown {
            (l, r, true)
        } else {
            (r, l, false)
        };
        let peer_oid = peer.type_oid();
        if matches!(unknown, Datum::Text(_))
            && !peer.is_null()
            && ColType::from_oid(peer_oid).is_some_and(|ctype| {
                !matches!(
                    ctype,
                    ColType::Geometry(_)
                        | ColType::Range(_)
                        | ColType::Multirange(_)
                        | ColType::Enum(_)
                        | ColType::Composite(_)
                        | ColType::Record
                )
            })
        {
            let (left_oid, right_oid) = if unknown_left {
                (crate::sql::types::oid::UNKNOWN, peer_oid)
            } else {
                (peer_oid, crate::sql::types::oid::UNKNOWN)
            };
            if let Some((Some(left_input), Some(right_input))) =
                crate::sql::catalog::builtin_operator_input_oids(
                    name,
                    Some(left_oid),
                    Some(right_oid),
                )
            {
                let target = if unknown_left {
                    left_input
                } else {
                    right_input
                };
                if target != crate::sql::types::oid::TEXT
                    && target != crate::sql::types::oid::ANYARRAY
                    && !crate::sql::catalog::is_polymorphic_pseudo_type(target)
                    && let Some(target) = ColType::from_oid(target)
                {
                    let cast = cast_to(unknown, target, arena)?;
                    if unknown_left {
                        l = cast;
                    } else {
                        r = cast;
                    }
                }
            }
        }
    }
    if let Some(name) = operator.operator_name() {
        if l_unknown
            && matches!(l, Datum::Text(_))
            && let Datum::Geometry { kind, .. } = r
            && super::funcs::geometry::unknown_operand_is_ambiguous(name, kind, true)
        {
            return Err(sql_err!(
                sqlstate::AMBIGUOUS_FUNCTION,
                "operator is not unique: unknown {} {}",
                name,
                kind.name()
            ));
        }
        if r_unknown
            && matches!(r, Datum::Text(_))
            && let Datum::Geometry { kind, .. } = l
            && super::funcs::geometry::unknown_operand_is_ambiguous(name, kind, false)
        {
            return Err(sql_err!(
                sqlstate::AMBIGUOUS_FUNCTION,
                "operator is not unique: {} {} unknown",
                kind.name(),
                name
            ));
        }
    }
    if l_unknown
        && matches!(l, Datum::Text(_))
        && let Datum::Geometry { kind, .. } = r
        && let Some(target) = operator
            .operator_name()
            .and_then(|name| super::funcs::geometry::unknown_operand_kind(name, kind, true))
    {
        l = cast_to(l, ColType::Geometry(target), arena)?;
    }
    if r_unknown
        && matches!(r, Datum::Text(_))
        && let Datum::Geometry { kind, .. } = l
        && let Some(target) = operator
            .operator_name()
            .and_then(|name| super::funcs::geometry::unknown_operand_kind(name, kind, false))
    {
        r = cast_to(r, ColType::Geometry(target), arena)?;
    }
    // Network relationship and bitwise operators have network arguments on
    // both sides. Resolve an unknown string from the typed peer before
    // overload dispatch, just as scalar comparison does. Arithmetic is
    // intentionally excluded because `inet`/integer and `inet`/`inet`
    // overloads do not have one homogeneous peer type.
    if matches!(
        operator,
        Shl | Shr | NetContainedEq | NetContainsEq | Overlaps | BitAnd | BitOr
    ) {
        if l_unknown && is_network(&r) {
            l = coerce_unknown(l, &r)?;
        }
        if r_unknown && is_network(&l) {
            r = coerce_unknown(r, &l)?;
        }
    }
    // Range comparison, set, overlap, and positional operators have the same
    // range family on both sides. Their unknown literal therefore takes the
    // peer's concrete range type before dispatch. Containment is asymmetric:
    // only an unknown container is unambiguously a range, while an unknown
    // contained value can instead be the range's scalar element.
    let range_type = |datum: &Datum| match datum {
        Datum::Range { kind, .. } => Some(ColType::Range(*kind)),
        Datum::Multirange { kind, .. } => Some(ColType::Multirange(*kind)),
        _ => None,
    };
    let homogeneous_range = matches!(
        operator,
        Eq | NotEq
            | Lt
            | LtEq
            | Gt
            | GtEq
            | Add
            | Sub
            | Mul
            | Overlaps
            | Shl
            | Shr
            | NotRightOf
            | NotLeftOf
            | Adjacent
    );
    if l_unknown
        && (homogeneous_range || operator == Contains)
        && let Some(target) = range_type(&r)
    {
        l = cast_to(l, target, arena)?;
    }
    if r_unknown
        && (homogeneous_range || operator == ContainedBy)
        && let Some(target) = range_type(&l)
    {
        r = cast_to(r, target, arena)?;
    }
    if operator == BinaryOp::Pow {
        if l_unknown && matches!(l, Datum::Text(_)) {
            let target = if matches!(r, Datum::Numeric(_)) {
                ColType::Numeric
            } else {
                ColType::Float8
            };
            l = cast_to(l, target, arena)?;
        }
        if r_unknown && matches!(r, Datum::Text(_)) {
            let target = if matches!(l, Datum::Numeric(_)) {
                ColType::Numeric
            } else {
                ColType::Float8
            };
            r = cast_to(r, target, arena)?;
        }
    }
    if (matches!(l, Datum::Geometry { .. }) || matches!(r, Datum::Geometry { .. }))
        && let Some(name) = operator.operator_name()
    {
        let argument_oids = [l.type_oid(), r.type_oid()];
        if let Some(result) = super::funcs::geometry::operator(name, &[l, r], &argument_oids, arena)
        {
            return result;
        }
    }
    match operator {
        And | Or => logic(operator, l, r),
        Concat => match (l, r) {
            (Datum::TsVector(left), Datum::TsVector(right)) => {
                crate::sql::full_text::concat_vectors(left.as_str(), right.as_str(), arena)
                    .map(crate::sql::full_text::restore_vector)
                    .map(Datum::TsVector)
            }
            (Datum::TsQuery(left), Datum::TsQuery(right)) => {
                crate::sql::full_text::concat_queries(left.as_str(), right.as_str(), arena)
                    .map(crate::sql::full_text::restore_query)
                    .map(Datum::TsQuery)
            }
            (Datum::Bytea(left), Datum::Bytea(right)) => {
                let out = arena
                    .alloc_slice_with(left.len() + right.len(), |index| {
                        if index < left.len() {
                            left[index]
                        } else {
                            right[index - left.len()]
                        }
                    })
                    .map_err(|_| arena_full())?;
                Ok(Datum::Bytea(out))
            }
            (Datum::Bit { .. }, _) | (_, Datum::Bit { .. }) => bit_concat(l, r, arena),
            // jsonb || jsonb: object merge (right wins), array concat, else
            // wrap-and-concat. (Plain json has no `||` operator in PostgreSQL,
            // but our `Datum::Json` carries a `jsonb` flag; concat applies only
            // to the jsonb form.)
            (Datum::Json { jsonb: true, .. }, _) | (_, Datum::Json { jsonb: true, .. }) => {
                jsonb_concat(l, r, arena)
            }
            _ => concat(l, r, l_unknown, r_unknown, arena),
        },
        TextSearchMatch | TextSearchMatchAlias => {
            if l.is_null() || r.is_null() {
                return Ok(Datum::Null);
            }
            if matches!(l, Datum::Json { jsonb: true, .. }) {
                return jsonpath_operator(l, r, true, arena);
            }
            let (vector, query) = match (l, r) {
                (Datum::TsVector(vector), Datum::TsQuery(query))
                | (Datum::TsQuery(query), Datum::TsVector(vector)) => {
                    (vector.as_str(), query.as_str())
                }
                (Datum::Text(_), Datum::TsQuery(_)) | (Datum::TsQuery(_), Datum::Text(_)) => {
                    // The evaluator parses the text with the session's
                    // configuration before it reaches this operator.
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "text @@ tsquery reached the operator without a text search configuration"
                    ));
                }
                (left, right) => {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "operator does not exist: {} @@ {}",
                        type_name_of(&left),
                        type_name_of(&right)
                    ));
                }
            };
            crate::sql::full_text::matches(vector, query, arena).map(Datum::Bool)
        }
        TextSearchPhrase => match (l, r) {
            (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
            (Datum::TsQuery(left), Datum::TsQuery(right)) => {
                crate::sql::full_text::phrase_queries(left.as_str(), right.as_str(), arena)
                    .map(crate::sql::full_text::restore_query)
                    .map(Datum::TsQuery)
            }
            (left, right) => Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "operator does not exist: {} <-> {}",
                type_name_of(&left),
                type_name_of(&right)
            )),
        },
        Eq | NotEq | Lt | LtEq | Gt | GtEq
            if matches!(l, Datum::Array { .. }) || matches!(r, Datum::Array { .. }) =>
        {
            let l = coerce_unknown_array(l, &r, arena)?;
            let r = coerce_unknown_array(r, &l, arena)?;
            compare(operator, l, r, false, false)
        }
        Eq | NotEq | Lt | LtEq | Gt | GtEq
            if (l_unknown && matches!(r, Datum::Json { jsonb: true, .. }))
                || (r_unknown && matches!(l, Datum::Json { jsonb: true, .. })) =>
        {
            let l = if l_unknown {
                cast_to(l, ColType::Jsonb, arena)?
            } else {
                l
            };
            let r = if r_unknown {
                cast_to(r, ColType::Jsonb, arena)?
            } else {
                r
            };
            compare(operator, l, r, false, false)
        }
        PatternLt | PatternLtEq | PatternGt | PatternGtEq => {
            let comparison = match operator {
                PatternLt => Lt,
                PatternLtEq => LtEq,
                PatternGt => Gt,
                PatternGtEq => GtEq,
                _ => unreachable!(),
            };
            compare(comparison, l, r, l_unknown, r_unknown)
        }
        StartsWith => {
            if l.is_null() || r.is_null() {
                return Ok(Datum::Null);
            }
            let left = cast_to_text(l, arena)?;
            let right = cast_to_text(r, arena)?;
            Ok(Datum::Bool(left.starts_with(right)))
        }
        Eq | NotEq | Lt | LtEq | Gt | GtEq => match (l, r) {
            (Datum::Range { .. }, _) | (_, Datum::Range { .. }) => compare_ranges(operator, l, r),
            (Datum::Bit { .. }, _) | (_, Datum::Bit { .. }) => compare_bits(operator, l, r),
            // Record values compare with record_eq/record_cmp; comparisons
            // between two row constructors use `row_constructor_compare`.
            (
                Datum::Composite { fields: a, .. },
                Datum::Record(b) | Datum::Composite { fields: b, .. },
            ) => record_compare(operator, a, b, &builtin_record_field_type_name),
            _ => compare(operator, l, r, l_unknown, r_unknown),
        },
        Add | Sub
            if matches!(
                l,
                Datum::Array {
                    element: crate::sql::types::ArrElem::AclItem,
                    ..
                }
            ) =>
        {
            Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "{} is no longer supported",
                if operator == Add {
                    "aclinsert"
                } else {
                    "aclremove"
                }
            ))
        }
        // `jsonb - text`/`text[]`/`integer` deletes a key, keys, or an element.
        Sub if matches!(l, Datum::Json { jsonb: true, .. }) => jsonb_delete(l, r, arena),
        Add | Sub if is_network(&l) || is_network(&r) => network_op(operator, l, r),
        Add | Sub | Mul | Div | Mod => match (l, r) {
            (Datum::Multirange { .. }, _) | (_, Datum::Multirange { .. }) => {
                multirange_setop(operator, l, r, arena)
            }
            (Datum::Range { .. }, _) | (_, Datum::Range { .. }) => {
                range_setop(operator, l, r, arena)
            }
            _ => arithmetic(operator, l, r, l_unknown, r_unknown, arena),
        },
        JsonGet | JsonGetText => json_get(l, r, operator == JsonGetText, arena),
        JsonPath | JsonPathText => json_path(l, r, operator == JsonPathText, arena),
        JsonDeletePath => jsonb_delete_path(l, r, arena),
        JsonExists | JsonExistsAny | JsonExistsAll => json_exists(operator, l, r, arena),
        JsonPathExists => jsonpath_operator(l, r, false, arena),
        Shl | Shr if is_network(&l) || is_network(&r) => network_op(operator, l, r),
        Shl | Shr => match (l, r) {
            (Datum::Multirange { .. }, _) | (_, Datum::Multirange { .. }) => {
                multirange_op(operator, l, r, arena)
            }
            (Datum::Range { .. }, _) | (_, Datum::Range { .. }) => range_op(operator, l, r, arena),
            (Datum::Bit { .. }, _) => bit_shift(operator, l, r, arena),
            _ => bitwise(operator, l, r),
        },
        NetContainedEq | NetContainsEq => network_op(operator, l, r),
        BitAnd | BitOr if is_network(&l) || is_network(&r) => network_op(operator, l, r),
        BitAnd | BitOr if is_mac(&l) || is_mac(&r) => mac_bitwise(operator, l, r),
        BitAnd | BitOr | BitXor => match (l, r) {
            (Datum::Bit { .. }, _) | (_, Datum::Bit { .. }) => bit_bitwise(operator, l, r, arena),
            _ => bitwise(operator, l, r),
        },
        // `inet && inet` overlap.
        Overlaps if is_network(&l) || is_network(&r) => network_op(operator, l, r),
        Contains
            if matches!(
                l,
                Datum::Array {
                    element: crate::sql::types::ArrElem::AclItem,
                    ..
                }
            ) =>
        {
            acl_contains(l, r)
        }
        // Array containment/overlap: `@>` `<@` `&&` over two arrays.
        Contains | ContainedBy | Overlaps
            if matches!(l, Datum::Array { .. }) || matches!(r, Datum::Array { .. }) =>
        {
            let l = coerce_unknown_array(l, &r, arena)?;
            let r = coerce_unknown_array(r, &l, arena)?;
            array_set_op(operator, l, r, None)
        }
        Contains | ContainedBy | Overlaps | NotLeftOf | NotRightOf | Adjacent
            if matches!(l, Datum::Multirange { .. }) || matches!(r, Datum::Multirange { .. }) =>
        {
            multirange_op(operator, l, r, arena)
        }
        // `jsonb @> jsonb` / `jsonb <@ jsonb` deep containment.
        Contains | ContainedBy
            if matches!(l, Datum::Json { .. }) || matches!(r, Datum::Json { .. }) =>
        {
            jsonb_contains(operator, l, r, l_unknown, r_unknown, arena)
        }
        Overlaps if matches!(l, Datum::TsQuery(_)) || matches!(r, Datum::TsQuery(_)) => {
            match (l, r) {
                (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
                (Datum::TsQuery(left), Datum::TsQuery(right)) => {
                    crate::sql::full_text::and_queries(left.as_str(), right.as_str(), arena)
                        .map(crate::sql::full_text::restore_query)
                        .map(Datum::TsQuery)
                }
                _ => unreachable!("tsquery overlap guard"),
            }
        }
        Contains | ContainedBy
            if matches!(l, Datum::TsQuery(_)) || matches!(r, Datum::TsQuery(_)) =>
        {
            match (l, r) {
                (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
                (Datum::TsQuery(left), Datum::TsQuery(right)) => {
                    let contains = if operator == Contains {
                        crate::sql::full_text::query_contains(left.as_str(), right.as_str(), arena)?
                    } else {
                        crate::sql::full_text::query_contains(right.as_str(), left.as_str(), arena)?
                    };
                    Ok(Datum::Bool(contains))
                }
                _ => unreachable!("tsquery containment guard"),
            }
        }
        Contains | ContainedBy | Overlaps | NotLeftOf | NotRightOf | Adjacent => {
            range_op(operator, l, r, arena)
        }
        Same | Below | Above | NotAbove | NotBelow | BelowPoint | AbovePoint => Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: {} {} {}",
            type_name_of(&l),
            operator.operator_name().unwrap_or("?"),
            type_name_of(&r)
        )),
        NotLike | NotILike | RegexNotMatch | RegexNotIMatch => {
            let positive = match operator {
                NotLike => Like,
                NotILike => ILike,
                RegexNotMatch => RegexMatch,
                _ => RegexIMatch,
            };
            match binary(positive, l, r, l_unknown, r_unknown, arena) {
                Ok(Datum::Bool(matched)) => Ok(Datum::Bool(!matched)),
                Err(error) if error.sqlstate == sqlstate::UNDEFINED_FUNCTION => Err(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator does not exist: {} {} {}",
                    type_name_of(&l),
                    operator.operator_name().unwrap_or("?"),
                    type_name_of(&r)
                )),
                other => other,
            }
        }
        // Only reached as the per-element operator of a quantified `~ ANY/ALL`.
        RegexMatch | RegexIMatch => match (l, r) {
            (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
            (
                Datum::Text(text) | Datum::Bpchar(text),
                Datum::Text(pattern) | Datum::Bpchar(pattern),
            ) => Ok(Datum::Bool(super::super::regex::regex_search(
                pattern,
                text,
                operator == RegexIMatch,
            )?)),
            _ => Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "operator does not exist: {} {} {}",
                type_name_of(&l),
                operator.operator_name().unwrap_or("?"),
                type_name_of(&r)
            )),
        },
        // Only reached as the per-element operator of a quantified `LIKE ANY/ALL`.
        Like | ILike => {
            if l.is_null() || r.is_null() {
                return Ok(Datum::Null);
            }
            if let (Datum::Bytea(text), Datum::Bytea(pattern)) = (l, r) {
                if operator == ILike {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "operator does not exist: bytea ~~* bytea"
                    ));
                }
                return Ok(Datum::Bool(super::pattern::like_match_bytes(
                    text,
                    pattern,
                    Some(b'\\'),
                )?));
            }
            let text = cast_to_text(l, arena)?;
            let pattern = cast_to_text(r, arena)?;
            Ok(Datum::Bool(like_match(
                text,
                pattern,
                operator == ILike,
                Some('\\'),
            )?))
        }
        Pow => {
            // PostgreSQL `^` stays numeric when an operand is numeric (and none
            // is float8); otherwise it is double-precision exponentiation.
            if l.is_null() || r.is_null() {
                return Ok(Datum::Null);
            }
            let any_numeric = matches!(l, Datum::Numeric(_)) || matches!(r, Datum::Numeric(_));
            let any_float = matches!(l, Datum::Float8(_)) || matches!(r, Datum::Float8(_));
            if any_numeric && !any_float {
                let a = datum_numeric("^", l, arena)?;
                let b = datum_numeric("^", r, arena)?;
                return Ok(Datum::Numeric(numeric::pow(&a, &b, arena)?));
            }
            let (a, b) = (datum_f64("^", l)?, datum_f64("^", r)?);
            if a < 0.0 && b.is_finite() && b.fract() != 0.0 {
                return Err(sql_err!(
                    sqlstate::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
                    "a negative number raised to a non-integer power yields a complex result"
                ));
            }
            if a == 0.0 && b < 0.0 {
                return Err(sql_err!(
                    sqlstate::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
                    "zero raised to a negative power is undefined"
                ));
            }
            let result = a.powf(b);
            if result.is_infinite() && a.is_finite() && b.is_finite() {
                return Err(sql_err!(
                    sqlstate::NUMERIC_OUT_OF_RANGE,
                    "value out of range: overflow"
                ));
            }
            if result == 0.0 && a != 0.0 && a.is_finite() && b.is_finite() {
                return Err(sql_err!(
                    sqlstate::NUMERIC_OUT_OF_RANGE,
                    "value out of range: underflow"
                ));
            }
            Ok(Datum::Float8(result))
        }
    }
}

/// SQL three-valued AND/OR.
pub(crate) fn logic<'a>(
    operator: BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
) -> Result<Datum<'a>, SqlError> {
    let as_bool = |d: &Datum| -> Result<Option<bool>, SqlError> {
        match d {
            Datum::Null => Ok(None),
            Datum::Bool(b) => Ok(Some(*b)),
            other => match super::boolean_argument(*other, "AND/OR")? {
                Datum::Bool(b) => Ok(Some(b)),
                _ => Ok(None),
            },
        }
    };
    let (a, b) = (as_bool(&l)?, as_bool(&r)?);
    let out = match (operator, a, b) {
        (BinaryOp::And, Some(false), _) | (BinaryOp::And, _, Some(false)) => Some(false),
        (BinaryOp::And, Some(true), Some(true)) => Some(true),
        (BinaryOp::And, _, _) => None,
        (BinaryOp::Or, Some(true), _) | (BinaryOp::Or, _, Some(true)) => Some(true),
        (BinaryOp::Or, Some(false), Some(false)) => Some(false),
        (BinaryOp::Or, _, _) => None,
        _ => unreachable!(),
    };
    Ok(out.map_or(Datum::Null, Datum::Bool))
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod hash_tests {
    use super::*;
    use crate::sql::types::Datum;

    fn h(d: Datum) -> u64 {
        hash_key(&[d], &[0])
    }

    #[test]
    fn pg_lsn_numeric_arithmetic_uses_the_dedicated_operator_family() {
        let mut budget = crate::mem::Budget::new(4096);
        let arena = Arena::new(&mut budget, "lsn arithmetic test", 2048).unwrap();
        let offset = Numeric::parse("1.5", &arena).unwrap();
        assert_eq!(
            arithmetic(
                BinaryOp::Add,
                Datum::PgLsn(16),
                Datum::Numeric(offset),
                false,
                false,
                &arena,
            )
            .unwrap(),
            Datum::PgLsn(18)
        );
        assert_eq!(
            arithmetic(
                BinaryOp::Sub,
                Datum::PgLsn(16),
                Datum::Numeric(offset),
                false,
                false,
                &arena,
            )
            .unwrap(),
            Datum::PgLsn(15)
        );
    }

    #[test]
    fn hash_agrees_with_equality() {
        // -0.0 and 0.0 are equal and must hash equal (float canonicalization).
        assert_eq!(h(Datum::Float8(0.0)), h(Datum::Float8(-0.0)));
        assert_eq!(h(Datum::Float4(0.0)), h(Datum::Float4(-0.0)));
        // Integer widths of the same value hash equal.
        assert_eq!(h(Datum::Int2(5)), h(Datum::Int4(5)));
        assert_eq!(h(Datum::Int4(5)), h(Datum::Int8(5)));
        // A blank-padded char equals its stripped form and the same text.
        assert_eq!(h(Datum::Bpchar("a")), h(Datum::Bpchar("a   ")));
        assert_eq!(h(Datum::Text("a")), h(Datum::Bpchar("a  ")));
        assert_eq!(
            h(Datum::TsQuery(crate::sql::full_text::restore_query("'a'"))),
            h(Datum::TsQuery(crate::sql::full_text::restore_query(
                "'a':*AB"
            ))),
        );
        // Distinct values differ (not required for correctness, but the point
        // of the index is that the common types separate).
        assert_ne!(h(Datum::Int4(5)), h(Datum::Int4(6)));
        assert_ne!(h(Datum::Text("a")), h(Datum::Text("b")));
        assert_ne!(h(Datum::Char(0)), h(Datum::Char(0xff)));
        // The load-bearing invariant, cross-checked against compare_datums:
        // equal values hash equal, so the index never misses a true collision.
        for (a, b) in [
            (Datum::Float8(0.0), Datum::Float8(-0.0)),
            (
                Datum::OidVector {
                    raw: &[9, 0, 0, 0],
                    lower_bound: 0,
                },
                Datum::OidVector {
                    raw: &[9, 0, 0, 0],
                    lower_bound: 8,
                },
            ),
            (Datum::Bpchar("a"), Datum::Bpchar("a  ")),
            (Datum::Text("a"), Datum::Bpchar("a ")),
            (
                Datum::TsQuery(crate::sql::full_text::restore_query("'a'")),
                Datum::TsQuery(crate::sql::full_text::restore_query("'a':*AB")),
            ),
            (
                Datum::Range {
                    text: "[1.0,2)",
                    kind: crate::sql::types::RangeKind::Num,
                },
                Datum::Range {
                    text: "[1,2.00)",
                    kind: crate::sql::types::RangeKind::Num,
                },
            ),
            (
                Datum::Range {
                    text: "[\"2024-01-01 00:00:00+00\",)",
                    kind: crate::sql::types::RangeKind::Tstz,
                },
                Datum::Range {
                    text: "[\"2024-01-01 02:00:00+02\",)",
                    kind: crate::sql::types::RangeKind::Tstz,
                },
            ),
        ] {
            assert!(compare_datums(&a, &b).unwrap().is_eq(), "{a:?} == {b:?}");
            assert_eq!(h(a), h(b));
        }
        // Ranges hash by their bounds.
        let range = |text, kind| Datum::Range { text, kind };
        for kind in [
            crate::sql::types::RangeKind::Int4,
            crate::sql::types::RangeKind::Int8,
        ] {
            assert_eq!(h(range("[1,5)", kind)), h(range("[1,5)", kind)));
            assert_ne!(h(range("[1,5)", kind)), h(range("[1,6)", kind)));
            assert_ne!(h(range("[1,5)", kind)), h(range("[1,)", kind)));
            assert_ne!(h(range("[1,5)", kind)), h(range("empty", kind)));
        }
        assert_ne!(
            h(range(
                "[2024-01-01,2024-01-05)",
                crate::sql::types::RangeKind::Date
            )),
            h(range(
                "[2024-01-01,2024-01-06)",
                crate::sql::types::RangeKind::Date
            ))
        );
    }

    #[test]
    fn catalog_oid_hashes_follow_cross_alias_and_integer_equality() {
        crate::mem::guard::forbid_alloc(|| {
            for value in [1_u32, i32::MAX as u32, 1_u32 << 31, u32::MAX] {
                let oid = Datum::Oid(value);
                let regtype = Datum::Regtype {
                    referenced_oid: value as i32,
                    name: "type",
                };
                for type_oid in [24, 2202, 2203, 2204, 2205, 4089, 4096, 3734, 3769, 4191] {
                    let alias = Datum::RegObject {
                        type_oid,
                        referenced_oid: value as i32,
                        name: "object",
                    };
                    for other in [
                        oid,
                        regtype,
                        Datum::Int4(value as i32),
                        Datum::Int8(i64::from(value)),
                    ] {
                        assert!(compare_datums(&alias, &other).unwrap().is_eq());
                        assert_eq!(h(alias), h(other));
                    }
                }
            }
        });
    }

    #[test]
    fn internal_char_comparison_and_unknown_coercion_keep_the_byte() {
        assert!(
            compare_datums(&Datum::Char(0), &Datum::Char(0xff))
                .unwrap()
                .is_lt()
        );
        assert_eq!(
            coerce_unknown(Datum::Text("x"), &Datum::Char(0)).unwrap(),
            Datum::Char(b'x')
        );
    }

    /// Every collation is deterministic, so equal text is equal bytes and a
    /// text key hashes by its bytes: equal keys share a hash, blank-padded
    /// char hashes as its trimmed text, and keys differing only in case do
    /// not crowd one bucket.
    #[test]
    fn text_keys_hash_by_their_bytes() {
        let hash = |value| hash_key(&[value], &[0]);
        assert_eq!(hash(Datum::Text("a")), hash(Datum::Text("a")));
        assert_eq!(hash(Datum::Text("a")), hash(Datum::Bpchar("a  ")));
        assert_ne!(hash(Datum::Text("a")), hash(Datum::Text("A")));
    }
}
