//! Unique B-tree index builds. The build's O(n log n) duplicate check sorts
//! the live rows' keys, in a sequential scan's order, with PostgreSQL's
//! in-memory quicksort (`sort_template.h`), and its comparator raises the
//! unique violation for the first pair of equal keys it compares
//! (`comparetup_index_btree_tiebreak`). When a table has several duplicated
//! keys, the one named is the first pos3ql's sort compares: which duplicate
//! PostgreSQL names depends on its heap order and on whether it sorts in
//! parallel or on disk, which are its own.

use core::cmp::Ordering;

use crate::mem::arena::Arena;
use crate::sql::ast::{Collation, Expr};
use crate::sql::eval::{SqlError, compare_datums_collated, sqlstate};
use crate::sql::query::index_key_calls::KeyEvaluation;
use crate::sql::types::Datum;
use crate::sql_err;
use crate::storage::{IndexOperatorClass, MAX_INDEX_COLS, SqlName, Storage};

use super::{DuplicateKey, RowKey};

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
/// buffer.
#[derive(Clone, Copy)]
struct Entry {
    offset: u32,
    length: u32,
}

/// Visits one live row the build indexes: its row identifier, its values and
/// its stored size.
pub(crate) type BuildRowVisit<'v> =
    dyn FnMut(u64, &[Datum<'_>], usize) -> Result<(), SqlError> + 'v;

/// Visits each live row the build indexes: in scan order when `ordered`,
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
    /// Of those, only the ones this statement adds, which have no index yet:
    /// without a rewrite PostgreSQL builds no other.
    Added,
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
            Self::Rewrite(RebuildPhase::Added) => oid.is_none() && !retyped,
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
/// duplicate is then named by sorting them again in scan order, as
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

/// One sort of `key`'s entries, in scan order when `ordered`. Each entry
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
    rows(ordered, &mut |_, values, _| {
        let length = arena
            .with_remaining_region(|region| -> Result<Option<usize>, SqlError> {
                if let Some(predicate) = key.predicate
                    && !super::index_predicate_matches(
                        storage,
                        txid,
                        def,
                        values,
                        predicate,
                        KeyEvaluation::Recomputed,
                        region,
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
                    KeyEvaluation::Recomputed,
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
    let filling = rows(ordered, &mut |_, values, _| {
        let entry = arena
            .with_remaining_region(|region| -> Result<Option<Entry>, SqlError> {
                if let Some(predicate) = key.predicate
                    && !super::index_predicate_matches(
                        storage,
                        txid,
                        def,
                        values,
                        predicate,
                        KeyEvaluation::Recomputed,
                        region,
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
                    KeyEvaluation::Recomputed,
                    region,
                )?;
                let length = crate::sql::exec::encode_projected_into(
                    &keys[..n_cols],
                    buffer.get_mut(written..).ok_or_else(changed)?,
                )?;
                Ok(Some(Entry {
                    offset: u32::try_from(written).map_err(|_| full())?,
                    length: u32::try_from(length).map_err(|_| full())?,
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
    crate::sql::pg_qsort::pg_qsort(order, &mut compare)
}

/// A btree whose pages are estimated: a table's `UNIQUE` or `PRIMARY
/// KEY` column or constraint, or an explicit index.
#[derive(Clone, Copy)]
pub(crate) enum LayoutKey<'d> {
    Column(usize),
    Table(&'d crate::storage::UniqueKey),
    Index(&'d crate::storage::IndexDef),
}

/// pos3ql's estimate of the btree `layout_key` of `def` over the rows `rows`
/// visits ([`BtreeLayout::estimate`]), and its entries: each entry counts at
/// the size `index_form_tuple` would give it.
///
/// [`BtreeLayout::estimate`]: crate::storage::btree_layout::BtreeLayout::estimate
pub(crate) fn btree_build_layout(
    storage: &Storage,
    txid: u32,
    def: &crate::storage::TableDef,
    layout_key: LayoutKey<'_>,
    rows: &mut LayoutRows<'_>,
    arena: &Arena,
) -> Result<(crate::storage::btree_layout::BtreeLayout, u64), SqlError> {
    use crate::storage::btree_layout::{BtreeLayout, DEFAULT_FILLFACTOR};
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
    let fillfactor = match layout_key {
        LayoutKey::Column(_) | LayoutKey::Table(_) => DEFAULT_FILLFACTOR,
        LayoutKey::Index(index) => index
            .mutable
            .options
            .fillfactor()
            .unwrap_or(DEFAULT_FILLFACTOR),
    };
    let mut count = 0u64;
    let mut bytes = 0u64;
    rows(decoded, &mut |_, values, _| {
        let size = arena
            .with_remaining_region(|region| -> Result<Option<usize>, SqlError> {
                if let Some(predicate) = key.predicate
                    && !super::index_predicate_matches(
                        storage,
                        txid,
                        def,
                        values,
                        predicate,
                        KeyEvaluation::Recomputed,
                        region,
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
                    KeyEvaluation::Recomputed,
                    region,
                )?;
                let mut tuple = [Datum::Null; 2 * MAX_INDEX_COLS];
                tuple[..n_cols].copy_from_slice(&keys[..n_cols]);
                for (position, column) in
                    key.include_columns[..key.n_include_cols].iter().enumerate()
                {
                    tuple[n_cols + position] = values[usize::from(*column)];
                }
                Ok(Some(super::btree_tuple_size(
                    &tuple[..width],
                    &hints[..width],
                    storage,
                    txid,
                    region,
                )?))
            })
            .map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "the entries of index \"{}\" exceed the statement arena",
                    key.name.as_str()
                )
            })??;
        if let Some(size) = size {
            count += 1;
            bytes = bytes.saturating_add(size as u64);
        }
        Ok(())
    })?;
    Ok((BtreeLayout::estimate(count, bytes, fillfactor), count))
}
