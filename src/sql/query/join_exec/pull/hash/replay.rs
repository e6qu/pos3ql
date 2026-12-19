//! A scrollable hash join retains the order of its build rows and the
//! outer rows it sends to other batches. It can reconstruct a batch from
//! these handles without reading its inputs or running earlier probes.

use super::*;
use crate::sql::query::index_paths::joins::HashSizing;

pub(in super::super) struct ReplayRows<'a> {
    arena: &'a Arena,
    rows: &'a mut [Hashed],
    len: usize,
    inner: Option<usize>,
    outer: usize,
    /// Once the journal fills, later rows can run normally. A seek back
    /// into the journal discards those unreferenced rows.
    tail: Option<(usize, usize)>,
    untracked: bool,
    skew_start: ArenaMark,
    skew: Option<InitialSkew<'a>>,
}

struct InitialSkew<'a> {
    length: u32,
    space: usize,
    slots: &'a [SkewSlot],
}

impl<'a> ReplayRows<'a> {
    pub(in super::super) fn new(arena: &'a Arena, bytes: usize) -> Option<Self> {
        if bytes < 2 * size_of::<Hashed>() {
            return None;
        }
        let mark = arena.mark();
        let arena = match arena.alloc_front_block(bytes) {
            Ok(block) => block,
            Err(_) => {
                // SAFETY: the failed allocation published no child arena.
                unsafe { arena.rewind_to(mark) };
                return None;
            }
        };
        let count = (arena.remaining() - arena.remaining() / 8) / size_of::<Hashed>();
        if count == 0 {
            return None;
        }
        let rows = arena
            .alloc_slice_with(count, |_| Hashed {
                row: 0,
                hash: 0,
                size: 0,
            })
            .ok()?;
        Some(Self {
            arena,
            rows,
            len: 0,
            inner: None,
            outer: 0,
            tail: None,
            untracked: false,
            skew_start: arena.mark(),
            skew: None,
        })
    }

    /// Statistic updates after DECLARE cannot affect an already built
    /// table's skew buckets when it is reconstructed.
    pub(in super::super) fn remember_layout(&mut self, table: &BatchStore<'_>) -> bool {
        if !table.state.skew_enabled {
            return true;
        }
        let Ok(slots) = self.arena.alloc_slice_copy(table.skew.as_slice()) else {
            return false;
        };
        self.skew = Some(InitialSkew {
            length: table.state.skew_length,
            space: table.state.skew_used - 16 * slots.len(),
            slots,
        });
        true
    }

    fn push(&mut self, row: Hashed) -> bool {
        let Some(slot) = self.rows.get_mut(self.len) else {
            return false;
        };
        *slot = row;
        self.len += 1;
        true
    }

    pub(in super::super) fn push_inner(&mut self, row: Hashed) -> bool {
        debug_assert!(self.inner.is_none());
        self.push(row)
    }

    pub(in super::super) fn finish_inner(&mut self) {
        self.inner = Some(self.len);
    }

    pub(in super::super) fn restart(&mut self) {
        if self.inner.is_none() {
            self.len = 0;
            self.skew = None;
            // SAFETY: the unfinished build published no position, and the
            // journal rows were allocated before this mark.
            unsafe { self.arena.rewind_to(self.skew_start) };
        }
        self.outer = 0;
        self.untracked = false;
    }

    pub(in super::super) fn ready(&self) -> bool {
        self.inner.is_some()
    }

    pub(in super::super) fn can_bookmark(&self) -> bool {
        self.ready() && !self.untracked
    }

    fn inner(&self) -> &[Hashed] {
        &self.rows[..self.inner.expect("a finished hash build")]
    }

    fn outer(&self) -> &[Hashed] {
        &self.rows[self.inner.expect("a finished hash build")..self.len]
    }

    /// Outer rows are recorded in the order batch zero sends them to
    /// later batches. Replaying a known prefix can reuse their encodings.
    pub(in super::super) fn save_outer(
        &mut self,
        store: &mut MaterialStore<'a>,
        cx: JoinContext<'_, 'a>,
        bound: &[Option<BaseRow<'a>>],
        relids: Relids,
        hash: u32,
    ) -> Result<Hashed, SqlError> {
        if let Some(&held) = self.outer().get(self.outer) {
            debug_assert_eq!(held.hash, hash);
            self.outer += 1;
            return Ok(held);
        }
        let end = (store.entries.len(), store.bytes.len());
        let hashed = Hashed {
            row: store.save(cx, bound, relids)?,
            hash,
            size: 0,
        };
        if self.push(hashed) {
            self.outer += 1;
        } else {
            self.tail.get_or_insert(end);
            self.untracked = true;
        }
        Ok(hashed)
    }
}

#[derive(Clone, Copy)]
pub(in super::super) struct Position<'a> {
    phase: HashPhase,
    batch: u32,
    outer: usize,
    at: usize,
    probe: Option<HashProbe>,
    matches: Option<&'a [u8]>,
}

impl<'a> Position<'a> {
    const START: Self = Self {
        phase: HashPhase::Probe,
        batch: 0,
        outer: 0,
        at: 0,
        probe: None,
        matches: None,
    };

    pub(in super::super) fn save(
        record: &HashRecord<'_>,
        jointype: JoinType,
        writer: &mut checkpoint::RowWriter<'a>,
    ) -> Result<Self, SqlError> {
        let table = record.table.as_ref().expect("a probed hash table");
        let matches = (jointype.fills_inner() || jointype == JoinType::RightSemi)
            .then(|| table.save_matches(writer.arena()))
            .transpose()?;
        if let Some(bits) = matches {
            writer.reserve_restore(bits.len())?;
        }
        Ok(Self {
            phase: record.phase,
            batch: table.state.current,
            outer: record.replay.as_ref().expect("a batch journal").outer,
            at: record.at,
            probe: record.probe,
            matches,
        })
    }

    pub(in super::super) fn copy_into<'r>(
        self,
        arena: &'r Arena,
    ) -> Result<Position<'r>, SqlError> {
        Ok(Position {
            phase: self.phase,
            batch: self.batch,
            outer: self.outer,
            at: self.at,
            probe: self.probe,
            matches: self
                .matches
                .map(|bits| {
                    arena
                        .alloc_slice_copy(bits)
                        .map(|copy| &*copy)
                        .map_err(|_| arena_full())
                })
                .transpose()?,
        })
    }
}

impl<'a> Step<'_, '_, 'a> {
    pub(in super::super) fn restore_hash_batch(
        &mut self,
        id: u32,
        sizing: HashSizing,
        jointype: JoinType,
    ) -> Result<(), SqlError> {
        let record = hash_record(self.records, id);
        let saved = record.resume.take().unwrap_or(Position::START);
        let replay = record.replay.as_mut().expect("a batch journal");
        if let Some((entries, bytes)) = replay.tail {
            record.store.entries.truncate(entries);
            record.store.bytes.truncate(bytes);
        }
        record.table = None;
        let mut table = BatchStore::new(&record.space, sizing)?;
        if let Some(skew) = &replay.skew {
            table.enable_skew(skew.length, skew.space);
            for &slot in skew.slots {
                table.take_skew_slot(slot)?;
            }
        }
        for &row in replay.inner() {
            table.insert(row)?;
            table.state.total += 1;
        }
        table.finish_build()?;
        let fill_outer = jointype.fills_outer();
        let fill_inner = jointype.fills_inner();
        if table.state.total == 0 && !fill_outer {
            record.phase = HashPhase::Done;
            return Ok(());
        }
        record.outer_start = table.state.batches;
        replay.outer = saved.outer;
        for &row in &replay.outer()[..saved.outer] {
            table.save_outer(table.batch_of(row.hash), row)?;
        }
        while table.state.current < saved.batch {
            for row in record.outer_rows.as_slice() {
                table.route_outer(*row)?;
            }
            table.state.skew_enabled = false;
            let batch = table
                .next_batch(
                    table.state.current,
                    record.outer_start,
                    fill_outer,
                    fill_inner,
                )
                .filter(|&batch| batch <= saved.batch)
                .ok_or_else(|| {
                    crate::sql_err!(
                        crate::sql::eval::sqlstate::INTERNAL_ERROR,
                        "saved hash batch is missing"
                    )
                })?;
            table.load(batch, &mut record.outer_rows)?;
        }
        if let Some(matches) = saved.matches {
            table.restore_matches(matches);
        }
        let routed = match saved.phase {
            HashPhase::ProbeBatch => saved.at,
            HashPhase::Fill { .. } => record.outer_rows.len(),
            _ => 0,
        };
        for row in &record.outer_rows.as_slice()[..routed] {
            table.route_outer(*row)?;
        }
        if matches!(saved.phase, HashPhase::Fill { .. }) {
            record.outer_rows.clear();
            table.unmatched(&mut record.fill)?;
        }
        record.phase = saved.phase;
        record.at = saved.at;
        record.probe = saved.probe;
        record.table = Some(table);
        Ok(())
    }
}
