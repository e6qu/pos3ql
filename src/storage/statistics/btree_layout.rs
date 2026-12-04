//! pos3ql's estimate of a btree's pages, which `pg_class.relpages` of a
//! freshly built btree and the planner's page and height inputs use: the
//! entries packed into 8 kB leaves filled to the index's fillfactor, each
//! further level holding one pivot of average entry size per page below,
//! up to a single root, and a metapage. pos3ql stores no btree pages, so
//! this is its own figure and not PostgreSQL's page layout.

/// `PageGetFreeSpace` of an empty btree page: 8 kB less the page header
/// and the btree special space.
const PAGE_SPACE: u64 = 8192 - 24 - 16;
/// A line pointer.
const LINE_POINTER: u64 = 4;
/// `BTREE_NONLEAF_FILLFACTOR`.
const INNER_FILLFACTOR: u64 = 70;
/// `BTREE_DEFAULT_FILLFACTOR`.
pub(crate) const DEFAULT_FILLFACTOR: u8 = 90;

/// A built btree's pages (the metapage included), the level of its root
/// (`btm_level`, 0 for a root leaf) and its leaf pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BtreeLayout {
    pub(crate) pages: u64,
    pub(crate) height: u32,
    pub(crate) leaves: u64,
}

impl BtreeLayout {
    /// An index without tuples: its metapage alone.
    pub(crate) const EMPTY: Self = Self {
        pages: 1,
        height: 0,
        leaves: 0,
    };

    /// The estimate for `entries` entries whose tuples take `bytes` bytes
    /// in all (each maximally aligned), at the index's `fillfactor`.
    pub(crate) fn estimate(entries: u64, bytes: u64, fillfactor: u8) -> Self {
        if entries == 0 {
            return Self::EMPTY;
        }
        let used = bytes.saturating_add(entries.saturating_mul(LINE_POINTER));
        let leaf_space = (PAGE_SPACE * u64::from(fillfactor.clamp(10, 100)) / 100).max(1);
        let leaves = used.div_ceil(leaf_space).max(1);
        let pivot = (used / entries).max(LINE_POINTER + 8);
        let fanout = (PAGE_SPACE * INNER_FILLFACTOR / 100 / pivot).max(2);
        let mut pages = 1 + leaves;
        let mut level = leaves;
        let mut height = 0u32;
        while level > 1 {
            level = level.div_ceil(fanout);
            pages = pages.saturating_add(level);
            height += 1;
        }
        Self {
            pages,
            height,
            leaves,
        }
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    #[test]
    fn estimates_grow_with_entries_and_fillfactor() {
        assert_eq!(BtreeLayout::estimate(0, 0, 90), BtreeLayout::EMPTY);
        let one = BtreeLayout::estimate(1, 16, 90);
        assert_eq!((one.pages, one.height, one.leaves), (2, 0, 1));
        // 6,000 int4 entries of 16 bytes and their line pointers:
        // 120,000 bytes over 7,336-byte leaves, under one root.
        let ints = BtreeLayout::estimate(6000, 96_000, 90);
        assert_eq!((ints.pages, ints.height, ints.leaves), (19, 1, 17));
        let half = BtreeLayout::estimate(6000, 96_000, 50);
        assert!(half.leaves > ints.leaves);
        let many = BtreeLayout::estimate(10_000_000, 160_000_000, 90);
        assert_eq!(many.height, 2);
    }
}
