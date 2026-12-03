//! The blocks external query runs write, kept from file cleanup while a
//! statement, result stream, paged portal or cursor that could read them lives.
//!
//! A run is written and read inside SQL steps, while cleanup turns run
//! between steps. Cleanup decides a listed block is garbage from its keep-set,
//! then checks this log just before it deletes the block. Each write lands in
//! the generation current when it was made; a generation is forgotten only
//! once every file owner that started at or before it has ended. A false
//! positive only keeps a garbage block until a later pass.
//!
//! Blocks are content-addressed, so a run can write the very block cleanup is
//! deleting. The block in flight is fenced: a write of it reports
//! [`StoreError::NotReady`], and the statement writes it again after the
//! deletion completes.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::mem::budget::{Budget, BudgetError};
use crate::mem::mutex::Mutex;
use crate::store::{BlockId, StoreError};

/// Generations a long-lived owner can span before new writes share the
/// newest generation's filter.
const GENERATIONS: usize = 8;
/// Words of one generation's filter: one mebibit.
const WORDS: usize = 1 << 14;
const PROBES: usize = 3;

pub(super) struct RunFileLog {
    words: Box<[AtomicU64]>,
    /// The generation writes land in; advanced as each cleanup pass starts.
    current: AtomicU64,
    /// The oldest generation whose filter is kept.
    oldest: AtomicU64,
    /// The block cleanup is deleting.
    deleting: Mutex<Option<BlockId>>,
}

impl RunFileLog {
    pub(super) fn budget_bytes() -> usize {
        GENERATIONS * WORDS * size_of::<AtomicU64>()
    }

    pub(super) fn new(budget: &mut Budget) -> Result<Self, BudgetError> {
        budget.draw(Self::budget_bytes(), "external run file log")?;
        Ok(Self {
            words: (0..GENERATIONS * WORDS)
                .map(|_| AtomicU64::new(0))
                .collect(),
            current: AtomicU64::new(0),
            oldest: AtomicU64::new(0),
            deleting: Mutex::new(None),
        })
    }

    pub(super) fn generation(&self) -> u64 {
        self.current.load(Ordering::SeqCst)
    }

    fn probes(id: &BlockId) -> [usize; PROBES] {
        // Block identities are content hashes: their bytes are uniform.
        core::array::from_fn(|probe| {
            let bytes: [u8; 8] = id.0[probe * 8..probe * 8 + 8]
                .try_into()
                .expect("eight identity bytes");
            (u64::from_le_bytes(bytes) % (WORDS as u64 * 64)) as usize
        })
    }

    fn filter(&self, generation: u64) -> &[AtomicU64] {
        let start = (generation % GENERATIONS as u64) as usize * WORDS;
        &self.words[start..start + WORDS]
    }

    /// Records a block a run wrote, after its upload. A write of the block
    /// cleanup is deleting may be undone by that deletion, so it must be
    /// written again.
    pub(super) fn record(&self, id: &BlockId) -> Result<(), StoreError> {
        let filter = self.filter(self.generation());
        for bit in Self::probes(id) {
            filter[bit / 64].fetch_or(1 << (bit % 64), Ordering::SeqCst);
        }
        if *self.deleting.lock().expect("run file fence poisoned") == Some(*id) {
            return Err(StoreError::NotReady);
        }
        Ok(())
    }

    fn contains(&self, id: &BlockId) -> bool {
        let probes = Self::probes(id);
        (self.oldest.load(Ordering::SeqCst)..=self.generation()).any(|generation| {
            let filter = self.filter(generation);
            probes
                .iter()
                .all(|bit| filter[bit / 64].load(Ordering::SeqCst) & (1 << (bit % 64)) != 0)
        })
    }

    /// Fences `id` for deletion, unless a run may have written it. The fence
    /// is set before the check, so a write either shows in the check or sees
    /// the fence.
    pub(super) fn admit_deletion(&self, id: &BlockId) -> bool {
        *self.deleting.lock().expect("run file fence poisoned") = Some(*id);
        if self.contains(id) {
            self.end_deletion();
            return false;
        }
        true
    }

    pub(super) fn end_deletion(&self) {
        *self.deleting.lock().expect("run file fence poisoned") = None;
    }

    /// Forgets generations before `floor`, the oldest generation a live
    /// owner started in, and opens a new generation while one is free.
    /// Called under the owner registry's lock, which serializes owner starts.
    pub(super) fn advance(&self, floor: u64) {
        let current = self.generation();
        let floor = floor.min(current);
        for generation in self.oldest.load(Ordering::SeqCst)..floor {
            for word in self.filter(generation) {
                word.store(0, Ordering::SeqCst);
            }
        }
        self.oldest.store(floor, Ordering::SeqCst);
        if current + 1 - floor < GENERATIONS as u64 {
            self.current.store(current + 1, Ordering::SeqCst);
        }
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    fn block(seed: u8) -> BlockId {
        BlockId(core::array::from_fn(|index| {
            seed.wrapping_mul(31).wrapping_add(index as u8 * 7)
        }))
    }

    #[test]
    fn a_generation_is_forgotten_only_after_its_owners_end() {
        let mut budget = Budget::new(RunFileLog::budget_bytes());
        let log = RunFileLog::new(&mut budget).unwrap();
        let owner = log.generation();
        log.record(&block(1)).unwrap();
        // A pass while the writer's owner lives keeps its block.
        log.advance(owner);
        assert!(!log.admit_deletion(&block(1)));
        assert!(log.admit_deletion(&block(2)));
        log.end_deletion();
        // A later write lands in the newer generation.
        log.record(&block(3)).unwrap();
        log.advance(owner);
        assert!(!log.admit_deletion(&block(3)));
        // With no owner left, a pass forgets every finished generation.
        let current = log.generation();
        log.advance(current);
        assert!(log.admit_deletion(&block(1)));
        log.end_deletion();
        assert!(log.admit_deletion(&block(3)));
        log.end_deletion();
    }

    #[test]
    fn a_write_of_the_block_being_deleted_waits() {
        let mut budget = Budget::new(RunFileLog::budget_bytes());
        let log = RunFileLog::new(&mut budget).unwrap();
        assert!(log.admit_deletion(&block(4)));
        assert_eq!(log.record(&block(4)), Err(StoreError::NotReady));
        log.record(&block(5)).unwrap();
        log.end_deletion();
        log.record(&block(4)).unwrap();
    }

    #[test]
    fn a_long_lived_owner_keeps_new_writes_in_the_newest_generation() {
        let mut budget = Budget::new(RunFileLog::budget_bytes());
        let log = RunFileLog::new(&mut budget).unwrap();
        let owner = log.generation();
        for _ in 0..GENERATIONS * 2 {
            log.advance(owner);
        }
        assert_eq!(log.generation(), owner + GENERATIONS as u64 - 1);
        log.record(&block(6)).unwrap();
        log.advance(owner);
        assert!(!log.admit_deletion(&block(6)));
    }
}
