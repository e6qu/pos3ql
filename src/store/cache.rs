//! A fixed RAM cache of verified immutable block payloads.
//!
//! Ordinary writes reach the backing store before admission. Maintenance can
//! also admit a verified download without repeating its upload. Frames are
//! never dirty; eviction loses only the reusable copy.
//!
//! CLOCK eviction uses one reference bit per frame and a bounded hand sweep.
//! Design reference: TigerBeetle's grid cache. Frame storage and the identity
//! index are reserved at startup and never grow.

use crate::mem::budget::{Budget, BudgetError};
use crate::mem::fixed_map::FixedMap;

use super::{BlockId, BlockIoStats, BlockStore, BlockType, MAX_PAYLOAD, StoreError};

/// What a frame is holding, if anything.
#[derive(Clone, Copy)]
struct Frame {
    id: Option<BlockId>,
    len: usize,
    /// The framed type, kept because a compressed block cached here must
    /// still say so when served back.
    block_type: BlockType,
    /// Touched since the hand last passed. CLOCK clears it rather than evicting
    /// on the first sweep, so a block used twice survives one round of pressure.
    referenced: bool,
}

/// How the cache has been doing. Surfaced rather than kept internal: a cache
/// whose hit ratio cannot be seen is a cache nobody can size.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct CacheStats {
    pub(crate) hits: u64,
    pub(crate) misses: u64,
    pub(crate) evictions: u64,
    /// Blocks admitted on a write-through rather than on a miss.
    pub(crate) insertions: u64,
}

/// The block reads a thread made: `hits` the RAM cache served, `reads`
/// fetched from the local disk cache or object storage. `EXPLAIN (ANALYZE,
/// BUFFERS)` reports their change while each plan node runs.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct ThreadBlocks {
    pub(crate) hits: u64,
    pub(crate) reads: u64,
}

std::thread_local! {
    static THREAD_BLOCKS: core::cell::Cell<ThreadBlocks> =
        const { core::cell::Cell::new(ThreadBlocks { hits: 0, reads: 0 }) };
}

/// This thread's block read counts, which move with the engine between SQL
/// threads (see `crate::sql::thread_carry`).
#[derive(Clone, Copy)]
pub(crate) struct ThreadCarry(ThreadBlocks);

/// The values a thread that never ran SQL holds: a new connection's.
pub(crate) fn fresh_thread_carry() -> ThreadCarry {
    ThreadCarry(ThreadBlocks::default())
}

pub(crate) fn take_thread_carry() -> ThreadCarry {
    ThreadCarry(THREAD_BLOCKS.with(core::cell::Cell::get))
}

pub(crate) fn put_thread_carry(ThreadCarry(blocks): ThreadCarry) {
    THREAD_BLOCKS.with(|cell| cell.set(blocks));
}

/// The block reads the calling thread has made so far.
pub(crate) fn thread_blocks() -> ThreadBlocks {
    THREAD_BLOCKS.with(core::cell::Cell::get)
}

fn count_thread_hit() {
    THREAD_BLOCKS.with(|blocks| {
        let mut held = blocks.get();
        held.hits = held.hits.wrapping_add(1);
        blocks.set(held);
    });
}

/// Counts a block read the RAM cache did not serve.
pub(super) fn count_thread_read() {
    THREAD_BLOCKS.with(|blocks| {
        let mut held = blocks.get();
        held.reads = held.reads.wrapping_add(1);
        blocks.set(held);
    });
}

pub(crate) struct BlockCache<S: BlockStore> {
    inner: S,
    /// One slot per frame, each `MAX_PAYLOAD` wide. Payloads are cached rather
    /// than framed blocks: the block was verified on the way in, so keeping the
    /// header would be storing what has already been checked.
    slots: Box<[u8]>,
    frames: Box<[Frame]>,
    /// Identity to frame index, so a hit is a lookup rather than a scan.
    index: FixedMap<BlockId, usize>,
    /// The CLOCK hand.
    hand: usize,
    stats: CacheStats,
}

impl<S: BlockStore> BlockCache<S> {
    pub(crate) fn budget_bytes(frame_count: usize) -> usize {
        frame_count
            .saturating_mul(MAX_PAYLOAD.saturating_add(size_of::<Frame>()))
            .saturating_add(FixedMap::<BlockId, usize>::budget_bytes(frame_count))
    }

    pub(crate) fn inner_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    /// Reserves `frame_count` frames. The budget is drawn once here, so the
    /// cache's size is decided at startup and never afterwards.
    pub(crate) fn new(
        budget: &mut Budget,
        what: &'static str,
        inner: S,
        frame_count: usize,
    ) -> Result<Self, BudgetError> {
        assert!(
            frame_count > 0,
            "a cache with no frames would miss on every read"
        );
        budget.draw_array(frame_count, MAX_PAYLOAD, what)?;
        budget.draw_array(frame_count, size_of::<Frame>(), what)?;
        let index = FixedMap::new(budget, what, frame_count)?;
        Ok(Self {
            inner,
            slots: vec![0u8; frame_count * MAX_PAYLOAD].into_boxed_slice(),
            frames: vec![
                Frame {
                    id: None,
                    len: 0,
                    block_type: BlockType::SstData,
                    referenced: false
                };
                frame_count
            ]
            .into_boxed_slice(),
            index,
            hand: 0,
            stats: CacheStats::default(),
        })
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> CacheStats {
        self.stats
    }

    /// How many frames a byte budget buys. Zero bytes buys no cache, which the
    /// constructor refuses — a caller that wants none should not build one.
    pub(crate) fn frames_for(bytes: usize) -> usize {
        bytes / MAX_PAYLOAD
    }

    /// Whether the block is resident in a frame, as distinct from reachable
    /// through the store behind. Only the tests care about the difference —
    /// every caller should see a cache as an accelerator, not a directory.
    #[cfg(test)]
    fn contains_in_cache(&self, id: &BlockId) -> bool {
        self.index.get(id).is_some()
    }

    /// Drops a resident block as an eviction would; whether it was resident.
    #[cfg(test)]
    pub(crate) fn evict(&mut self, id: &BlockId) -> bool {
        let Some(frame) = self.index.remove(id) else {
            return false;
        };
        self.frames[frame].id = None;
        self.frames[frame].referenced = false;
        true
    }

    /// Probe RAM without consuming another owner's remote read.
    pub(crate) fn get_cached(
        &mut self,
        id: &BlockId,
        into: &mut [u8],
    ) -> Result<Option<(usize, BlockType)>, StoreError> {
        if let Some(&frame) = self.index.get(id) {
            let len = self.frames[frame].len;
            if into.len() < len {
                return Err(StoreError::BufferTooSmall);
            }
            into[..len].copy_from_slice(&self.slot(frame)[..len]);
            self.frames[frame].referenced = true;
            self.stats.hits += 1;
            return Ok(Some((len, self.frames[frame].block_type)));
        }
        Ok(None)
    }

    fn slot(&self, frame: usize) -> &[u8] {
        &self.slots[frame * MAX_PAYLOAD..(frame + 1) * MAX_PAYLOAD]
    }

    /// Chooses a frame, evicting the one the hand settles on. The sweep is
    /// bounded: every frame's bit is cleared in at most one full pass, so a
    /// second pass must find one to take.
    fn claim_frame(&mut self) -> usize {
        loop {
            let at = self.hand;
            self.hand = (self.hand + 1) % self.frames.len();
            if self.frames[at].referenced {
                self.frames[at].referenced = false;
                continue;
            }
            if let Some(evicted) = self.frames[at].id.take() {
                self.index.remove(&evicted);
                self.stats.evictions += 1;
            }
            return at;
        }
    }

    pub(super) fn admit(&mut self, id: BlockId, block_type: BlockType, payload: &[u8]) {
        if self.index.get(&id).is_some() {
            return;
        }
        // A payload too large for a frame is simply not cached; it still
        // reached the caller from the store, so nothing is lost but the reuse.
        if payload.len() > MAX_PAYLOAD {
            return;
        }
        let frame = self.claim_frame();
        self.slots[frame * MAX_PAYLOAD..frame * MAX_PAYLOAD + payload.len()]
            .copy_from_slice(payload);
        self.frames[frame] = Frame {
            id: Some(id),
            len: payload.len(),
            block_type,
            referenced: true,
        };
        // The index has one slot per frame and the frame was just freed, so
        // this cannot overflow; a failure would mean the two disagree.
        self.index
            .insert(id, frame)
            .expect("index has a slot per frame");
    }
}

impl<S: BlockStore> BlockStore for BlockCache<S> {
    /// Writes through, then remembers. The store is what makes a block durable,
    /// so it decides first; caching a block the store rejected would serve reads
    /// of something that was never written.
    fn put(
        &mut self,
        payload: &[u8],
        block_type: BlockType,
        lsn: u64,
    ) -> Result<BlockId, StoreError> {
        let id = self.inner.put(payload, block_type, lsn)?;
        if self.index.get(&id).is_none() {
            self.admit(id, block_type, payload);
            self.stats.insertions += 1;
        }
        Ok(id)
    }

    fn get(&mut self, id: &BlockId, into: &mut [u8]) -> Result<(usize, BlockType), StoreError> {
        if let Some(block) = self.get_cached(id, into)? {
            self.inner.release_read(id);
            count_thread_hit();
            return Ok(block);
        }
        self.stats.misses += 1;
        count_thread_read();
        let (len, block_type) = self.inner.get(id, into)?;
        // Admitted from the caller's buffer, which now holds exactly the block
        // the store returned and verified.
        self.admit(*id, block_type, &into[..len]);
        Ok((len, block_type))
    }

    fn get_packed(
        &mut self,
        container: &BlockId,
        offset: usize,
        length: usize,
        expected: &BlockId,
        into: &mut [u8],
        scratch: &mut [u8],
    ) -> Result<(usize, BlockType), StoreError> {
        if self.index.get(expected).is_some() {
            return self.get(expected, into);
        }
        self.stats.misses += 1;
        count_thread_read();
        let (len, block_type) = self
            .inner
            .get_packed(container, offset, length, expected, into, scratch)?;
        self.admit(*expected, block_type, &into[..len]);
        Ok((len, block_type))
    }

    fn prefetch(&mut self, id: &BlockId) -> Result<super::PrefetchState, StoreError> {
        if self.index.get(id).is_none() {
            return self.inner.prefetch(id);
        }
        self.inner.release_read(id);
        Ok(super::PrefetchState::Reused)
    }

    fn take_prefetch(
        &mut self,
        id: &BlockId,
        into: &mut [u8],
    ) -> Result<Option<(usize, BlockType)>, StoreError> {
        if self.index.get(id).is_some() {
            return self.get(id, into).map(Some);
        }
        let Some((len, block_type)) = self.inner.take_prefetch(id, into)? else {
            return Ok(None);
        };
        count_thread_read();
        self.admit(*id, block_type, &into[..len]);
        Ok(Some((len, block_type)))
    }

    #[cfg(test)]
    fn contains(&mut self, id: &BlockId) -> Result<bool, StoreError> {
        if self.index.get(id).is_some() {
            return Ok(true);
        }
        self.inner.contains(id)
    }

    delegate_async_block_reads!();

    fn io_stats(&self) -> BlockIoStats {
        let mut stats = self.inner.io_stats();
        stats.ram_hits = stats.ram_hits.saturating_add(self.stats.hits);
        stats.ram_misses = stats.ram_misses.saturating_add(self.stats.misses);
        stats
    }
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::super::memory::MemoryBlockStore;
    use super::*;

    fn cache(frames: usize) -> BlockCache<MemoryBlockStore> {
        let mut budget = Budget::new((frames + 4) * MAX_PAYLOAD + (16 << 20));
        let inner =
            MemoryBlockStore::new(&mut budget, "test store", 4 << 20, 256).expect("store fits");
        BlockCache::new(&mut budget, "test cache", inner, frames).expect("cache fits")
    }

    fn read(c: &mut BlockCache<MemoryBlockStore>, id: &BlockId) -> Vec<u8> {
        let mut out = vec![0u8; 4096];
        let (n, _) = c.get(id, &mut out).expect("reads");
        out.truncate(n);
        out
    }

    #[test]
    fn a_written_block_is_served_without_reaching_the_store() {
        let mut c = cache(4);
        let id = c.put(b"written through", BlockType::SstData, 1).unwrap();
        assert_eq!(c.stats().insertions, 1);
        assert_eq!(read(&mut c, &id), b"written through");
        assert_eq!(c.stats().hits, 1);
        assert_eq!(c.stats().misses, 0);
    }

    #[test]
    fn a_miss_fetches_then_serves_from_the_cache() {
        let mut c = cache(4);
        // Written straight to the store, so the cache has never seen it.
        let id = c.inner.put(b"cold block", BlockType::SstData, 1).unwrap();
        assert_eq!(read(&mut c, &id), b"cold block");
        assert_eq!(c.stats().misses, 1);
        assert_eq!(read(&mut c, &id), b"cold block");
        assert_eq!(
            c.stats().hits,
            1,
            "the second read was served from the frame"
        );
    }

    #[test]
    fn a_packed_extent_is_cached_by_its_logical_identity() {
        let mut c = cache(4);
        let mut framed = [0u8; super::super::BLOCK_SIZE];
        let (logical, framed_len) = super::super::encode(
            b"range payload",
            BlockType::SstDataPaxColumnV1,
            0,
            &mut framed,
        )
        .unwrap();
        let container = c
            .inner
            .put(&framed[..framed_len], BlockType::SstPackedContainerV1, 0)
            .unwrap();
        let mut output = [0u8; 64];
        let mut scratch = [0u8; super::super::BLOCK_SIZE];
        let (len, kind) = c
            .get_packed(
                &container,
                0,
                framed_len,
                &logical,
                &mut output,
                &mut scratch,
            )
            .unwrap();
        assert_eq!(kind, BlockType::SstDataPaxColumnV1);
        assert_eq!(&output[..len], b"range payload");
        assert_eq!(c.stats().misses, 1);

        let (len, kind) = c
            .get_packed(
                &container,
                0,
                framed_len,
                &logical,
                &mut output,
                &mut scratch,
            )
            .unwrap();
        assert_eq!(kind, BlockType::SstDataPaxColumnV1);
        assert_eq!(&output[..len], b"range payload");
        assert_eq!(c.stats().hits, 1);
        assert_eq!(c.stats().misses, 1);
    }

    #[test]
    fn eviction_loses_nothing_because_the_store_still_has_it() {
        // The property that makes a cache safe to evict from: every block here
        // is re-fetchable, so pressure costs time and never data.
        let mut c = cache(2);
        let ids: Vec<_> = (0..6u8)
            .map(|i| c.put(&[i; 64], BlockType::SstData, i as u64).unwrap())
            .collect();
        assert!(
            c.stats().evictions > 0,
            "six blocks through two frames must evict"
        );
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(read(&mut c, id), vec![i as u8; 64], "block {i} was lost");
        }
    }

    #[test]
    fn a_reused_block_outlives_an_untouched_neighbour() {
        // CLOCK's point: the referenced bit buys a block one reprieve. It only
        // shows when some frames are unreferenced — with every bit set the hand
        // clears them all and takes the first, which is FIFO and correct. So
        // the bits are cleared by a sweep first, then one block is touched, and
        // the next eviction must fall on a neighbour rather than on it.
        let mut c = cache(3);
        let a = c.put(b"aaaa", BlockType::SstData, 0).unwrap();
        let b = c.put(b"bbbb", BlockType::SstData, 1).unwrap();
        let d = c.put(b"dddd", BlockType::SstData, 2).unwrap();
        // One more admission sweeps the hand across all three, clearing them,
        // and evicts `a` — leaving `b` and `d` resident with their bits down.
        c.put(b"eeee", BlockType::SstData, 3).unwrap();
        assert!(
            !c.contains_in_cache(&a),
            "the sweep should have taken the oldest"
        );
        // Touch `b`, so the hand must pass over it and take `d` instead.
        assert_eq!(read(&mut c, &b), b"bbbb");
        c.put(b"ffff", BlockType::SstData, 4).unwrap();
        assert!(
            c.contains_in_cache(&b),
            "a touched block was evicted before an untouched one"
        );
        assert!(
            !c.contains_in_cache(&d),
            "the untouched neighbour should have gone"
        );
    }

    #[test]
    fn the_cache_never_answers_for_a_block_the_store_rejected() {
        // A store at its limit must not leave the cache serving a block that
        // was never stored.
        let mut budget = Budget::new(64 * MAX_PAYLOAD);
        let inner = MemoryBlockStore::new(&mut budget, "tiny store", 1024, 8).expect("fits");
        let mut c = BlockCache::new(&mut budget, "cache", inner, 4).expect("fits");
        let mut stored = 0;
        for i in 0..32u8 {
            if c.put(&[i; 256], BlockType::SstData, i as u64).is_ok() {
                stored += 1;
            } else {
                let id = BlockId::for_block(BlockType::SstData, &[i; 256]);
                assert!(
                    !c.contains(&id).unwrap(),
                    "cached a block the store refused"
                );
                break;
            }
        }
        assert!(stored > 0, "nothing was stored at all");
    }

    #[test]
    fn a_short_buffer_is_refused_on_a_hit_as_well_as_a_miss() {
        let mut c = cache(4);
        let id = c.put(b"0123456789", BlockType::SstData, 1).unwrap();
        let mut small = [0u8; 4];
        assert_eq!(
            c.get(&id, &mut small).err(),
            Some(StoreError::BufferTooSmall)
        );
        // And again once it is definitely a hit.
        assert_eq!(
            c.get(&id, &mut small).err(),
            Some(StoreError::BufferTooSmall)
        );
    }

    #[test]
    fn contains_answers_from_a_frame_and_falls_through_otherwise() {
        let mut c = cache(4);
        let cached = c.put(b"in a frame", BlockType::SstData, 1).unwrap();
        let uncached = c.inner.put(b"store only", BlockType::SstData, 2).unwrap();
        assert!(c.contains(&cached).unwrap());
        assert!(c.contains(&uncached).unwrap(), "a miss must ask the store");
        assert!(!c.contains(&BlockId::of(b"nowhere")).unwrap());
    }

    #[test]
    fn frames_for_a_budget_is_whole_frames() {
        assert_eq!(BlockCache::<MemoryBlockStore>::frames_for(0), 0);
        assert_eq!(
            BlockCache::<MemoryBlockStore>::frames_for(MAX_PAYLOAD - 1),
            0
        );
        assert_eq!(BlockCache::<MemoryBlockStore>::frames_for(MAX_PAYLOAD), 1);
        assert_eq!(
            BlockCache::<MemoryBlockStore>::frames_for(MAX_PAYLOAD * 3 + 7),
            3
        );
    }
}
