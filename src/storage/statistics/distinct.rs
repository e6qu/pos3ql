//! PostgreSQL's `compute_distinct_stats` (`src/backend/commands/analyze.c`,
//! REL_18_6), for a type with equality but no ordering: the most common
//! values found by keeping, while scanning the sample, a list of the values
//! seen ordered by count, and the Haas–Stokes distinct-value estimate. The
//! list holds `2 * target` values (at least 10) from the statement arena.

use crate::mem::arena::Arena;
use crate::sql::eval::SqlError;
use crate::sql::types::Datum;

/// The distinct estimate (`stadistinct`) and most common values with their
/// frequencies.
pub(crate) struct DistinctStatistics<'a> {
    pub(crate) distinct: f32,
    pub(crate) mcv: &'a [(Datum<'a>, f32)],
}

/// Tracks `values` (the sample's non-NULL values short enough to compare,
/// in sample order) of a sample of `sample_rows` rows with `null_count`
/// NULLs and `toowide_count` values too wide to compare, from a relation of
/// `total_rows` rows; `equal` is the type's equality.
#[expect(
    clippy::too_many_arguments,
    reason = "the sample's counts are explicit"
)]
pub(crate) fn compute<'a>(
    values: &[Datum<'a>],
    null_count: usize,
    toowide_count: usize,
    sample_rows: usize,
    total_rows: f64,
    target: usize,
    equal: &mut dyn FnMut(&Datum<'a>, &Datum<'a>) -> Result<bool, SqlError>,
    arena: &'a Arena,
) -> Result<DistinctStatistics<'a>, SqlError> {
    let arena_full = crate::sql::eval::arena_full;
    let track_max = (2 * target).max(10);
    let track = arena
        .alloc_slice_with(track_max, |_| (Datum::Null, 0usize))
        .map_err(|_| arena_full())?;
    let mut track_count = 0usize;
    for value in values {
        crate::sql::query::check_timeout()?;
        let mut matched = None;
        let mut first_single = track_count;
        for (index, (tracked, count)) in track[..track_count].iter().enumerate() {
            if equal(value, tracked)? {
                matched = Some(index);
                break;
            }
            if index < first_single && *count == 1 {
                first_single = index;
            }
        }
        if let Some(mut index) = matched {
            track[index].1 += 1;
            // The value may now need to bubble up the list.
            while index > 0 && track[index].1 > track[index - 1].1 {
                track.swap(index, index - 1);
                index -= 1;
            }
        } else {
            // Insert at the head of the values seen once.
            if track_count < track_max {
                track_count += 1;
            }
            for index in (first_single + 1..track_count).rev() {
                track[index] = track[index - 1];
            }
            if first_single < track_count {
                track[first_single] = (*value, 1);
            }
        }
    }
    let nonnull_count = values.len() + toowide_count;
    let null_fraction = null_count as f64 / sample_rows as f64;
    let (multiple, sum_multiple) = track[..track_count]
        .iter()
        .take_while(|(_, count)| *count > 1)
        .fold((0usize, 0usize), |(n, sum), (_, count)| {
            (n + 1, sum + count)
        });
    let mut distinct = if multiple == 0 {
        // No repeated value: assume a unique column.
        -(1.0 - null_fraction)
    } else if track_count < track_max && toowide_count == 0 && multiple == track_count {
        // Every sampled value appeared more than once.
        track_count as f64
    } else {
        // Haas and Stokes' Duj1 estimator.
        let f1 = (nonnull_count - sum_multiple) as f64;
        let d = f1 + multiple as f64;
        let n = (sample_rows - null_count) as f64;
        let big_n = total_rows * (1.0 - null_fraction);
        let mut estimate = if big_n > 0.0 {
            (n * d) / ((n - f1) + f1 * n / big_n)
        } else {
            0.0
        };
        if estimate < d {
            estimate = d;
        }
        if estimate > big_n {
            estimate = big_n;
        }
        (estimate + 0.5).floor()
    };
    if distinct > 0.1 * total_rows {
        distinct = -(distinct / total_rows);
    }
    let distinct = distinct as f32;
    let mut num_mcv = target;
    if track_count < track_max && toowide_count == 0 && distinct > 0.0 && track_count <= num_mcv {
        num_mcv = track_count;
    } else {
        num_mcv = num_mcv.min(track_count);
        if num_mcv > 0 {
            let counts = arena
                .alloc_slice_with(num_mcv, |index| (track[index].1, 0usize))
                .map_err(|_| arena_full())?;
            num_mcv = super::scalar::analyze_mcv_list(
                counts,
                distinct,
                null_fraction as f32,
                sample_rows,
                total_rows,
            );
        }
    }
    let mcv = arena
        .alloc_slice_with(num_mcv, |index| {
            (
                track[index].0,
                (track[index].1 as f64 / sample_rows as f64) as f32,
            )
        })
        .map_err(|_| arena_full())?;
    Ok(DistinctStatistics { distinct, mcv })
}
