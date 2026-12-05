//! PostgreSQL's `compute_range_stats`
//! (`src/backend/utils/adt/rangetypes_typanalyze.c`, REL_18_6): the bounds
//! histogram (`STATISTIC_KIND_BOUNDS_HISTOGRAM`), the length histogram with
//! the fraction of empty ranges (`STATISTIC_KIND_RANGE_LENGTH_HISTOGRAM`) of
//! a range column's ANALYZE sample. A multirange counts as the smallest
//! range that covers it. Scratch arrays come from the statement arena and
//! are sorted in place.

use core::cmp::Ordering;

use crate::mem::arena::Arena;
use crate::sql::eval::SqlError;
use crate::sql::range::Parsed;
use crate::sql::types::{Datum, RangeKind};

/// A range column's histograms, as `pg_stats` shows them.
pub(crate) struct RangeSet<'a> {
    /// `range_empty_frac`: the empty ranges among the non-NULL ones.
    pub(crate) empty_fraction: f32,
    /// `range_bounds_histogram`: ranges built from the sorted lower and
    /// upper bounds; empty with fewer than two non-empty ranges.
    pub(crate) bounds: &'a [Datum<'a>],
    /// `range_length_histogram`: the sorted lengths, `subdiff(upper,
    /// lower)` and infinite for an unbounded range.
    pub(crate) lengths: &'a [f64],
}

#[derive(Clone, Copy)]
struct Bound<'a> {
    value: Option<&'a str>,
    inclusive: bool,
}

/// Computes the histograms of `sampled` values read by `value_at`, keeping
/// at most `target + 1` entries in each; `None` when every value is NULL.
pub(crate) fn compute<'a>(
    value_at: &mut dyn FnMut(usize) -> Result<Datum<'a>, SqlError>,
    sampled: usize,
    target: usize,
    arena: &'a Arena,
) -> Result<Option<RangeSet<'a>>, SqlError> {
    let arena_full = crate::sql::eval::arena_full;
    let empty_bound = Bound {
        value: None,
        inclusive: false,
    };
    let lowers = arena
        .alloc_slice_with(sampled, |_| empty_bound)
        .map_err(|_| arena_full())?;
    let uppers = arena
        .alloc_slice_with(sampled, |_| empty_bound)
        .map_err(|_| arena_full())?;
    let lengths = arena
        .alloc_slice_with(sampled, |_| 0.0f64)
        .map_err(|_| arena_full())?;
    let mut kind = RangeKind::Int4;
    let mut non_null = 0usize;
    let mut non_empty = 0usize;
    let mut empty = 0usize;
    for row in 0..sampled {
        crate::sql::query::check_timeout()?;
        let (lower, upper) = match value_at(row)? {
            Datum::Null => continue,
            Datum::Range { text, kind: range } => {
                kind = range;
                let parsed = crate::sql::range::parse(text)?;
                if parsed.empty {
                    (None, None)
                } else {
                    (
                        Some(Bound {
                            value: parsed.lower,
                            inclusive: parsed.lower_inc,
                        }),
                        Some(Bound {
                            value: parsed.upper,
                            inclusive: parsed.upper_inc,
                        }),
                    )
                }
            }
            Datum::Multirange { text, kind: range } => {
                kind = range;
                let count = crate::sql::range::component_count(text)?;
                match (
                    crate::sql::range::component_at(text, 0)?,
                    count
                        .checked_sub(1)
                        .map(|last| crate::sql::range::component_at(text, last))
                        .transpose()?
                        .flatten(),
                ) {
                    (Some(first), Some(last)) => {
                        let (first, last) = (
                            crate::sql::range::parse(first)?,
                            crate::sql::range::parse(last)?,
                        );
                        (
                            Some(Bound {
                                value: first.lower,
                                inclusive: first.lower_inc,
                            }),
                            Some(Bound {
                                value: last.upper,
                                inclusive: last.upper_inc,
                            }),
                        )
                    }
                    _ => (None, None),
                }
            }
            _ => {
                return Err(crate::sql_err!(
                    crate::sql::eval::sqlstate::INTERNAL_ERROR,
                    "range statistics read a value that is not a range"
                ));
            }
        };
        non_null += 1;
        let (Some(lower), Some(upper)) = (lower, upper) else {
            empty += 1;
            continue;
        };
        lowers[non_empty] = lower;
        uppers[non_empty] = upper;
        lengths[non_empty] = match (lower.value, upper.value) {
            (Some(low), Some(high)) => subdiff(high, low, kind, arena)?,
            _ => f64::INFINITY,
        };
        non_empty += 1;
    }
    if non_null == 0 {
        return Ok(None);
    }
    let mut bounds: &[Datum<'a>] = &[];
    let mut length_values: &[f64] = &[];
    if non_empty >= 2 {
        let num_hist = histogram_size(non_empty, target);
        let lowers = &mut lowers[..non_empty];
        let uppers = &mut uppers[..non_empty];
        sort_bounds(lowers, true, kind)?;
        sort_bounds(uppers, false, kind)?;
        let values = arena
            .alloc_slice_with(num_hist, |_| Datum::Null)
            .map_err(|_| arena_full())?;
        for (slot, position) in values.iter_mut().zip(positions(non_empty, num_hist)) {
            let (lower, upper) = (lowers[position], uppers[position]);
            let text = crate::sql::range::canonical(
                &Parsed {
                    empty: false,
                    lower: lower.value,
                    upper: upper.value,
                    lower_inc: lower.inclusive,
                    upper_inc: upper.inclusive,
                },
                kind,
                arena,
            )?;
            *slot = Datum::Range { text, kind };
        }
        bounds = values;
        let lengths = &mut lengths[..non_empty];
        lengths
            .sort_unstable_by(|left, right| left.partial_cmp(right).unwrap_or(Ordering::Greater));
        let sampled_lengths = arena
            .alloc_slice_with(num_hist, |_| 0.0f64)
            .map_err(|_| arena_full())?;
        for (slot, position) in sampled_lengths
            .iter_mut()
            .zip(positions(non_empty, num_hist))
        {
            *slot = lengths[position];
        }
        length_values = sampled_lengths;
    }
    Ok(Some(RangeSet {
        empty_fraction: (empty as f64 / non_null as f64) as f32,
        bounds,
        lengths: length_values,
    }))
}

/// `num_hist`: every value up to the target, else `target + 1` of them.
fn histogram_size(values: usize, target: usize) -> usize {
    if values > target { target + 1 } else { values }
}

/// The evenly spaced positions `(i * (values - 1)) / (count - 1)`, first
/// and last included, as PostgreSQL steps through them.
fn positions(values: usize, count: usize) -> impl Iterator<Item = usize> {
    let steps = count.saturating_sub(1).max(1);
    let delta = (values - 1) / steps;
    let delta_fraction = (values - 1) % steps;
    let (mut position, mut fraction) = (0usize, 0usize);
    (0..count).map(move |_| {
        let current = position;
        position += delta;
        fraction += delta_fraction;
        if fraction >= steps {
            position += 1;
            fraction -= steps;
        }
        current
    })
}

/// Sorts lower or upper bounds as `range_cmp_bounds` orders them.
fn sort_bounds(bounds: &mut [Bound<'_>], lower: bool, kind: RangeKind) -> Result<(), SqlError> {
    let mut failure = None;
    bounds.sort_unstable_by(|left, right| {
        match crate::sql::range::cmp_bound_values(
            left.value,
            left.inclusive,
            right.value,
            right.inclusive,
            lower,
            kind,
        ) {
            Ok(order) => order,
            Err(error) => {
                failure.get_or_insert(error);
                Ordering::Equal
            }
        }
    });
    failure.map_or(Ok(()), Err)
}

/// The range type's `subdiff(upper, lower)`.
fn subdiff(upper: &str, lower: &str, kind: RangeKind, arena: &Arena) -> Result<f64, SqlError> {
    let mark = arena.mark();
    let result = (|| {
        let high = crate::sql::range::element_datum(upper, kind, arena)?;
        let low = crate::sql::range::element_datum(lower, kind, arena)?;
        Ok(match (high, low) {
            (Datum::Int4(a), Datum::Int4(b)) => f64::from(a) - f64::from(b),
            (Datum::Int8(a), Datum::Int8(b)) => a as f64 - b as f64,
            (Datum::Numeric(a), Datum::Numeric(b)) => a.to_f64() - b.to_f64(),
            (Datum::Date(a), Datum::Date(b)) => f64::from(a) - f64::from(b),
            (Datum::Timestamp(a), Datum::Timestamp(b))
            | (Datum::Timestamptz(a), Datum::Timestamptz(b)) => (a as f64 - b as f64) / 1_000_000.0,
            _ => {
                return Err(crate::sql_err!(
                    crate::sql::eval::sqlstate::INTERNAL_ERROR,
                    "range bounds of {} have no difference",
                    kind.name()
                ));
            }
        })
    })();
    // SAFETY: the difference is a plain number; the bound values end here.
    unsafe { arena.rewind_to(mark) };
    result
}
