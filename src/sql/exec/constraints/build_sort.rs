//! Unique B-tree index builds. PostgreSQL feeds the heap's live rows, in
//! heap order, to a tuplesort whose comparator raises the unique violation
//! for the first pair of equal keys it compares
//! (`comparetup_index_btree_tiebreak`). Which pair that is depends on the
//! in-memory quicksort's exact comparison order (`sort_template.h`), ported
//! here; the same sort is the build's O(n log n) duplicate check. A build
//! PostgreSQL would sort in parallel or across runs on disk compares other
//! pairs, so its duplicate is refused rather than misnamed. Rows enter in a
//! sequential scan's physical order, pos3ql's heap order.

use core::cmp::Ordering;

use crate::mem::arena::Arena;
use crate::sql::ast::{Collation, Expr};
use crate::sql::eval::{SqlError, compare_datums_collated, sqlstate};
use crate::sql::query::index_key_calls::KeyScope;
use crate::sql::types::Datum;
use crate::sql_err;
use crate::storage::{IndexOperatorClass, MAX_INDEX_COLS, SqlName, Storage};

use super::{DuplicateKey, RowKey};

/// PostgreSQL's default `maintenance_work_mem` (64 MB), which bounds an index
/// build's sort; pos3ql has no such setting.
const MAINTENANCE_WORK_MEM: i64 = 64 * 1024 * 1024;
/// `INITIAL_MEMTUPSIZE` and `sizeof(SortTuple)` on a 64-bit build.
const INITIAL_MEMTUPSIZE: i64 = 1024;
const SORT_TUPLE_BYTES: i64 = 24;
/// The header of an allocation-set chunk large enough for its own block.
const CHUNK_HEADER_BYTES: i64 = 8;
/// `min_parallel_table_scan_size`'s default in heap pages: from that heap size
/// PostgreSQL's default settings build an index with a parallel worker.
const PARALLEL_BUILD_PAGES: u64 = 1024;
/// A heap page's space for tuples, after its header.
const HEAP_PAGE_BYTES: u64 = 8192 - 24;

const fn maxalign(bytes: u64) -> u64 {
    (bytes + 7) & !7
}

/// How one key column orders its values.
#[derive(Clone, Copy)]
enum KeyOrder {
    Collated(Collation),
    /// A pattern operator class compares bytes, whatever the collation.
    Bytes,
    /// A catalog operator class's support function 1.
    Function(i32),
}

/// One key column: its order, direction and NULL placement.
#[derive(Clone, Copy)]
struct KeyColumn {
    order: KeyOrder,
    descending: bool,
    nulls_first: bool,
}

/// The unique key whose index a build sorts.
struct BuildKey<'a> {
    name: SqlName,
    columns: [u16; MAX_INDEX_COLS],
    expressions: [Option<&'a Expr<'a>>; MAX_INDEX_COLS],
    expression_texts: [Option<&'a str>; MAX_INDEX_COLS],
    order: [KeyColumn; MAX_INDEX_COLS],
    n_cols: usize,
    include_columns: [u16; MAX_INDEX_COLS],
    n_include_cols: usize,
    nulls_not_distinct: bool,
    predicate: Option<&'a Expr<'a>>,
    /// The index's identity, which keeps its keys' engine calls.
    index_oid: Option<u64>,
}

impl<'a> BuildKey<'a> {
    fn plain(name: SqlName, columns: &[u16], collations: &[Collation], distinct: bool) -> Self {
        let mut key = Self {
            name,
            columns: [0; MAX_INDEX_COLS],
            expressions: [None; MAX_INDEX_COLS],
            expression_texts: [None; MAX_INDEX_COLS],
            order: [KeyColumn {
                order: KeyOrder::Bytes,
                descending: false,
                nulls_first: false,
            }; MAX_INDEX_COLS],
            n_cols: columns.len(),
            include_columns: [0; MAX_INDEX_COLS],
            n_include_cols: 0,
            nulls_not_distinct: !distinct,
            predicate: None,
            index_oid: None,
        };
        key.columns[..columns.len()].copy_from_slice(columns);
        for (position, collation) in collations.iter().enumerate() {
            key.order[position].order = KeyOrder::Collated(*collation);
        }
        key
    }

    fn index(
        storage: &Storage,
        txid: u32,
        index: &crate::storage::IndexDef,
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let mut key = Self::plain(
            index.name_for(txid),
            &index.columns[..index.n_cols],
            &index.collations[..index.n_cols],
            !index.nulls_not_distinct,
        );
        key.index_oid = Some(crate::sql::query::index_key_calls::index_identity(
            index.name_for(txid).as_str(),
        ));
        let classes = super::resolve_index_operator_classes(index)?;
        for (position, class) in classes[..index.n_cols].iter().enumerate() {
            if let Some(source) = &index.expressions[position] {
                let source = arena
                    .alloc_str(source.as_str())
                    .map_err(|_| crate::sql::eval::arena_full())?;
                key.expression_texts[position] = Some(source);
                key.expressions[position] =
                    Some(super::super::expression_bindings::bound_index_expression(
                        source,
                        storage,
                        index,
                        crate::storage::ExpressionOwner::IndexKey(position as u8),
                        txid,
                        arena,
                    )?);
            }
            key.order[position] = KeyColumn {
                order: match class.expect("index operator class resolved") {
                    IndexOperatorClass::Btree(class) if class.is_pattern() => KeyOrder::Bytes,
                    IndexOperatorClass::Btree(_) => KeyOrder::Collated(index.collations[position]),
                    IndexOperatorClass::Catalog(oid) => {
                        let slot =
                            storage
                                .operator_class_slot_by_oid(oid, txid)
                                .ok_or_else(|| {
                                    sql_err!(
                                        sqlstate::UNDEFINED_OBJECT,
                                        "index operator class does not exist"
                                    )
                                })?;
                        KeyOrder::Function(
                            storage
                                .operator_class_for(slot, txid)
                                .comparison_function()
                                .ok_or_else(|| {
                                    sql_err!(
                                        sqlstate::UNDEFINED_OBJECT,
                                        "missing support function 1 for index operator class"
                                    )
                                })?
                                .function,
                        )
                    }
                    _ => {
                        return Err(sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "unique index key has no B-tree operator class"
                        ));
                    }
                },
                descending: index.descending[position],
                nulls_first: index.nulls_first[position],
            };
        }
        key.include_columns[..index.n_include_cols]
            .copy_from_slice(&index.include_columns[..index.n_include_cols]);
        key.n_include_cols = index.n_include_cols;
        key.predicate = index
            .predicate
            .map(|source| {
                super::super::expression_bindings::bound_index_expression(
                    source.as_str(),
                    storage,
                    index,
                    crate::storage::ExpressionOwner::IndexPredicate,
                    txid,
                    arena,
                )
            })
            .transpose()?;
        Ok(key)
    }
}

/// One live row's index entry: where its encoded key lies in the build's key
/// buffer and the bytes PostgreSQL's sort accounts for its index tuple, at
/// most.
#[derive(Clone, Copy)]
struct Entry {
    offset: u32,
    length: u32,
    tuple_bytes: u32,
}

/// Visits one live row the build indexes: its row identifier, its values and
/// its stored size.
pub(crate) type BuildRowVisit<'v> =
    dyn FnMut(u64, &[Datum<'_>], usize) -> Result<(), SqlError> + 'v;

/// Visits each live row the build indexes: in heap order when `ordered`,
/// otherwise in whatever order reads them cheapest.
pub(crate) type BuildRows<'r> =
    dyn FnMut(bool, &mut BuildRowVisit<'_>) -> Result<(), SqlError> + 'r;

/// Visits a layout's rows in any order, decoding at least the columns of
/// the mask when one is given (others may read as NULL).
pub(crate) type LayoutRows<'r> =
    dyn FnMut(Option<u64>, &mut BuildRowVisit<'_>) -> Result<(), SqlError> + 'r;

/// The unique and exclusion constraints a build checks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildKeys {
    /// Every key: REINDEX TABLE rebuilds all of a table's indexes.
    All,
    /// The key whose index has this OID.
    Oid(i32),
    /// Keys this statement adds, which have no index yet.
    Unindexed,
    /// One phase of a table rewrite's rebuild of every index.
    Rewrite(RebuildPhase),
}

/// A table rewrite rebuilds its constraints' indexes in OID order. ALTER
/// COLUMN TYPE first creates again, under new OIDs, each constraint index
/// that reads a retyped column (`ATPostAlterTypeCleanup`), so those build
/// last. `CREATE UNIQUE INDEX` indexes, whose keys name the table's columns
/// as they were, are rebuilt once the rewritten definition is in place.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RebuildPhase {
    /// Constraints that read no retyped column.
    Kept,
    /// Constraints that read one.
    Retyped,
}

impl BuildKeys {
    fn selects(self, oid: Option<i32>, index: bool, retyped: bool) -> bool {
        match self {
            Self::All => true,
            Self::Oid(selected) => oid == Some(selected),
            Self::Unindexed => oid.is_none(),
            Self::Rewrite(_) if index => false,
            Self::Rewrite(RebuildPhase::Kept) => !retyped,
            Self::Rewrite(RebuildPhase::Retyped) => retyped,
        }
    }
}

/// Builds `def`'s selected keys over `rows`, one at a time in index OID
/// order (a key without an index last, in definition order), as PostgreSQL
/// builds a table's indexes. A unique B-tree key sorts its entries with
/// PostgreSQL's comparison order, so the duplicate it reports is the first
/// equal pair PostgreSQL's sort compares, in O(n log n) comparisons;
/// `exclusion` checks an exclusion constraint, by position. `retyped` are
/// the columns a rewrite retypes. Returns whether any key was selected.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_sorted_builds<B: crate::storage::DefinitionBacking>(
    storage: &Storage,
    table_index: usize,
    txid: u32,
    def: &crate::storage::TableDefinition<B>,
    keys: BuildKeys,
    retyped: crate::storage::ColumnSet,
    rows: &mut BuildRows<'_>,
    exclusion: &mut dyn FnMut(usize) -> Result<(), SqlError>,
    arena: &Arena,
) -> Result<bool, SqlError> {
    let mut selected = false;
    let identity_oid =
        |identity: Option<crate::storage::RelationIdentity>| identity.map(|i| i.oid());
    // Whether an expression's text names a retyped column.
    let reads_retyped = |text: &str| -> Result<bool, SqlError> {
        if retyped == crate::storage::ColumnSet::EMPTY {
            return Ok(false);
        }
        let mark = arena.mark();
        let reads = crate::sql::parser::parse_expr(text, arena).map(|expression| {
            let mut reads = false;
            expression.for_each_column(&mut |name| {
                reads |= def
                    .column_index(name)
                    .is_some_and(|column| retyped.contains(column));
            });
            reads
        });
        // SAFETY: only the verdict leaves the parsed expression.
        unsafe { arena.rewind_to(mark) };
        reads
    };
    super::for_each_row_key(storage, def, txid, &mut |key| {
        let (oid, retyped_key) = match key {
            RowKey::Column(column) => (
                identity_oid(def.column_index_identity(column)),
                retyped.contains(column),
            ),
            RowKey::Table(key) => (
                identity_oid(key.index_identity),
                key.columns()
                    .iter()
                    .any(|column| retyped.contains(usize::from(*column))),
            ),
            RowKey::Exclusion(position) => {
                let exclusion = &def.exclusions()[position];
                let mut reads = false;
                for element in exclusion.elements() {
                    reads |= match element {
                        crate::storage::ExclusionElement::Column(column) => {
                            retyped.contains(usize::from(column))
                        }
                        crate::storage::ExclusionElement::Expression(text) => reads_retyped(text)?,
                    };
                }
                if let Some(predicate) = exclusion.predicate {
                    reads |= reads_retyped(predicate.as_str())?;
                }
                (identity_oid(exclusion.index_identity), reads)
            }
            RowKey::Index(index) => (Some(crate::sql::catalog::explicit_index_oid(index)), false),
        };
        if !keys.selects(oid, matches!(key, RowKey::Index(_)), retyped_key) {
            return Ok(());
        }
        selected = true;
        let mark = arena.mark();
        let checked = (|| {
            let key = match key {
                RowKey::Column(column) => {
                    let name = def.column_key_name(column).ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "inline unique key has no admitted name"
                        )
                    })?;
                    BuildKey::plain(
                        name,
                        &[column as u16],
                        &[def.columns()[column].collation],
                        true,
                    )
                }
                RowKey::Table(key) => {
                    let mut collations = [Collation::None; MAX_INDEX_COLS];
                    for (position, column) in key.columns().iter().enumerate() {
                        collations[position] = def.columns()[usize::from(*column)].collation;
                    }
                    BuildKey::plain(
                        key.name,
                        key.columns(),
                        &collations[..key.columns().len()],
                        !key.kind.nulls_not_distinct(),
                    )
                }
                RowKey::Index(index) => BuildKey::index(storage, txid, index, arena)?,
                RowKey::Exclusion(position) => return exclusion(position),
            };
            sort_entries(storage, table_index, txid, def, &key, rows, arena)
        })();
        // SAFETY: the key's bindings and entries are consumed by its sort;
        // only an owned error escapes.
        unsafe { arena.rewind_to(mark) };
        checked
    })?;
    Ok(selected)
}

/// Sorts `key`'s entries to find a duplicate, reading rows in any order; a
/// duplicate is then named by sorting them again in heap order, as
/// PostgreSQL's sort compares them, raising the error its comparator raises
/// at the first equal pair.
fn sort_entries<B: crate::storage::DefinitionBacking>(
    storage: &Storage,
    table_index: usize,
    txid: u32,
    def: &crate::storage::TableDefinition<B>,
    key: &BuildKey<'_>,
    rows: &mut BuildRows<'_>,
    arena: &Arena,
) -> Result<(), SqlError> {
    let mut duplicate = false;
    let mark = arena.mark();
    let detected = sort_once(
        storage,
        table_index,
        txid,
        def,
        key,
        rows,
        false,
        &mut duplicate,
        arena,
    );
    // SAFETY: the detection sort's entries and keys are consumed by it; only
    // an owned error escapes.
    unsafe { arena.rewind_to(mark) };
    match detected {
        Err(_) if duplicate => {
            crate::sql::eval::take_diagnostic();
            let mut named = false;
            sort_once(
                storage,
                table_index,
                txid,
                def,
                key,
                rows,
                true,
                &mut named,
                arena,
            )?;
            Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "unique index \"{}\" has a duplicate its heap-order sort does not compare",
                key.name.as_str()
            ))
        }
        detected => detected,
    }
}

/// One sort of `key`'s entries, in heap order when `ordered`. Each entry
/// keeps only its encoded key in one buffer sized by a first pass over the
/// rows; a comparison decodes the two keys it reads. `duplicate` records
/// that the error returned is the comparator's unique violation.
#[allow(clippy::too_many_arguments)]
fn sort_once<'a, B: crate::storage::DefinitionBacking>(
    storage: &Storage,
    table_index: usize,
    txid: u32,
    def: &crate::storage::TableDefinition<B>,
    key: &BuildKey<'_>,
    rows: &mut BuildRows<'_>,
    ordered: bool,
    duplicate: &mut bool,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let full = || {
        sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "the entries of unique index \"{}\" exceed the statement arena",
            key.name.as_str()
        )
    };
    let n_cols = key.n_cols;
    // The heap PostgreSQL scans holds every live row; the sort only those the
    // predicate admits.
    let mut count = 0usize;
    let mut key_bytes = 0usize;
    let mut heap_bytes = 0u64;
    rows(ordered, &mut |rowid, values, stored| {
        heap_bytes = heap_bytes.saturating_add(maxalign(24 + stored as u64) + 4);
        let length = arena
            .with_remaining_region(|region| -> Result<Option<usize>, SqlError> {
                let _site = KeyScope::enter(rowid, key.index_oid);
                if let Some(predicate) = key.predicate
                    && !super::index_predicate_matches(
                        storage, txid, def, values, predicate, region,
                    )?
                {
                    return Ok(None);
                }
                let keys = super::index_key_values(
                    storage,
                    txid,
                    def,
                    values,
                    &key.columns[..n_cols],
                    &key.expressions[..n_cols],
                    region,
                )?;
                Ok(Some(crate::sql::exec::projected_row_len(&keys[..n_cols])?))
            })
            .map_err(|_| full())??;
        if let Some(length) = length {
            count += 1;
            key_bytes = key_bytes.checked_add(length).ok_or_else(full)?;
        }
        Ok(())
    })?;
    if count < 2 {
        return Ok(());
    }
    let entries = arena
        .alloc_slice_with(count, |_| Entry {
            offset: 0,
            length: 0,
            tuple_bytes: 0,
        })
        .map_err(|_| full())?;
    let buffer = arena
        .alloc_slice_with(key_bytes, |_| 0u8)
        .map_err(|_| full())?;
    let changed = || {
        sql_err!(
            sqlstate::SERIALIZATION_FAILURE,
            "unique index build rows changed while sorting"
        )
    };
    let mut filled = 0usize;
    let mut written = 0usize;
    let mark = arena.mark();
    let filling = rows(ordered, &mut |rowid, values, _| {
        let entry = arena
            .with_remaining_region(|region| -> Result<Option<Entry>, SqlError> {
                let _site = KeyScope::enter(rowid, key.index_oid);
                if let Some(predicate) = key.predicate
                    && !super::index_predicate_matches(
                        storage, txid, def, values, predicate, region,
                    )?
                {
                    return Ok(None);
                }
                let keys = super::index_key_values(
                    storage,
                    txid,
                    def,
                    values,
                    &key.columns[..n_cols],
                    &key.expressions[..n_cols],
                    region,
                )?;
                let mut tuple = [Datum::Null; 2 * MAX_INDEX_COLS];
                tuple[..n_cols].copy_from_slice(&keys[..n_cols]);
                for (position, column) in
                    key.include_columns[..key.n_include_cols].iter().enumerate()
                {
                    tuple[n_cols + position] = values[usize::from(*column)];
                }
                let width = n_cols + key.n_include_cols;
                // An upper bound of the index tuple PostgreSQL forms: its
                // header with a NULL bitmap, and each value with a varlena
                // header and alignment padding.
                let tuple_bytes = maxalign(
                    16 + crate::sql::exec::projected_row_len(&tuple[..width])? as u64
                        + 8 * width as u64,
                );
                let length = crate::sql::exec::encode_projected_into(
                    &keys[..n_cols],
                    buffer.get_mut(written..).ok_or_else(changed)?,
                )?;
                Ok(Some(Entry {
                    offset: u32::try_from(written).map_err(|_| full())?,
                    length: u32::try_from(length).map_err(|_| full())?,
                    tuple_bytes: u32::try_from(tuple_bytes).unwrap_or(u32::MAX),
                }))
            })
            .map_err(|_| full())??;
        let Some(entry) = entry else {
            return Ok(());
        };
        *entries.get_mut(filled).ok_or_else(changed)? = entry;
        filled += 1;
        written += entry.length as usize;
        Ok(())
    });
    // SAFETY: the row source's scan state is consumed by the pass; entries
    // and keys precede the mark.
    unsafe { arena.rewind_to(mark) };
    filling?;
    if filled != count {
        return Err(changed());
    }
    let order = arena
        .alloc_slice_with(count, |position| position as u32)
        .map_err(|_| full())?;
    let buffer: &'a [u8] = buffer;
    let decode = |entry: Entry, out: &mut [Datum<'a>; MAX_INDEX_COLS]| -> Result<(), SqlError> {
        let bytes = &buffer[entry.offset as usize..][..entry.length as usize];
        crate::sql::exec::decode_projected_row_into(bytes, arena, &mut out[..n_cols])?;
        Ok(())
    };
    let mut compare = |left_position: u32, right_position: u32| -> Result<Ordering, SqlError> {
        let mark = arena.mark();
        let compared = (|| {
            let mut left = [Datum::Null; MAX_INDEX_COLS];
            let mut right = [Datum::Null; MAX_INDEX_COLS];
            decode(entries[left_position as usize], &mut left)?;
            decode(entries[right_position as usize], &mut right)?;
            let mut has_null = false;
            for column in 0..n_cols {
                let (a, b) = (left[column], right[column]);
                let KeyColumn {
                    order,
                    descending,
                    nulls_first,
                } = key.order[column];
                let ordering = match (a.is_null(), b.is_null()) {
                    (true, true) => {
                        has_null = true;
                        Ordering::Equal
                    }
                    (true, false) if nulls_first => Ordering::Less,
                    (true, false) => Ordering::Greater,
                    (false, true) if nulls_first => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) => {
                        let ordering = match order {
                            KeyOrder::Collated(collation) => {
                                compare_datums_collated(storage, txid, collation, &a, &b)?
                            }
                            KeyOrder::Bytes => {
                                compare_datums_collated(storage, txid, Collation::C, &a, &b)?
                            }
                            KeyOrder::Function(function) => {
                                crate::sql::query::execute_index_comparison(
                                    storage, txid, function, a, b, arena,
                                )?
                            }
                        };
                        if descending {
                            ordering.reverse()
                        } else {
                            ordering
                        }
                    }
                };
                if ordering != Ordering::Equal {
                    return Ok(ordering);
                }
            }
            if has_null && !key.nulls_not_distinct {
                // Equal keys sort by heap position.
                return Ok(left_position.cmp(&right_position));
            }
            *duplicate = true;
            Err(super::index_key_violation(
                storage,
                table_index,
                txid,
                def,
                key.name,
                &key.columns[..n_cols],
                &key.expressions[..n_cols],
                &key.expression_texts[..n_cols],
                &left[..n_cols],
                DuplicateKey::IndexBuild,
                arena,
            ))
        })();
        // SAFETY: decoded keys and comparison scratch are consumed; only an
        // ordering or an owned error escapes.
        unsafe { arena.rewind_to(mark) };
        compared
    };
    let sorted = crate::sql::pg_qsort::pg_qsort(order, &mut compare);
    if sorted.is_err() && *duplicate && ordered {
        // pos3ql's row encoding stands in for PostgreSQL's heap tuples;
        // doubling the estimate keeps every build PostgreSQL may run in
        // parallel refused.
        let parallel = def.persistence != crate::storage::RelationPersistence::Temporary
            && heap_bytes.div_ceil(HEAP_PAGE_BYTES).saturating_mul(2) >= PARALLEL_BUILD_PAGES;
        if parallel || !sorts_in_memory(entries.iter().map(|entry| i64::from(entry.tuple_bytes))) {
            crate::sql::eval::take_diagnostic();
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "unique index \"{}\" has duplicate keys PostgreSQL would find sorting in parallel or beyond maintenance_work_mem, which is not supported",
                key.name.as_str()
            ));
        }
    }
    sorted
}

/// A btree whose build layout is measured: a table's `UNIQUE` or `PRIMARY
/// KEY` column or constraint, or an explicit index.
#[derive(Clone, Copy)]
pub(crate) enum LayoutKey<'d> {
    Column(usize),
    Table(&'d crate::storage::UniqueKey),
    Index(&'d crate::storage::IndexDef),
}

/// Whether a btree operator class over `ctype` under `collation` lets equal
/// keys share posting lists (support function 4, `btequalimage` or
/// `btvarstrequalimage`): a string type does under a deterministic
/// collation.
fn equal_image(
    storage: &Storage,
    txid: u32,
    ctype: crate::sql::types::ColType,
    collation: Collation,
) -> Result<bool, SqlError> {
    use crate::sql::types::ColType;
    Ok(match ctype {
        ColType::Bool
        | ColType::Bytea
        | ColType::Char
        | ColType::Int2
        | ColType::Int4
        | ColType::Int8
        | ColType::Oid
        | ColType::Regtype
        | ColType::Regproc
        | ColType::Regprocedure
        | ColType::Regoper
        | ColType::Regoperator
        | ColType::Regclass
        | ColType::Regnamespace
        | ColType::Regrole
        | ColType::Regconfig
        | ColType::Regdictionary
        | ColType::Regcollation
        | ColType::Tid
        | ColType::OidVector
        | ColType::Macaddr
        | ColType::Macaddr8
        | ColType::Money
        | ColType::Inet
        | ColType::Cidr
        | ColType::Date
        | ColType::Time
        | ColType::Timetz
        | ColType::Timestamp
        | ColType::Timestamptz
        | ColType::Bit { .. }
        | ColType::Uuid
        | ColType::PgLsn
        | ColType::Enum(_)
        | ColType::Xid8 => true,
        ColType::Text | ColType::Varchar | ColType::Bpchar | ColType::Name => {
            let crate::sql::ast::Collation::Catalog(catalog) = collation else {
                return Ok(true);
            };
            storage
                .collations_visible_to(txid)
                .find(|(slot, _)| storage.collation(*slot).binding() == catalog)
                .map(|(_, definition)| definition.deterministic)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "index key collation does not exist"
                    )
                })?
        }
        _ => false,
    })
}

/// The pages, root level and leaf pages PostgreSQL's build of the btree
/// `layout_key` of `def` writes over the rows `rows` visits (`_bt_load`),
/// and its entries. Each entry is formed as `index_form_tuple` forms it; in
/// key order, equal keys of an index that deduplicates share posting lists
/// of at most `MAX_POSTING_SIZE` bytes, and a page split's pivot keeps the
/// key columns up to the first that differs from the tuple before
/// (`_bt_truncate`), or all of them and a heap TID.
pub(crate) fn btree_build_layout<'a>(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDef,
    layout_key: LayoutKey<'_>,
    rows: &mut LayoutRows<'_>,
    arena: &'a Arena,
) -> Result<(crate::storage::btree_layout::BtreeLayout, u64), SqlError> {
    use crate::storage::btree_layout::{
        BtreeBuild, DEFAULT_FILLFACTOR, MAX_POSTING_SIZE, posting_size,
    };
    let key = match layout_key {
        LayoutKey::Column(column) => BuildKey::plain(
            def.column_key_name(column).unwrap_or(SqlName::EMPTY),
            &[column as u16],
            &[def.columns()[column].collation],
            true,
        ),
        LayoutKey::Table(unique) => {
            let mut collations = [Collation::None; MAX_INDEX_COLS];
            for (position, column) in unique.columns().iter().enumerate() {
                collations[position] = def.columns()[usize::from(*column)].collation;
            }
            BuildKey::plain(
                unique.name,
                unique.columns(),
                &collations[..unique.columns().len()],
                !unique.kind.nulls_not_distinct(),
            )
        }
        LayoutKey::Index(index) => BuildKey::index(storage, txid, index, arena)?,
    };
    let n_cols = key.n_cols;
    let width = n_cols + key.n_include_cols;
    // An index of plain columns reads only them.
    let decoded = (key.predicate.is_none()
        && key.expressions[..n_cols].iter().all(Option::is_none))
    .then(|| {
        key.columns[..n_cols]
            .iter()
            .chain(&key.include_columns[..key.n_include_cols])
            .try_fold(0u64, |mask, &column| {
                (column < 64).then(|| mask | 1u64 << column)
            })
    })
    .flatten();
    // Each value's declared type: a `name` key is stored as `cstring`.
    let declared = |column: u16| -> Result<Option<i32>, SqlError> {
        Ok(Some(
            match storage.declared_column_type(&def.columns()[usize::from(column)], txid)? {
                crate::storage::DeclaredColumnType::Builtin { oid }
                | crate::storage::DeclaredColumnType::UserDefined { oid, .. } => oid,
            },
        ))
    };
    let mut hints = [None; 2 * MAX_INDEX_COLS];
    for position in 0..n_cols {
        if key.expressions[position].is_none() {
            hints[position] = declared(key.columns[position])?.map(|oid| {
                if oid == crate::sql::types::oid::NAME {
                    crate::sql::types::oid::CSTRING
                } else {
                    oid
                }
            });
        }
    }
    for (position, column) in key.include_columns[..key.n_include_cols].iter().enumerate() {
        hints[n_cols + position] = declared(*column)?;
    }
    let (unique, fillfactor, deduplicate_items) = match layout_key {
        LayoutKey::Column(_) | LayoutKey::Table(_) => (true, DEFAULT_FILLFACTOR, true),
        LayoutKey::Index(index) => (
            index.unique,
            index
                .mutable
                .options
                .fillfactor
                .unwrap_or(DEFAULT_FILLFACTOR),
            index.mutable.options.deduplicate_items != Some(false),
        ),
    };
    let mut deduplicate = !unique && key.n_include_cols == 0 && deduplicate_items;
    if deduplicate && let LayoutKey::Index(index) = layout_key {
        let classes = super::resolve_index_operator_classes(index)?;
        for position in 0..n_cols {
            let collation = index.collations[position];
            deduplicate &= match classes[position] {
                Some(IndexOperatorClass::Btree(class)) if class.is_pattern() => true,
                Some(IndexOperatorClass::Btree(_)) => {
                    let ctype = match &index.expressions[position] {
                        Some(text) => {
                            let mark = arena.mark();
                            let typed = crate::sql::exec::analyze_indexes::expression_key(
                                storage,
                                txid,
                                def,
                                index,
                                position,
                                text.as_str(),
                                arena,
                            )
                            .map(|key| key.map(|(_, ctype)| ctype));
                            // SAFETY: only the key's type leaves the binding.
                            unsafe { arena.rewind_to(mark) };
                            typed?
                        }
                        None => Some(def.columns()[usize::from(index.columns[position])].ctype),
                    };
                    match ctype {
                        Some(ctype) => equal_image(storage, txid, ctype, collation)?,
                        None => false,
                    }
                }
                _ => false,
            };
        }
    }
    let full = || {
        sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "the entries of index \"{}\" exceed the statement arena",
            key.name.as_str()
        )
    };
    let no_size = || {
        sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "an entry of index \"{}\" that fits only if PostgreSQL compresses a value whose compression is not modelled is not supported",
            key.name.as_str()
        )
    };
    let mut count = 0usize;
    let mut key_bytes = 0usize;
    rows(decoded, &mut |rowid, values, _| {
        let length = arena
            .with_remaining_region(|region| -> Result<Option<usize>, SqlError> {
                let _site = KeyScope::enter(rowid, key.index_oid);
                if let Some(predicate) = key.predicate
                    && !super::index_predicate_matches(
                        storage, txid, def, values, predicate, region,
                    )?
                {
                    return Ok(None);
                }
                let keys = super::index_key_values(
                    storage,
                    txid,
                    def,
                    values,
                    &key.columns[..n_cols],
                    &key.expressions[..n_cols],
                    region,
                )?;
                let mut tuple = [Datum::Null; 2 * MAX_INDEX_COLS];
                tuple[..n_cols].copy_from_slice(&keys[..n_cols]);
                for (position, column) in
                    key.include_columns[..key.n_include_cols].iter().enumerate()
                {
                    tuple[n_cols + position] = values[usize::from(*column)];
                }
                Ok(Some(crate::sql::exec::projected_row_len(&tuple[..width])?))
            })
            .map_err(|_| full())??;
        if let Some(length) = length {
            count += 1;
            key_bytes = key_bytes.checked_add(length).ok_or_else(full)?;
        }
        Ok(())
    })?;
    if count == 0 {
        return Ok((crate::storage::btree_layout::BtreeLayout::EMPTY, 0));
    }
    let entries = arena
        .alloc_slice_with(count, |_| Entry {
            offset: 0,
            length: 0,
            tuple_bytes: 0,
        })
        .map_err(|_| full())?;
    let buffer = arena
        .alloc_slice_with(key_bytes, |_| 0u8)
        .map_err(|_| full())?;
    let changed = || {
        sql_err!(
            sqlstate::SERIALIZATION_FAILURE,
            "index build rows changed while measuring its layout"
        )
    };
    let mut filled = 0usize;
    let mut written = 0usize;
    let mark = arena.mark();
    let filling = rows(decoded, &mut |rowid, values, _| {
        let entry = arena
            .with_remaining_region(|region| -> Result<Option<Entry>, SqlError> {
                let _site = KeyScope::enter(rowid, key.index_oid);
                if let Some(predicate) = key.predicate
                    && !super::index_predicate_matches(
                        storage, txid, def, values, predicate, region,
                    )?
                {
                    return Ok(None);
                }
                let keys = super::index_key_values(
                    storage,
                    txid,
                    def,
                    values,
                    &key.columns[..n_cols],
                    &key.expressions[..n_cols],
                    region,
                )?;
                let mut tuple = [Datum::Null; 2 * MAX_INDEX_COLS];
                tuple[..n_cols].copy_from_slice(&keys[..n_cols]);
                for (position, column) in
                    key.include_columns[..key.n_include_cols].iter().enumerate()
                {
                    tuple[n_cols + position] = values[usize::from(*column)];
                }
                let tuple_bytes = super::btree_tuple_size(
                    &tuple[..width],
                    &hints[..width],
                    storage,
                    txid,
                    region,
                )?
                .ok_or_else(no_size)?;
                let length = crate::sql::exec::encode_projected_into(
                    &tuple[..width],
                    buffer.get_mut(written..).ok_or_else(changed)?,
                )?;
                Ok(Some(Entry {
                    offset: u32::try_from(written).map_err(|_| full())?,
                    length: u32::try_from(length).map_err(|_| full())?,
                    tuple_bytes: u32::try_from(tuple_bytes).map_err(|_| full())?,
                }))
            })
            .map_err(|_| full())??;
        let Some(entry) = entry else {
            return Ok(());
        };
        *entries.get_mut(filled).ok_or_else(changed)? = entry;
        filled += 1;
        written += entry.length as usize;
        Ok(())
    });
    // SAFETY: the row source's scan state is consumed by the pass; entries
    // and keys precede the mark.
    unsafe { arena.rewind_to(mark) };
    filling?;
    if filled != count {
        return Err(changed());
    }
    let order = arena
        .alloc_slice_with(count, |position| position as u32)
        .map_err(|_| full())?;
    let buffer: &'a [u8] = buffer;
    let decode = |entry: Entry, out: &mut [Datum<'a>; 2 * MAX_INDEX_COLS]| {
        let bytes = &buffer[entry.offset as usize..][..entry.length as usize];
        crate::sql::exec::decode_projected_row_into(bytes, arena, &mut out[..width])
    };
    // The first key column at which two entries' keys differ under the
    // index's order, `None` when they are equal (NULLs equal NULLs).
    let difference = |left: &[Datum<'_>], right: &[Datum<'_>]| -> Result<Option<usize>, SqlError> {
        for column in 0..n_cols {
            let (a, b) = (left[column], right[column]);
            let ordering = match (a.is_null(), b.is_null()) {
                (true, true) => Ordering::Equal,
                (true, false) | (false, true) => return Ok(Some(column)),
                (false, false) => match key.order[column].order {
                    KeyOrder::Collated(collation) => {
                        compare_datums_collated(storage, txid, collation, &a, &b)?
                    }
                    KeyOrder::Bytes => {
                        compare_datums_collated(storage, txid, Collation::C, &a, &b)?
                    }
                    KeyOrder::Function(function) => crate::sql::query::execute_index_comparison(
                        storage, txid, function, a, b, arena,
                    )?,
                },
            };
            if ordering != Ordering::Equal {
                return Ok(Some(column));
            }
        }
        Ok(None)
    };
    let mut compare = |left_position: u32, right_position: u32| -> Result<Ordering, SqlError> {
        let mark = arena.mark();
        let compared = (|| {
            let mut left = [Datum::Null; 2 * MAX_INDEX_COLS];
            let mut right = [Datum::Null; 2 * MAX_INDEX_COLS];
            decode(entries[left_position as usize], &mut left)?;
            decode(entries[right_position as usize], &mut right)?;
            for column in 0..n_cols {
                let (a, b) = (left[column], right[column]);
                let KeyColumn {
                    order,
                    descending,
                    nulls_first,
                } = key.order[column];
                let ordering = match (a.is_null(), b.is_null()) {
                    (true, true) => Ordering::Equal,
                    (true, false) if nulls_first => Ordering::Less,
                    (true, false) => Ordering::Greater,
                    (false, true) if nulls_first => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) => {
                        let ordering = match order {
                            KeyOrder::Collated(collation) => {
                                compare_datums_collated(storage, txid, collation, &a, &b)?
                            }
                            KeyOrder::Bytes => {
                                compare_datums_collated(storage, txid, Collation::C, &a, &b)?
                            }
                            KeyOrder::Function(function) => {
                                crate::sql::query::execute_index_comparison(
                                    storage, txid, function, a, b, arena,
                                )?
                            }
                        };
                        if descending {
                            ordering.reverse()
                        } else {
                            ordering
                        }
                    }
                };
                if ordering != Ordering::Equal {
                    return Ok(ordering);
                }
            }
            // Equal keys sort by heap position.
            Ok(left_position.cmp(&right_position))
        })();
        // SAFETY: decoded keys and comparison scratch are consumed; only an
        // ordering or an owned error escapes.
        unsafe { arena.rewind_to(mark) };
        compared
    };
    crate::sql::pg_qsort::pg_qsort(order, &mut compare)?;
    let mut build = BtreeBuild::new(fillfactor);
    let mut previous: Option<Entry> = None;
    let mut at = 0usize;
    while at < count {
        crate::sql::query::check_timeout()?;
        let mark = arena.mark();
        let added = (|| {
            let base = entries[order[at] as usize];
            let mut base_values = [Datum::Null; 2 * MAX_INDEX_COLS];
            decode(base, &mut base_values)?;
            let base_size = base.tuple_bytes as usize;
            let mut tids = 1usize;
            if deduplicate {
                let mut next = [Datum::Null; 2 * MAX_INDEX_COLS];
                while at + tids < count && posting_size(base_size, tids + 1) <= MAX_POSTING_SIZE {
                    decode(entries[order[at + tids] as usize], &mut next)?;
                    if difference(&base_values[..n_cols], &next[..n_cols])?.is_some() {
                        break;
                    }
                    tids += 1;
                }
            }
            let (size, truncatable) = if tids == 1 {
                (base_size, 0)
            } else {
                let size = posting_size(base_size, tids);
                (size, size - base_size)
            };
            // The pivot separating this tuple from the one before keeps the
            // key columns through the first that differs, or every key
            // column and a heap TID.
            let pivot = match previous {
                None => 0,
                Some(previous) => {
                    let mut before = [Datum::Null; 2 * MAX_INDEX_COLS];
                    decode(previous, &mut before)?;
                    let (kept, tid) = match difference(&before[..n_cols], &base_values[..n_cols])? {
                        Some(column) => (column + 1, 0),
                        None => (n_cols, 8),
                    };
                    super::btree_tuple_size(
                        &base_values[..kept],
                        &hints[..kept],
                        storage,
                        txid,
                        arena,
                    )?
                    .ok_or_else(no_size)?
                        + tid
                }
            };
            build.add_leaf(size, truncatable, pivot)?;
            previous = Some(base);
            Ok::<usize, SqlError>(tids)
        })();
        // SAFETY: decoded keys and sizing scratch are consumed; only a count
        // or an owned error escapes.
        unsafe { arena.rewind_to(mark) };
        at += added?;
    }
    Ok((build.finish()?, count as u64))
}

/// Whether PostgreSQL's tuplesort keeps tuples of these sizes in memory under
/// `maintenance_work_mem`: `tuplesort_puttuple_common` charges each tuple,
/// then `grow_memtuples` grows the slot array, and the sort goes to disk once
/// memory or slots run out.
fn sorts_in_memory(tuples: impl Iterator<Item = i64>) -> bool {
    let allowed = MAINTENANCE_WORK_MEM;
    let space = |slots: i64| slots * SORT_TUPLE_BYTES + CHUNK_HEADER_BYTES;
    let mut slots = INITIAL_MEMTUPSIZE;
    let mut available = allowed - space(slots);
    let mut grows = true;
    let mut count = 0i64;
    for tuple in tuples {
        available -= tuple;
        if count >= slots - 1 && grows {
            let used = allowed - available;
            let wanted = if used <= available {
                slots * 2
            } else {
                grows = false;
                (slots as f64 * (allowed as f64 / used as f64)) as i64
            };
            if wanted <= slots || available < (wanted - slots) * SORT_TUPLE_BYTES {
                grows = false;
            } else {
                available += space(slots);
                slots = wanted;
                available -= space(slots);
            }
        }
        count += 1;
        if count >= slots || available < 0 {
            return false;
        }
    }
    true
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;

    #[test]
    fn spills_once_maintenance_work_mem_is_spent() {
        assert!(sorts_in_memory([16i64; 1000].into_iter()));
        assert!(sorts_in_memory(core::iter::repeat_n(16, 1_000_000)));
        assert!(!sorts_in_memory(core::iter::repeat_n(16, 2_000_000)));
        assert!(!sorts_in_memory(core::iter::repeat_n(1 << 20, 64)));
    }
}
