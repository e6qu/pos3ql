//! The retained prefix of a scanned subplan reading durable rows. Producers
//! append in scan order. Comparisons start at the beginning of the prefix
//! and pull another input row only after reaching its end.

use crate::mem::{arena::Arena, lease_pool::MutableSlice};
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql::external::{ExternalRun, ORDINAL_BYTES};
use crate::sql_err;
use crate::storage::Storage;

use super::{DeferredCteRead, DeferredProducer};

// Small, unfinished prefixes need no object writes. A full buffer becomes
// one immutable run. Existing run readers can probe it between portal pages.
const PREFIX_BYTES: usize = 64 << 10;

pub(super) fn pool_full(error: crate::mem::lease_pool::LeaseError) -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "quantified subquery exceeds plan build memory: {}",
        error
    )
}

pub(super) struct ColdQuantified<'a> {
    producer: *mut DeferredProducer<'a>,
    segments: MutableSlice<PrefixSegment>,
    pending: MutableSlice<u8>,
    complete: bool,
}

enum PrefixSegment {
    Run(ExternalRun),
    WideRow(MutableSlice<u8>),
}

impl<'a> ColdQuantified<'a> {
    pub(super) fn new(
        storage: &Storage,
        producer: *mut DeferredProducer<'a>,
    ) -> Result<Self, SqlError> {
        let pool = storage.plan_build();
        Ok(Self {
            producer,
            segments: pool.lease(0).map_err(pool_full)?,
            pending: pool.lease(0).map_err(pool_full)?,
            complete: false,
        })
    }

    pub(super) fn scan(
        &mut self,
        arena: &'a Arena,
        read: DeferredCteRead<'_, 'a>,
        visit: &mut impl FnMut(&[u8]) -> Result<bool, SqlError>,
    ) -> Result<(), SqlError> {
        let storage = read.storage;
        let material = super::instrument::node(super::instrument::Role::SublinkMaterialize);
        material.store_opened();
        if !self.read_prefix(storage, visit)? {
            return Ok(());
        }
        while !self.complete {
            // SAFETY: the statement arena drops this store before its
            // producer. The caller holds its exclusive RefCell borrow.
            let producer = unsafe { &mut *self.producer };
            match producer.next_row_with(
                arena,
                read,
                crate::storage::CursorScratch::Statement,
                |row| {
                    self.append(storage, row)?;
                    if material.measured() {
                        material.store_row(Some(super::postgres_memory::projected_tuple_len(
                            None, row, None,
                        )));
                    }
                    visit(row)
                },
            )? {
                Some(true) => {}
                Some(false) => break,
                None => {
                    self.flush(storage)?;
                    self.pending.clear();
                    self.complete = true;
                }
            }
        }
        Ok(())
    }

    fn read_prefix(
        &self,
        storage: &Storage,
        visit: &mut impl FnMut(&[u8]) -> Result<bool, SqlError>,
    ) -> Result<bool, SqlError> {
        for segment in self.segments.iter() {
            match segment {
                PrefixSegment::Run(run) => {
                    let access = storage.external_run_access()?;
                    let _rereads = access.rereads();
                    let mut reader = access.reader()?;
                    access.with_blocks(|blocks| reader.start(blocks, *run))?;
                    while let Some(row) = reader.row() {
                        super::check_timeout()?;
                        if !visit(row)? {
                            return Ok(false);
                        }
                        access.with_blocks(|blocks| reader.advance(blocks))?;
                    }
                }
                PrefixSegment::WideRow(row) => {
                    super::check_timeout()?;
                    if !visit(row)? {
                        return Ok(false);
                    }
                }
            }
        }
        for row in pending_rows(&self.pending) {
            super::check_timeout()?;
            if !visit(row)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn append(&mut self, storage: &Storage, row: &[u8]) -> Result<(), SqlError> {
        let size = row.len() + ORDINAL_BYTES;
        if self.pending.len() + size > PREFIX_BYTES {
            self.flush(storage)?;
        }
        // A run row must fit one object block. Keep wider projections in
        // the plan build pool so a scan can still compare them in order.
        if size > crate::store::MAX_INLINE_ROW {
            let mut bytes = storage.plan_build().lease(row.len()).map_err(pool_full)?;
            bytes.extend_from_slice(row).map_err(pool_full)?;
            return self
                .segments
                .push(PrefixSegment::WideRow(bytes))
                .map_err(pool_full);
        }
        if size > PREFIX_BYTES {
            return write_run(storage, &mut self.segments, core::iter::once(row));
        }
        self.pending
            .reserve_exact(PREFIX_BYTES)
            .map_err(pool_full)?;
        self.pending
            .extend_from_slice(&(row.len() as u64).to_le_bytes())
            .map_err(pool_full)?;
        self.pending.extend_from_slice(row).map_err(pool_full)
    }

    fn flush(&mut self, storage: &Storage) -> Result<(), SqlError> {
        if !self.pending.is_empty() {
            write_run(storage, &mut self.segments, pending_rows(&self.pending))?;
            self.pending.truncate(0);
        }
        Ok(())
    }
}

fn pending_rows(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    core::iter::from_fn(move || {
        let (length, rest) = bytes.split_first_chunk::<ORDINAL_BYTES>()?;
        let (row, next) = rest.split_at(u64::from_le_bytes(*length) as usize);
        bytes = next;
        Some(row)
    })
}

fn write_run<'r>(
    storage: &Storage,
    segments: &mut MutableSlice<PrefixSegment>,
    rows: impl Iterator<Item = &'r [u8]>,
) -> Result<(), SqlError> {
    let mut writer = storage.external_sorter()?;
    writer.reset();
    // The pending buffer is smaller than the writer's byte and tuple
    // capacities. A large row is written alone. Both cases seal one run.
    if segments.len() == segments.capacity_entries() {
        let capacity = segments
            .len()
            .saturating_mul(2)
            .min(segments.max_entries())
            .max(segments.len() + 1);
        segments.reserve_exact(capacity).map_err(pool_full)?;
    }
    storage
        .with_block_store(|blocks| {
            writer.write_unmerged_runs(
                blocks,
                &mut |_, _| Ok(core::cmp::Ordering::Equal),
                0,
                rows,
                &mut |run| {
                    segments
                        .push_reserved(PrefixSegment::Run(run))
                        .map_err(pool_full)
                },
            )
        })
        .expect("a durable subquery store has a block store")?;
    Ok(())
}
