//! Positions in a cost-planned cursor. A checkpoint keeps the part of the
//! plan that can still be read without a rescan, and copies its live rows.
//! Finished stores stay with the plan. Each slot can be reused independently.

use super::*;
use crate::mem::arena::ArenaFull;
use crate::sql::cursor::{CURSOR_CHECKPOINTS, CheckpointStorage};
use crate::sql::eval::sqlstate;
use crate::sql::exec::{decode_projected_row_into, encode_projected_pub};
use crate::sql::query::scan::PathBookmark;
use crate::sql::types::RecordField;

pub(super) struct Checkpoints<'a> {
    slots: &'a mut [Slot<'a>],
    restored: &'a Arena,
    restored_start: ArenaMark,
}

#[derive(Clone, Copy)]
struct Slot<'a> {
    arena: &'a Arena,
    start: ArenaMark,
    position: Option<Position<'a>>,
}

#[derive(Clone, Copy)]
struct Position<'a> {
    bound: &'a [Option<SavedRow<'a>>],
    nodes: Option<&'a Node<'a>>,
}

#[derive(Clone, Copy)]
struct Node<'a> {
    id: u32,
    position: NodePosition<'a>,
    next: Option<&'a Node<'a>>,
}

#[derive(Clone, Copy)]
enum NodePosition<'a> {
    Scan(&'a PathBookmark<'a>),
    Lateral(&'a lateral::Position<'a>),
    NestLoop(LoopPhase, bool),
    Material(usize, Option<&'a StorePosition<'a>>),
    Unique(usize, Option<&'a OrderedPosition<'a>>),
    Hash(&'a HashPosition<'a>),
    HashBatch(&'a hash::Position<'a>),
    RebuiltHash(&'a RebuiltHash<'a>),
    HashDone,
    Merge(&'a merge::Position<'a>),
    Memo(&'a memo::Position<'a>),
}

#[derive(Clone, Copy)]
enum HashPosition<'a> {
    Probe {
        probe: Option<HashProbe>,
        matched: Option<&'a [u8]>,
    },
    Fill(&'a [u32]),
}

#[derive(Clone, Copy)]
struct RebuiltHash<'a> {
    rows: StorePosition<'a>,
    table: hash::BatchPosition<'a>,
    outer: &'a [hash::Saved],
    fill: &'a [u32],
    phase: HashPhase,
    probe: Option<HashProbe>,
    outer_start: u32,
    frozen: bool,
}

impl<'a> RebuiltHash<'a> {
    fn save(hash: &HashRecord<'_>, arena: &'a Arena) -> Result<Self, SqlError> {
        let outer = if hash.phase == HashPhase::ProbeBatch {
            &hash.outer_rows.as_slice()[hash.at..]
        } else {
            &[]
        };
        let fill = if matches!(hash.phase, HashPhase::Fill { .. }) {
            &hash.fill.as_slice()[hash.at..]
        } else {
            &[]
        };
        Ok(Self {
            rows: StorePosition::save(&hash.store, arena)?,
            table: hash
                .table
                .as_ref()
                .expect("an active batch")
                .save_batch(arena)?,
            outer: save_slice(arena, outer)?,
            fill: save_slice(arena, fill)?,
            phase: hash.phase,
            probe: hash.probe,
            outer_start: hash.outer_start,
            frozen: hash.frozen,
        })
    }

    fn restore(self, hash: &mut HashRecord<'_>, row_start: ArenaMark) -> Result<(), SqlError> {
        hash.table = None;
        self.rows.restore(&mut hash.store)?;
        let table = self.table.restore(&hash.space)?;
        hash.outer_rows
            .extend_from_slice(self.outer)
            .map_err(store_full)?;
        hash.fill.extend_from_slice(self.fill).map_err(store_full)?;
        hash.phase = self.phase;
        hash.probe = self.probe;
        hash.outer_start = self.outer_start;
        hash.outer_mark = Some(row_start);
        hash.inner_mark = Some(row_start);
        hash.frozen = self.frozen;
        hash.table = Some(table);
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct StorePosition<'a> {
    entries: &'a [StoredRel],
    bytes: &'a [u8],
}

impl<'a> StorePosition<'a> {
    fn save(store: &MaterialStore<'_>, arena: &'a Arena) -> Result<Self, SqlError> {
        debug_assert!(store.releases());
        Ok(Self {
            entries: save_slice(arena, store.entries.as_slice())?,
            bytes: save_slice(arena, store.bytes.as_slice())?,
        })
    }

    fn restore(self, store: &mut MaterialStore<'_>) -> Result<(), SqlError> {
        store.clear();
        store
            .entries
            .extend_from_slice(self.entries)
            .map_err(store_full)?;
        store
            .bytes
            .extend_from_slice(self.bytes)
            .map_err(store_full)
    }
}

pub(super) fn save_slice<'a, T: Copy>(arena: &'a Arena, values: &[T]) -> Result<&'a [T], SqlError> {
    arena
        .alloc_slice_copy(values)
        .map(|copy| &*copy)
        .map_err(|_| arena_full())
}

#[derive(Clone, Copy)]
pub(super) struct OrderedPosition<'a> {
    rows: StorePosition<'a>,
    order: &'a [u32],
    filled: bool,
    arranged: bool,
}

impl<'a> OrderedPosition<'a> {
    pub(super) fn save(rows: &OrderedRows<'_>, arena: &'a Arena) -> Result<&'a Self, SqlError> {
        arena
            .alloc(Self {
                rows: StorePosition::save(&rows.store, arena)?,
                order: arena
                    .alloc_slice_copy(rows.order.as_slice())
                    .map_err(|_| arena_full())?,
                filled: rows.filled,
                arranged: rows.arranged,
            })
            .map(|position| &*position)
            .map_err(|_| arena_full())
    }

    pub(super) fn restore(self, rows: &mut OrderedRows<'_>) -> Result<(), SqlError> {
        rows.order.clear();
        self.rows.restore(&mut rows.store)?;
        rows.order
            .extend_from_slice(self.order)
            .map_err(store_full)?;
        rows.filled = self.filled;
        rows.arranged = self.arranged;
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct SavedRow<'a> {
    values: &'a [u8],
    width: usize,
    rowid: Option<u64>,
    present: bool,
}

pub(super) struct RowWriter<'a> {
    arena: &'a Arena,
    restore_bytes: usize,
}

impl<'a> RowWriter<'a> {
    pub(super) fn arena(&self) -> &'a Arena {
        self.arena
    }

    pub(super) fn reserve_restore(&mut self, bytes: usize) -> Result<(), SqlError> {
        self.restore_bytes = self
            .restore_bytes
            .checked_sub(bytes)
            .ok_or_else(arena_full)?;
        Ok(())
    }

    pub(super) fn save(
        &mut self,
        bound: &[Option<BaseRow<'_>>],
    ) -> Result<&'a [Option<SavedRow<'a>>], SqlError> {
        let saved = self
            .arena
            .alloc_slice_with(bound.len(), |_| None)
            .map_err(|_| arena_full())?;
        for (out, row) in saved.iter_mut().zip(bound) {
            if let Some(row) = row {
                let values = encode_projected_pub(row.values, self.arena)?;
                let width = row.values.len();
                let bytes = values
                    .len()
                    .saturating_add(array_bytes::<Datum>(width))
                    .saturating_add(record_fields_bytes(row.values.iter().copied()));
                self.reserve_restore(bytes)?;
                *out = Some(SavedRow {
                    values,
                    width,
                    rowid: row.rowid,
                    present: row.present,
                });
            }
        }
        Ok(saved)
    }
}

/// Include padding before each allocation so any restore order fits.
pub(super) fn array_bytes<T>(count: usize) -> usize {
    count
        .saturating_mul(size_of::<T>())
        .saturating_add(align_of::<T>() - 1)
}

fn record_fields_bytes<'a>(values: impl Iterator<Item = Datum<'a>>) -> usize {
    values.map(record_bytes).fold(0, usize::saturating_add)
}

fn record_bytes(value: Datum<'_>) -> usize {
    match value {
        Datum::Record(fields) | Datum::Composite { fields, .. } => {
            array_bytes::<RecordField>(fields.len())
                .saturating_add(record_fields_bytes(fields.iter().map(|field| field.value)))
        }
        _ => 0,
    }
}

pub(super) fn restore_rows<'a>(
    bound: &mut [Option<BaseRow<'a>>],
    saved: &[Option<SavedRow<'_>>],
    arena: &'a Arena,
) -> Result<(), SqlError> {
    for (out, row) in bound.iter_mut().zip(saved) {
        *out = if let Some(row) = row {
            let bytes = arena
                .alloc_slice_copy(row.values)
                .map_err(|_| arena_full())?;
            let values = arena
                .alloc_slice_with(row.width, |_| Datum::Null)
                .map_err(|_| arena_full())?;
            decode_projected_row_into(bytes, arena, values)?;
            Some(BaseRow {
                values,
                rowid: row.rowid,
                present: row.present,
            })
        } else {
            None
        };
    }
    Ok(())
}

impl<'a> Checkpoints<'a> {
    fn allocate(
        CheckpointStorage { arena, slots }: CheckpointStorage<'a>,
    ) -> Result<Self, ArenaFull> {
        // Leave space for the plan's row bounds and sibling append branches.
        // The restore block holds live bindings; rebuilt stores use their
        // own workspace, even when a slot is larger than this block.
        let overhead = size_of::<Arena>() + size_of::<Slot>() + 32;
        let restore_share =
            (arena.remaining().min(64 << 10) / (CURSOR_CHECKPOINTS + 6)).saturating_sub(overhead);
        let restored = arena.alloc_front_block(4 * restore_share)?;
        let bytes = if slots == CURSOR_CHECKPOINTS {
            restore_share
        } else {
            (arena.remaining() / (slots + 1)).saturating_sub(overhead)
        };
        let first = arena.alloc_front_block(bytes)?;
        let slots = arena.alloc_slice_with(slots, |_| Slot {
            arena: first,
            start: first.mark(),
            position: None,
        })?;
        for slot in &mut slots[1..] {
            slot.arena = arena.alloc_front_block(bytes)?;
            slot.start = slot.arena.mark();
        }
        Ok(Self {
            slots,
            restored,
            restored_start: restored.mark(),
        })
    }
}

struct Capture<'s, 'a, 'p> {
    model: &'s ModeledJoin<'a>,
    records: &'s [Record<'a>],
    state: &'s Arena,
    rows: RowWriter<'p>,
    head: Option<&'p Node<'p>>,
}

impl<'p> Capture<'_, '_, 'p> {
    /// Returns whether every live node of the path can be saved.
    fn path(&mut self, id: u32) -> Result<bool, SqlError> {
        let arena = self.rows.arena;
        let path = self.model.plan.path(id);
        let position = match (&self.records[id as usize], path.kind) {
            (Record::Idle, PathKind::Unique { input, .. }) => return self.path(input),
            (Record::Idle, PathKind::Dummy) => return Ok(true),
            (
                Record::Scan {
                    record, projecting, ..
                },
                PathKind::Scan { .. },
            ) => {
                debug_assert!(!projecting);
                let saved =
                    record
                        .node
                        .bookmark(self.state, arena, record.param != Relids::EMPTY)?;
                NodePosition::Scan(arena.alloc(saved).map_err(|_| arena_full())?)
            }
            (Record::RetainedLateral(lateral), PathKind::Scan { .. }) => {
                let saved = lateral.bookmark(self.state, arena)?;
                NodePosition::Lateral(arena.alloc(saved).map_err(|_| arena_full())?)
            }
            (Record::NestLoop { phase, matched }, PathKind::NestLoop { outer, inner, .. }) => {
                if *phase != LoopPhase::Done && !self.path(outer)? {
                    return Ok(false);
                }
                if *phase == LoopPhase::Inner && !self.path(inner)? {
                    return Ok(false);
                }
                NodePosition::NestLoop(*phase, *matched)
            }
            (
                Record::Material {
                    at,
                    store,
                    filled: true,
                    ..
                },
                PathKind::Material { .. },
            ) => {
                let saved = if path.param != Relids::EMPTY {
                    Some(
                        &*arena
                            .alloc(StorePosition::save(store, arena)?)
                            .map_err(|_| arena_full())?,
                    )
                } else {
                    None
                };
                NodePosition::Material(*at, saved)
            }
            (Record::Unique { rows, at, .. }, PathKind::Unique { input, .. }) if rows.arranged => {
                let saved = (self.model.plan.path(input).param != Relids::EMPTY)
                    .then(|| OrderedPosition::save(rows, arena))
                    .transpose()?;
                NodePosition::Unique(*at, saved)
            }
            (Record::Memoize(memo), PathKind::Memoize { input, .. }) => {
                let width = relation_count(path.relids, self.model.rels.len());
                let Some(saved) = memo.bookmark(&mut self.rows, width)? else {
                    return Ok(false);
                };
                if matches!(saved, memo::Position::Input) && !self.path(input)? {
                    return Ok(false);
                }
                NodePosition::Memo(arena.alloc(saved).map_err(|_| arena_full())?)
            }
            (
                Record::HashJoin(hash),
                PathKind::HashJoin {
                    outer,
                    inner,
                    jointype,
                    ..
                },
            ) => {
                if hash.phase == HashPhase::Done {
                    NodePosition::HashDone
                } else if hash
                    .replay
                    .as_ref()
                    .is_some_and(hash::ReplayRows::can_bookmark)
                {
                    if hash.phase == HashPhase::Probe && !self.path(outer)? {
                        return Ok(false);
                    }
                    let saved = hash::Position::save(hash, jointype, &mut self.rows)?;
                    NodePosition::HashBatch(arena.alloc(saved).map_err(|_| arena_full())?)
                } else if self.model.plan.path(inner).param != Relids::EMPTY
                    || !hash.frozen && path.param != Relids::EMPTY
                {
                    match hash.phase {
                        HashPhase::Probe if !self.path(outer)? => return Ok(false),
                        HashPhase::Probe | HashPhase::ProbeBatch | HashPhase::Fill { .. } => {}
                        _ => return Ok(false),
                    }
                    let saved = RebuiltHash::save(hash, arena)?;
                    NodePosition::RebuiltHash(arena.alloc(saved).map_err(|_| arena_full())?)
                } else {
                    if !hash.frozen {
                        return Ok(false);
                    }
                    let saved = match hash.phase {
                        HashPhase::Probe => {
                            if !self.path(outer)? {
                                return Ok(false);
                            }
                            let table = hash.table.as_ref().expect("a kept hash table");
                            let matched = (jointype.fills_inner()
                                || jointype == JoinType::RightSemi)
                                .then(|| table.save_matches(arena))
                                .transpose()?;
                            HashPosition::Probe {
                                probe: hash.probe,
                                matched,
                            }
                        }
                        HashPhase::Fill {
                            then: AfterFill::Done,
                        } => HashPosition::Fill(
                            arena
                                .alloc_slice_copy(&hash.fill.as_slice()[hash.at..])
                                .map_err(|_| arena_full())?,
                        ),
                        _ => return Ok(false),
                    };
                    NodePosition::Hash(arena.alloc(saved).map_err(|_| arena_full())?)
                }
            }
            (Record::MergeJoin(merge), PathKind::MergeJoin { outer, inner, .. }) => {
                if merge.reads_outer() && !self.path(outer)? {
                    return Ok(false);
                }
                let saved = merge.bookmark(
                    &mut self.rows,
                    self.model.plan.path(outer).param,
                    self.model.plan.path(inner).param,
                )?;
                NodePosition::Merge(arena.alloc(saved).map_err(|_| arena_full())?)
            }
            _ => return Ok(false),
        };
        self.head = Some(
            arena
                .alloc(Node {
                    id,
                    position,
                    next: self.head,
                })
                .map_err(|_| arena_full())?,
        );
        Ok(true)
    }
}

impl<'a> ModeledPull<'a> {
    #[cfg(test)]
    pub(crate) fn current_hash_batch(&self, id: u32) -> u32 {
        let Record::HashJoin(hash) = &self.records[id as usize] else {
            panic!("a hash join's record");
        };
        hash.table.as_ref().expect("an active batch").state.current
    }

    pub(crate) fn save_checkpoint(
        &mut self,
        state: &Arena,
        storage: CheckpointStorage<'a>,
        index: usize,
    ) -> Result<bool, SqlError> {
        debug_assert!(!self.current && !self.done);
        let mark = storage.arena.mark();
        let fresh = self.checkpoints.is_none();
        if fresh {
            let Ok(saved) = Checkpoints::allocate(storage) else {
                // SAFETY: the failed allocation returned no references.
                unsafe { storage.arena.rewind_to(mark) };
                return Ok(false);
            };
            self.checkpoints = Some(saved);
        }
        let checkpoints = self.checkpoints.as_mut().expect("allocated checkpoints");
        let slot = &mut checkpoints.slots[index];
        slot.position = None;
        // SAFETY: the previous position in this slot is no longer reachable.
        // Running nodes use the copies in the independent restore block.
        unsafe { slot.arena.rewind_to(slot.start) };
        let mut capture = Capture {
            model: &self.model,
            records: self.records.as_slice(),
            state,
            rows: RowWriter {
                arena: slot.arena,
                restore_bytes: checkpoints.restored.capacity(),
            },
            head: None,
        };
        let result = capture.path(self.model.plan.top).and_then(|saved| {
            if saved {
                Ok(Some(Position {
                    bound: capture.rows.save(self.bound)?,
                    nodes: capture.head,
                }))
            } else {
                Ok(None)
            }
        });
        if fresh && !matches!(result, Ok(Some(_))) {
            self.checkpoints = None;
            // SAFETY: this plan has not published a position, and no
            // running node refers to the slots or the restore block.
            unsafe { storage.arena.rewind_to(mark) };
        }
        match result {
            Ok(Some(saved)) => {
                self.checkpoints
                    .as_mut()
                    .expect("allocated checkpoints")
                    .slots[index]
                    .position = Some(saved);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(error) if error.sqlstate == sqlstate::PROGRAM_LIMIT_EXCEEDED => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn restore_checkpoint(
        &mut self,
        state: &Arena,
        index: usize,
    ) -> Result<(), SqlError> {
        self.rewind(state)?;
        let checkpoints = self.checkpoints.as_ref().expect("published checkpoints");
        let position = checkpoints.slots[index]
            .position
            .expect("published join position");
        // SAFETY: rewind released the previous bindings. The saved rows
        // live in slot memory and the restore block is separate.
        unsafe { checkpoints.restored.rewind_to(checkpoints.restored_start) };
        restore_rows(self.bound, position.bound, checkpoints.restored)?;
        // The restored bindings live outside the scan arena. Each live node
        // can release rows read after it from this common frontier.
        let row_start = state.mark();
        let mut next = position.nodes;
        while let Some(node) = next {
            match (
                &mut self.records.as_mut_slice()[node.id as usize],
                node.position,
            ) {
                (Record::Scan { record, mark, .. }, NodePosition::Scan(saved)) => {
                    record.node.restore_bookmark(state, *saved)?;
                    *mark = Some(row_start);
                }
                (Record::RetainedLateral(lateral), NodePosition::Lateral(saved)) => {
                    lateral.restore_bookmark(state, *saved, row_start)?;
                }
                (Record::NestLoop { phase, matched }, NodePosition::NestLoop(saved, met)) => {
                    (*phase, *matched) = (saved, met);
                }
                (
                    Record::Material {
                        at,
                        mark,
                        store,
                        filled,
                        ..
                    },
                    NodePosition::Material(saved, rows),
                ) => {
                    if let Some(rows) = rows {
                        rows.restore(store)?;
                    }
                    *filled = true;
                    *at = saved;
                    *mark = Some(row_start);
                }
                (Record::Unique { at, mark, rows, .. }, NodePosition::Unique(saved, store)) => {
                    if let Some(store) = store {
                        store.restore(rows)?;
                    }
                    *at = saved;
                    *mark = Some(row_start);
                }
                (Record::HashJoin(hash), NodePosition::Hash(saved)) => {
                    hash.inner_mark = Some(row_start);
                    match *saved {
                        HashPosition::Probe { probe, matched } => {
                            hash.phase = HashPhase::Probe;
                            hash.probe = probe;
                            if let Some(matched) = matched {
                                hash.table
                                    .as_mut()
                                    .expect("a kept hash table")
                                    .restore_matches(matched);
                            }
                        }
                        HashPosition::Fill(fill) => {
                            hash.phase = HashPhase::Fill {
                                then: AfterFill::Done,
                            };
                            hash.fill.extend_from_slice(fill).map_err(store_full)?;
                        }
                    }
                }
                (Record::HashJoin(hash), NodePosition::HashDone) => hash.phase = HashPhase::Done,
                (Record::HashJoin(hash), NodePosition::HashBatch(saved)) => {
                    hash.resume = Some(saved.copy_into(checkpoints.restored)?);
                    hash.outer_mark = Some(row_start);
                    hash.inner_mark = Some(row_start);
                }
                (Record::HashJoin(hash), NodePosition::RebuiltHash(saved)) => {
                    saved.restore(hash, row_start)?;
                }
                (Record::MergeJoin(merge), NodePosition::Merge(saved)) => {
                    merge.restore_bookmark(*saved, checkpoints.restored, row_start)?;
                }
                (Record::Memoize(memo), NodePosition::Memo(saved)) => {
                    memo.restore_bookmark(row_start, *saved, checkpoints.restored)?;
                }
                _ => unreachable!("a saved position belongs to the same plan node"),
            }
            next = node.next;
        }
        Ok(())
    }
}
