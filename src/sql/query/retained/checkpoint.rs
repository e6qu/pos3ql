//! The next input position of a retained scan, saved after completing a
//! cursor row. The plan keeps the enclosing limit and join positions.

use super::*;
use crate::sql::cursor::CheckpointStorage;

pub(super) enum InputCheckpoints<'a> {
    Unstarted,
    Unavailable,
    Physical(crate::storage::RowCursorCheckpoints<'a>),
    Generated(super::super::generator::FunctionCheckpoints<'a>),
    Ordinal(&'a mut [usize]),
}

impl<'a> InputCheckpoints<'a> {
    fn allocate(
        source: &RetainedSource<'a>,
        state: &Arena,
        CheckpointStorage { arena, slots }: CheckpointStorage<'a>,
    ) -> Result<Self, SqlError> {
        Ok(match source {
            RetainedSource::Physical(cursor) => {
                Self::Physical(cursor.checkpoint_storage(state, arena, slots)?)
            }
            RetainedSource::Generated { generator, .. } => Self::Generated(
                generator
                    .as_ref()
                    .expect("a checkpoint follows a generated row")
                    .checkpoint_storage(arena, slots)?,
            ),
            _ => Self::Ordinal(
                arena
                    .alloc_slice_with(slots, |_| 0)
                    .map_err(|_| arena_full())?,
            ),
        })
    }

    pub(super) fn save(
        &mut self,
        input: &mut RetainedSource<'a>,
        state: &Arena,
        storage: CheckpointStorage<'a>,
        index: usize,
    ) -> Result<bool, SqlError> {
        let arena = storage.arena;
        if matches!(self, Self::Unstarted) {
            let mark = arena.mark();
            *self = match Self::allocate(input, state, storage) {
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
        match (input, self) {
            (_, Self::Unavailable) => return Ok(false),
            (RetainedSource::Physical(cursor), Self::Physical(positions)) => {
                cursor.save_position(state, positions, index)?;
            }
            (RetainedSource::Generated { generator, .. }, Self::Generated(positions)) => generator
                .as_ref()
                .expect("an open generator")
                .save_position(positions, index),
            (RetainedSource::Singleton { available }, Self::Ordinal(positions)) => {
                positions[index] = usize::from(*available);
            }
            (
                RetainedSource::Literals { next, .. }
                | RetainedSource::Deferred { next, .. }
                | RetainedSource::Produced { next, .. },
                Self::Ordinal(positions),
            ) => positions[index] = *next,
            (RetainedSource::Append { branches, next, .. }, Self::Ordinal(positions)) => {
                let branch = branches[*next].as_mut().expect("an active append branch");
                if !branch.save_checkpoint(state, storage, index)? {
                    return Ok(false);
                }
                positions[index] = *next;
            }
            _ => unreachable!("checkpoints belong to this scan"),
        }
        Ok(true)
    }

    pub(super) fn restore(
        &self,
        input: &mut RetainedSource<'a>,
        arena: &Arena,
        index: usize,
    ) -> Result<(), SqlError> {
        match (input, self) {
            (RetainedSource::Physical(cursor), Self::Physical(positions)) => {
                cursor.restore_position(arena, positions, index)?;
            }
            (RetainedSource::Generated { generator, .. }, Self::Generated(positions)) => generator
                .as_mut()
                .expect("an open generator")
                .restore_position(positions, index),
            (RetainedSource::Singleton { available }, Self::Ordinal(positions)) => {
                *available = positions[index] != 0;
            }
            (
                RetainedSource::Literals { next, .. }
                | RetainedSource::Deferred { next, .. }
                | RetainedSource::Produced { next, .. },
                Self::Ordinal(positions),
            ) => *next = positions[index],
            (RetainedSource::Append { branches, next, .. }, Self::Ordinal(positions)) => {
                let saved = positions[index];
                let (branch, later) = branches[saved..].split_first_mut().expect("saved branch");
                for later in later.iter_mut().flatten() {
                    later.rewind(arena)?;
                }
                branch
                    .as_mut()
                    .expect("an active append branch")
                    .restore_checkpoint(arena, index)?;
                *next = saved;
            }
            _ => unreachable!("checkpoints belong to this scan"),
        }
        Ok(())
    }
}
