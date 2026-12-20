//! A join checkpoint keeps the levels that are bound and the position each
//! level will read next. Hash build rows are immutable once probing starts.

use super::*;
use crate::sql::cursor::CheckpointStorage;

const MAX_SAVED_BYTES_PER_POSITION: usize = 768;

pub(super) enum JoinCheckpoints<'a> {
    Unstarted,
    Unavailable,
    Ready(SavedPositions<'a>),
}

pub(super) struct SavedPositions<'a> {
    joins: &'a mut [JoinPosition],
    levels: &'a mut [LevelPosition],
    bytes: &'a mut [u8],
    bytes_per_position: usize,
    restored: &'a Arena,
    restored_start: ArenaMark,
}

#[derive(Clone, Copy)]
struct JoinPosition {
    depth: usize,
    right: RightPass,
}

#[derive(Clone, Copy)]
struct LevelPosition {
    matched: bool,
    lateral_bounds: Option<(u64, u64)>,
    lateral_child: usize,
    hash: Option<(u64, u32)>,
    right: Option<RightPosition>,
    row: BoundPosition,
}

#[derive(Clone, Copy)]
struct RightPosition {
    read: usize,
    current: usize,
    flags: Bytes,
}

#[derive(Clone, Copy)]
enum BoundPosition {
    Empty,
    Null,
    Encoded { values: Bytes, rowid: Option<u64> },
}

#[derive(Clone, Copy)]
struct Bytes {
    start: usize,
    end: usize,
}

struct PositionWriter<'a> {
    bytes: &'a mut [u8],
    used: usize,
}

impl PositionWriter<'_> {
    fn write(&mut self, len: usize, write: impl FnOnce(&mut [u8])) -> Option<Bytes> {
        let start = self.used;
        let end = start.checked_add(len)?;
        write(self.bytes.get_mut(start..end)?);
        self.used = end;
        Some(Bytes { start, end })
    }

    fn encode(&mut self, values: &[Datum<'_>]) -> Result<Option<Bytes>, SqlError> {
        let start = self.used;
        let out = &mut self.bytes[start..];
        let len = crate::sql::exec::projected_row_len(values)?;
        if len > out.len() {
            return Ok(None);
        }
        self.used += crate::sql::exec::encode_projected_into(values, out)?;
        Ok(Some(Bytes {
            start,
            end: self.used,
        }))
    }
}

impl<'a> SavedPositions<'a> {
    fn allocate(
        CheckpointStorage { arena, slots }: CheckpointStorage<'a>,
        levels: usize,
    ) -> Result<Self, crate::mem::arena::ArenaFull> {
        let joins = arena.alloc_slice_with(slots, |_| JoinPosition {
            depth: 0,
            right: RightPass::None,
        })?;
        let levels = arena.alloc_slice_with(slots * levels, |_| LevelPosition {
            matched: false,
            lateral_bounds: None,
            lateral_child: 0,
            hash: None,
            right: None,
            row: BoundPosition::Empty,
        })?;
        // Leave room for the restored row block, its header and the limit's
        // own positions.
        let bytes_per_position = MAX_SAVED_BYTES_PER_POSITION.min(arena.remaining() / (slots + 4));
        let bytes = arena.alloc_slice_with(slots * bytes_per_position, |_| 0)?;
        let restored = arena.alloc_front_block(bytes_per_position)?;
        let restored_start = restored.mark();
        Ok(Self {
            joins,
            levels,
            bytes,
            bytes_per_position,
            restored,
            restored_start,
        })
    }
}

impl PendingRow<'_> {
    fn save_join_row(
        &self,
        scope: &QueryScope<'_>,
        table: usize,
        columns: Option<&[bool; MAX_COLUMNS]>,
        out: &mut PositionWriter<'_>,
    ) -> Result<Option<BoundPosition>, SqlError> {
        let (values, rowid) = match &self.row {
            RetainedRow::Null => return Ok(Some(BoundPosition::Null)),
            RetainedRow::Literal(bytes) => (
                out.write(bytes.len(), |out| out.copy_from_slice(bytes)),
                None,
            ),
            RetainedRow::Saved { values, rowid, .. } => (
                out.write(values.len(), |out| out.copy_from_slice(values)),
                *rowid,
            ),
            RetainedRow::Physical(row) => {
                let width = scope.defs.n_columns(table).expect("join source width");
                let mut values = [Datum::Null; MAX_COLUMNS];
                let Some(values) = values.get_mut(..width) else {
                    return Ok(None);
                };
                self.decode_table(scope, table, values)?;
                if let Some(columns) = columns {
                    for (value, selected) in values.iter_mut().zip(columns) {
                        if !*selected {
                            *value = Datum::Null;
                        }
                    }
                }
                (out.encode(values)?, Some(row.rowid))
            }
            RetainedRow::Current { .. } | RetainedRow::Singleton => return Ok(None),
        };
        Ok(values.map(|values| BoundPosition::Encoded { values, rowid }))
    }
}

impl<'a> JoinState<'a> {
    pub(in super::super) fn save_checkpoint(
        &mut self,
        scope: &QueryScope<'a>,
        state: &Arena,
        storage: CheckpointStorage<'a>,
        index: usize,
    ) -> Result<bool, SqlError> {
        debug_assert_eq!(self.depth + 1, self.levels.len());
        debug_assert!(!self.complete_row());
        if matches!(self.checkpoints, JoinCheckpoints::Unavailable) {
            return Ok(false);
        }
        for level in self.levels.iter_mut().filter(|level| level.hash.is_none()) {
            if !level
                .scan
                .checkpoints
                .save(&mut level.scan.source, state, storage, index)?
            {
                return Ok(false);
            }
        }
        if matches!(self.checkpoints, JoinCheckpoints::Unstarted) {
            let mark = storage.arena.mark();
            let Ok(saved) = SavedPositions::allocate(storage, self.levels.len()) else {
                // SAFETY: the failed allocation returned no references.
                unsafe { storage.arena.rewind_to(mark) };
                self.checkpoints = JoinCheckpoints::Unavailable;
                return Ok(false);
            };
            self.checkpoints = JoinCheckpoints::Ready(saved);
        }
        let JoinCheckpoints::Ready(saved) = &mut self.checkpoints else {
            unreachable!("allocated join positions")
        };
        let width = self.levels.len();
        let start = index * saved.bytes_per_position;
        let mut out = PositionWriter {
            bytes: &mut saved.bytes[start..start + saved.bytes_per_position],
            used: 0,
        };
        for (level, position) in self
            .levels
            .iter()
            .zip(&mut saved.levels[index * width..(index + 1) * width])
        {
            debug_assert!(!level.restart);
            let row = if let Some(pending) = &level.scan.pending {
                debug_assert!(level.checked);
                let Some(row) = pending.save_join_row(
                    scope,
                    level.table,
                    level.scan.decoded_columns,
                    &mut out,
                )?
                else {
                    return Ok(false);
                };
                row
            } else {
                BoundPosition::Empty
            };
            let right = if let Some(right) = &level.right {
                let flags = right.flags.as_slice();
                let Some(bytes) = out.write(flags.len().div_ceil(8), |out| {
                    for (bits, flags) in out.iter_mut().zip(flags.chunks(8)) {
                        *bits = flags
                            .iter()
                            .enumerate()
                            .fold(0, |bits, (i, flag)| bits | (*flag << i));
                    }
                }) else {
                    return Ok(false);
                };
                Some(RightPosition {
                    read: right.read,
                    current: right.current,
                    flags: bytes,
                })
            } else {
                None
            };
            *position = LevelPosition {
                matched: level.matched,
                lateral_bounds: level.lateral.as_ref().and_then(|lateral| lateral.bounds),
                lateral_child: level
                    .lateral
                    .as_ref()
                    .map_or(0, |lateral| lateral.child_position()),
                hash: level.hash.as_ref().map(|hash| (hash.probe, hash.next)),
                right,
                row,
            };
        }
        saved.joins[index] = JoinPosition {
            depth: self.depth,
            right: self.right,
        };
        Ok(true)
    }

    pub(in super::super) fn restore_checkpoint(
        &mut self,
        arena: &Arena,
        index: usize,
    ) -> Result<(), SqlError> {
        self.rewind(arena)?;
        let JoinCheckpoints::Ready(saved) = &self.checkpoints else {
            unreachable!("restoring a published join position")
        };
        // SAFETY: rewind released every bound row. Checkpoint bytes and the
        // mutable scan positions are separate from this restored row block.
        unsafe { saved.restored.rewind_to(saved.restored_start) };
        let width = self.levels.len();
        let start = index * saved.bytes_per_position;
        let bytes = &saved.bytes[start..start + saved.bytes_per_position];
        for (level, position) in self
            .levels
            .iter_mut()
            .zip(&saved.levels[index * width..(index + 1) * width])
        {
            if let Some(hash) = &mut level.hash {
                (hash.probe, hash.next) = position.hash.expect("saved hash probe");
            } else {
                level
                    .scan
                    .checkpoints
                    .restore(&mut level.scan.source, arena, index)?;
            }
            if let Some(lateral) = &mut level.lateral {
                lateral.bounds = position.lateral_bounds;
                lateral.restore_child(position.lateral_child);
            }
            if let Some(right) = &mut level.right {
                let saved = position.right.expect("saved right input position");
                right.read = saved.read;
                right.current = saved.current;
                for (i, flag) in right.flags.as_mut_slice().iter_mut().enumerate() {
                    if let Some(bits) = bytes[saved.flags.start..saved.flags.end].get(i / 8) {
                        *flag = bits >> (i % 8) & 1;
                    }
                }
            }
            let mark = arena.mark();
            let row = match position.row {
                BoundPosition::Empty => None,
                BoundPosition::Null => Some(RetainedRow::Null),
                BoundPosition::Encoded { values, rowid } => {
                    let values = saved
                        .restored
                        .alloc_slice_copy(&bytes[values.start..values.end])
                        .map_err(|_| arena_full())?;
                    Some(RetainedRow::Saved {
                        values,
                        rowid,
                        version: None,
                    })
                }
            };
            level.scan.pending = row.map(|row| PendingRow {
                row,
                mark,
                counted: true,
                saved: None,
            });
            level.checked = level.scan.pending.is_some();
            level.matched = position.matched;
            level.restart = false;
        }
        let position = saved.joins[index];
        self.depth = position.depth;
        self.right = position.right;
        Ok(())
    }
}
