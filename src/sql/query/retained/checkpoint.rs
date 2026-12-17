//! Positions after a complete output row of a windowed cursor. Each saved
//! position contains the active scan's next input and the query's bounds.

use super::*;
use crate::sql::cursor::CURSOR_CHECKPOINTS;

pub(super) enum ScanCheckpoints<'a> {
    Unstarted,
    Unavailable,
    Ready {
        source: SourceCheckpoints<'a>,
        bounds: &'a mut [(u64, u64)],
    },
}

pub(super) enum SourceCheckpoints<'a> {
    Physical(crate::storage::RowCursorCheckpoints<'a>),
    Generated(super::super::generator::FunctionCheckpoints<'a>),
    Ordinal(&'a mut [usize]),
}

impl<'a> ScanCheckpoints<'a> {
    fn allocate(
        source: &RetainedSource<'a>,
        state: &Arena,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let source = match source {
            RetainedSource::Physical(cursor) => SourceCheckpoints::Physical(
                cursor.checkpoint_storage(state, arena, CURSOR_CHECKPOINTS)?,
            ),
            RetainedSource::Generated { generator, .. } => SourceCheckpoints::Generated(
                generator
                    .as_ref()
                    .expect("a checkpoint follows a generated row")
                    .checkpoint_storage(arena, CURSOR_CHECKPOINTS)?,
            ),
            _ => SourceCheckpoints::Ordinal(
                arena
                    .alloc_slice_with(CURSOR_CHECKPOINTS, |_| 0)
                    .map_err(|_| arena_full())?,
            ),
        };
        let bounds = arena
            .alloc_slice_with(CURSOR_CHECKPOINTS, |_| (0, 0))
            .map_err(|_| arena_full())?;
        Ok(Self::Ready { source, bounds })
    }

    pub(super) fn save(
        &mut self,
        input: &mut RetainedSource<'a>,
        state: &Arena,
        arena: &'a Arena,
        index: usize,
        limits: (u64, u64),
    ) -> Result<bool, SqlError> {
        if matches!(self, Self::Unstarted) {
            let mark = arena.mark();
            *self = match Self::allocate(input, state, arena) {
                Ok(checkpoints) => checkpoints,
                Err(error) if error.sqlstate == sqlstate::PROGRAM_LIMIT_EXCEEDED => {
                    Self::Unavailable
                }
                Err(error) => return Err(error),
            };
            if matches!(self, Self::Unavailable) {
                // SAFETY: none of the position storage is referenced.
                unsafe { arena.rewind_to(mark) };
            }
        }
        let Self::Ready { source, bounds } = self else {
            return Ok(false);
        };
        match (input, source) {
            (RetainedSource::Physical(cursor), SourceCheckpoints::Physical(positions)) => {
                cursor.save_position(state, positions, index)?;
            }
            (
                RetainedSource::Generated { generator, .. },
                SourceCheckpoints::Generated(positions),
            ) => generator
                .as_ref()
                .expect("an open generator")
                .save_position(positions, index),
            (RetainedSource::Singleton { available }, SourceCheckpoints::Ordinal(positions)) => {
                positions[index] = usize::from(*available);
            }
            (
                RetainedSource::Literals { next, .. }
                | RetainedSource::Deferred { next, .. }
                | RetainedSource::Produced { next, .. },
                SourceCheckpoints::Ordinal(positions),
            ) => positions[index] = *next,
            (
                RetainedSource::Append { branches, next, .. },
                SourceCheckpoints::Ordinal(positions),
            ) => {
                let branch = branches[*next].as_mut().expect("an active append branch");
                if !branch.plan.save_checkpoint(state, arena, index)? {
                    return Ok(false);
                }
                positions[index] = *next;
            }
            _ => unreachable!("checkpoints belong to this scan"),
        }
        bounds[index] = limits;
        Ok(true)
    }

    pub(super) fn restore(
        &self,
        input: &mut RetainedSource<'a>,
        arena: &Arena,
        index: usize,
    ) -> Result<(u64, u64), SqlError> {
        let Self::Ready { source, bounds } = self else {
            unreachable!("restoring a published checkpoint")
        };
        match (input, source) {
            (RetainedSource::Physical(cursor), SourceCheckpoints::Physical(positions)) => {
                cursor.restore_position(arena, positions, index)?;
            }
            (
                RetainedSource::Generated { generator, .. },
                SourceCheckpoints::Generated(positions),
            ) => generator
                .as_mut()
                .expect("an open generator")
                .restore_position(positions, index),
            (RetainedSource::Singleton { available }, SourceCheckpoints::Ordinal(positions)) => {
                *available = positions[index] != 0;
            }
            (
                RetainedSource::Literals { next, .. }
                | RetainedSource::Deferred { next, .. }
                | RetainedSource::Produced { next, .. },
                SourceCheckpoints::Ordinal(positions),
            ) => *next = positions[index],
            (
                RetainedSource::Append { branches, next, .. },
                SourceCheckpoints::Ordinal(positions),
            ) => {
                let saved = positions[index];
                let (branch, later) = branches[saved..].split_first_mut().expect("saved branch");
                for later in later.iter_mut().flatten() {
                    later.rewind(arena)?;
                }
                branch
                    .as_mut()
                    .expect("an active append branch")
                    .plan
                    .restore_checkpoint(arena, index)?;
                *next = saved;
            }
            _ => unreachable!("checkpoints belong to this scan"),
        }
        Ok(bounds[index])
    }
}
