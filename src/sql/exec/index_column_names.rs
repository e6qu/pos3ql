//! An index's column names. PostgreSQL chooses them once, from the keys or
//! from the index an index is copied from, and keeps them when its table's
//! columns are renamed; `ALTER TABLE index RENAME COLUMN` renames them. The
//! table keeps each name its keys no longer give.

use super::{Responder, Storage, TableDefBuilder, Wal, sql_fail, sql_ok};
use crate::mem::arena::Arena;
use crate::sql::catalog::IndexColumnSet;
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql::exec::IndexColumnNames;
use crate::sql::txn::TxnState;
use crate::sql_err;

/// The names each index of a table should have, by identity.
#[derive(Clone, Copy)]
pub(super) struct ChosenNames<'a> {
    pub(super) identity: crate::storage::RelationIdentity,
    pub(super) names: &'a IndexColumnNames,
}

/// Keeps `chosen` as the names of the indexes of table `table` they name,
/// and forgets the kept names of indexes the table no longer has.
pub(super) fn keep_index_column_names(
    storage: &Storage,
    wal: &Wal,
    txn: &mut TxnState,
    table: usize,
    chosen: &[ChosenNames<'_>],
    arena: &Arena,
) -> Result<(), SqlError> {
    let mark = arena.mark();
    let result = (|| {
        let sets = crate::sql::catalog::index_column_sets(storage, txn.txid, Some(table), arena)?;
        let (edit_target, definition) = storage.select_table_definition(table, txn.txid);
        let mut next = TableDefBuilder::from_definition(&definition);
        next.retain_index_column_names(|identity| sets.iter().any(|set| set.identity == identity));
        for choice in chosen {
            let Some(set) = sets.iter().find(|set| set.identity == choice.identity) else {
                continue;
            };
            for attribute in 0..set.derived.len().min(choice.names.len()) {
                let name = choice.names.get(attribute);
                let kept = (name != set.derived.get(attribute))
                    .then(|| crate::storage::SqlName::parse(name))
                    .transpose()?;
                next.set_index_column_name(choice.identity, attribute as u16 + 1, kept)?;
            }
        }
        if next.index_column_names() == definition.index_column_names() {
            return Ok(());
        }
        super::stage_table_definition(storage, wal, txn, edit_target, definition, next)
    })();
    // SAFETY: the index names were read into owned values; their scratch ends.
    unsafe { arena.rewind_to(mark) };
    result
}

/// The names index `identity` of table `table` has, which an index copied
/// from it takes, as `generateClonedIndexStmt` copies them.
pub(super) fn source_index_names(
    storage: &Storage,
    txid: u32,
    table: usize,
    identity: crate::storage::RelationIdentity,
    arena: &Arena,
) -> Result<IndexColumnNames, SqlError> {
    let mark = arena.mark();
    let names =
        crate::sql::catalog::index_column_sets(storage, txid, Some(table), arena).map(|sets| {
            sets.iter()
                .find(|set| set.identity == identity)
                .map(|set| set.names)
        });
    // SAFETY: the names are owned values; their scratch ends here.
    unsafe { arena.rewind_to(mark) };
    names?.ok_or_else(|| sql_err!(sqlstate::INTERNAL_ERROR, "copied index has no column names"))
}

/// The names the index of table `table`'s key `key` has, which a key cloned
/// or copied from it takes.
pub(super) fn key_index_names(
    storage: &Storage,
    txid: u32,
    table: usize,
    key: &crate::storage::UniqueKey,
    arena: &Arena,
) -> Result<IndexColumnNames, SqlError> {
    let identity = key
        .index_identity
        .ok_or_else(|| sql_err!(sqlstate::INTERNAL_ERROR, "copied key has no index"))?;
    source_index_names(storage, txid, table, identity, arena)
}

/// The names the index of table `table`'s inline unique key on `column` has,
/// when they differ from the column's: a copy of the key is then named from
/// them, so it is copied as a table key, which keeps its own name.
pub(super) fn renamed_inline_key_names<B: crate::storage::DefinitionBacking>(
    storage: &Storage,
    txid: u32,
    table: usize,
    definition: &crate::storage::TableDefinition<B>,
    column: usize,
    arena: &Arena,
) -> Result<Option<IndexColumnNames>, SqlError> {
    let flags = &definition.columns()[column];
    let Some(identity) = definition
        .column_index_identity(column)
        .filter(|_| flags.unique && !flags.primary)
    else {
        return Ok(None);
    };
    let names = source_index_names(storage, txid, table, identity, arena)?;
    Ok((names.get(0) != flags.name.as_str()).then_some(names))
}

/// Adds the copy of a renamed inline unique key on `column` as a table key
/// named from `names`.
pub(super) fn add_renamed_inline_key_copy(
    storage: &Storage,
    txid: u32,
    definition: &mut TableDefBuilder,
    column: usize,
    names: &IndexColumnNames,
    exclude: Option<usize>,
) -> Result<(), SqlError> {
    definition.columns[column].unique = false;
    let name = super::ddl::auto_key_name_from(
        storage,
        definition,
        names.iter().take(1),
        "key",
        txid,
        exclude,
        crate::storage::GeneratedNameClass::IndexConstraint,
    )?;
    let mut columns = [0u16; crate::storage::MAX_INDEX_COLS];
    columns[0] = column as u16;
    super::ddl::add_unique_key(
        definition,
        name,
        &columns,
        1,
        crate::storage::UniqueKeyKind::UniqueNullsDistinct,
        crate::sql::ast::ConstraintTiming::NotDeferrable,
    )
}

/// A key's index, by kind and column names, as a copy is matched to it.
#[derive(Clone, Copy)]
struct KeyIndex<'d> {
    identity: Option<crate::storage::RelationIdentity>,
    kind: crate::storage::UniqueKeyKind,
    columns: &'d [u16],
    inline: Option<u16>,
}

fn key_indexes<B: crate::storage::DefinitionBacking>(
    definition: &crate::storage::TableDefinition<B>,
) -> impl Iterator<Item = KeyIndex<'_>> {
    let inline = definition
        .columns()
        .iter()
        .enumerate()
        .filter(|(_, column)| column.primary || column.unique)
        .map(|(column, flags)| KeyIndex {
            identity: definition.column_index_identity(column),
            kind: if flags.primary {
                crate::storage::UniqueKeyKind::Primary
            } else {
                crate::storage::UniqueKeyKind::UniqueNullsDistinct
            },
            columns: &[],
            inline: Some(column as u16),
        });
    inline.chain(definition.uniques().iter().map(|key| KeyIndex {
        identity: key.index_identity,
        kind: key.kind,
        columns: key.columns(),
        inline: None,
    }))
}

/// Keeps, for each key index of table `table` copied from one of table
/// `source`'s, the copied index's column names, as `generateClonedIndexStmt`
/// copies them. A key index is matched to the first unmatched key of the
/// same kind on the same columns, by name; one in `existing` was not copied.
pub(super) fn keep_copied_key_names(
    storage: &Storage,
    wal: &Wal,
    txn: &mut TxnState,
    table: usize,
    source: usize,
    existing: &[crate::storage::RelationIdentity],
    arena: &Arena,
) -> Result<(), SqlError> {
    let mark = arena.mark();
    let chosen = copied_key_indexes(storage, txn.txid, table, source, existing, arena);
    let result = (|| {
        for &(identity, source_identity) in chosen? {
            let names = source_index_names(storage, txn.txid, source, source_identity, arena)?;
            keep_index_column_names(
                storage,
                wal,
                txn,
                table,
                &[ChosenNames {
                    identity,
                    names: &names,
                }],
                arena,
            )?;
        }
        Ok(())
    })();
    // SAFETY: the pairs are owned identities; their scratch ends here.
    unsafe { arena.rewind_to(mark) };
    result
}

/// The key indexes of table `table` copied from table `source`'s, each with
/// the identity of the index it copies.
fn copied_key_indexes<'a>(
    storage: &Storage,
    txid: u32,
    table: usize,
    source: usize,
    existing: &[crate::storage::RelationIdentity],
    arena: &'a Arena,
) -> Result<
    &'a [(
        crate::storage::RelationIdentity,
        crate::storage::RelationIdentity,
    )],
    SqlError,
> {
    let definition = storage.table_def(table, txid);
    let source_definition = storage.table_def(source, txid);
    let column_name =
        |definition: &crate::storage::TableDefinition<_>, key: &KeyIndex<'_>, position: usize| {
            let column = key.inline.unwrap_or_else(|| key.columns[position]);
            definition.columns()[usize::from(column)].name
        };
    let full = |_| crate::sql::eval::arena_full();
    let matched = arena
        .alloc_slice_with(key_indexes(&source_definition).count(), |_| false)
        .map_err(full)?;
    let chosen = arena
        .alloc_slice_with(key_indexes(&definition).count(), |_| {
            (
                crate::storage::RelationIdentity::FIRST,
                crate::storage::RelationIdentity::FIRST,
            )
        })
        .map_err(full)?;
    let mut count = 0;
    for key in key_indexes(&definition) {
        let Some(identity) = key.identity.filter(|identity| !existing.contains(identity)) else {
            continue;
        };
        let width = key.inline.map_or(key.columns.len(), |_| 1);
        let found = key_indexes(&source_definition)
            .enumerate()
            .find(|(position, candidate)| {
                !matched[*position]
                    && candidate.kind == key.kind
                    && candidate.inline.map_or(candidate.columns.len(), |_| 1) == width
                    && (0..width).all(|column| {
                        column_name(&source_definition, candidate, column)
                            == column_name(&definition, &key, column)
                    })
            });
        if let Some((position, candidate)) = found {
            matched[position] = true;
            if let Some(source_identity) = candidate.identity {
                chosen[count] = (identity, source_identity);
                count += 1;
            }
        }
    }
    Ok(&chosen[..count])
}

/// Keeps `names`, copied from another index, as the names of the index in
/// slot `index` of table `table`.
pub(super) fn keep_copied_names(
    storage: &Storage,
    wal: &Wal,
    txn: &mut TxnState,
    table: usize,
    index: usize,
    names: &IndexColumnNames,
    arena: &Arena,
) -> Result<(), SqlError> {
    let created_at = storage
        .index_visible_to(index, txn.txid)
        .map(|index| index.created_at)
        .and_then(crate::storage::RelationIdentity::parse)
        .ok_or_else(|| sql_err!(sqlstate::INTERNAL_ERROR, "copied index has no identity"))?;
    keep_index_column_names(
        storage,
        wal,
        txn,
        table,
        &[ChosenNames {
            identity: created_at,
            names,
        }],
        arena,
    )
}

/// The names the indexes of table `table` have now, to keep through a
/// change that renames its columns.
pub(super) fn index_names_before<'a>(
    storage: &Storage,
    txid: u32,
    table: usize,
    arena: &'a Arena,
) -> Result<&'a [IndexColumnSet], SqlError> {
    crate::sql::catalog::index_column_sets(storage, txid, Some(table), arena)
}

/// Keeps the names `before` read through a rename of table `table`'s
/// columns, which changes the names its indexes' keys give.
pub(super) fn keep_names_through_rename(
    storage: &Storage,
    wal: &Wal,
    txn: &mut TxnState,
    table: usize,
    before: &[IndexColumnSet],
    arena: &Arena,
) -> Result<(), SqlError> {
    let mark = arena.mark();
    let chosen = arena
        .alloc_slice_with(before.len(), |position| ChosenNames {
            identity: before[position].identity,
            names: &before[position].names,
        })
        .map_err(|_| crate::sql::eval::arena_full())?;
    let result = keep_index_column_names(storage, wal, txn, table, chosen, arena);
    // SAFETY: the choices borrow `before`, which outlives this call.
    unsafe { arena.rewind_to(mark) };
    result
}

/// `ALTER TABLE index RENAME COLUMN from TO to`, which PostgreSQL's
/// `renameatt` also runs for `ALTER TYPE`, `ALTER VIEW`, `ALTER MATERIALIZED
/// VIEW` and `ALTER FOREIGN TABLE` naming an index. A partitioned index
/// renames the column of every index attached to it, unless `only`.
#[allow(clippy::too_many_arguments)]
pub(super) fn rename_index_column(
    storage: &Storage,
    wal: &Wal,
    txn: &mut TxnState,
    target: crate::sql::catalog::IndexMaintenanceTarget,
    only: bool,
    from: &str,
    to: &str,
    arena: &Arena,
    responder: &mut Responder,
    tag: &'static str,
) -> super::Outcome {
    let mark = arena.mark();
    let result = rename_index_column_in(storage, wal, txn, target, only, from, to, arena);
    // SAFETY: the renamed names were kept in the table definitions.
    unsafe { arena.rewind_to(mark) };
    if let Err(error) = result {
        return sql_fail(error);
    }
    responder.command_complete(tag)?;
    sql_ok()
}

#[allow(clippy::too_many_arguments)]
fn rename_index_column_in(
    storage: &Storage,
    wal: &Wal,
    txn: &mut TxnState,
    target: crate::sql::catalog::IndexMaintenanceTarget,
    only: bool,
    from: &str,
    to: &str,
    arena: &Arena,
) -> Result<(), SqlError> {
    let to = crate::storage::SqlName::parse(to)?;
    let toast = || {
        sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "renaming a column of a TOAST index is not supported"
        )
    };
    let mut sets =
        crate::sql::catalog::index_column_sets(storage, txn.txid, Some(target.table), arena)?;
    let mut index = sets
        .iter()
        .position(|set| set.oid == target.oid)
        .ok_or_else(toast)?;
    // Only a partitioned index has indexes attached below it.
    if sets[index].partitioned {
        sets = crate::sql::catalog::index_column_sets(storage, txn.txid, None, arena)?;
        index = sets
            .iter()
            .position(|set| set.oid == target.oid)
            .ok_or_else(toast)?;
    }
    require_index_owner(storage, txn.txid, &sets[index])?;
    let attached = |parent: i32| sets.iter().any(|set| set.parent_oid == Some(parent));
    if only && attached(sets[index].oid) {
        return Err(sql_err!(
            sqlstate::INVALID_TABLE_DEFINITION,
            "inherited column \"{}\" must be renamed in child tables too",
            from
        ));
    }
    // `find_all_inheritors`: the index, then every index attached below it.
    let renamed = arena
        .alloc_slice_with(sets.len(), |_| false)
        .map_err(|_| crate::sql::eval::arena_full())?;
    renamed[index] = true;
    if !only {
        for _ in 0..sets.len() {
            let mut grew = false;
            for (position, set) in sets.iter().enumerate() {
                if !renamed[position]
                    && set.parent_oid.is_some_and(|parent| {
                        sets.iter()
                            .zip(renamed.iter())
                            .any(|(candidate, &reached)| reached && candidate.oid == parent)
                    })
                {
                    renamed[position] = true;
                    grew = true;
                }
            }
            if !grew {
                break;
            }
        }
    }
    // The attached indexes rename before the index named, as `renameatt`
    // recurses before renaming its own relation.
    let order = sets
        .iter()
        .enumerate()
        .filter(|&(position, _)| renamed[position] && position != index)
        .map(|(position, _)| position)
        .chain(core::iter::once(index));
    for position in order {
        let set = &sets[position];
        storage.lock_table(
            txn.txid,
            set.table_slot,
            crate::sql::ast::TableLockMode::AccessExclusive,
            false,
        )?;
        let attribute = (0..set.names.len())
            .find(|&attribute| set.names.get(attribute) == from)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_COLUMN,
                    "column \"{}\" does not exist",
                    from
                )
            })?;
        if (0..set.names.len()).any(|other| set.names.get(other) == to.as_str()) {
            return Err(sql_err!(
                sqlstate::DUPLICATE_COLUMN,
                "column \"{}\" of relation \"{}\" already exists",
                to.as_str(),
                set.name.as_str()
            ));
        }
        let mut names = IndexColumnNames::new();
        for other in 0..set.names.len() {
            names.push_verbatim(if other == attribute {
                to.as_str()
            } else {
                set.names.get(other)
            })?;
        }
        keep_index_column_names(
            storage,
            wal,
            txn,
            set.table_slot,
            &[ChosenNames {
                identity: set.identity,
                names: &names,
            }],
            arena,
        )?;
    }
    Ok(())
}

/// `renameatt`'s ownership check: an index belongs to its table's owner.
fn require_index_owner(storage: &Storage, txid: u32, set: &IndexColumnSet) -> Result<(), SqlError> {
    if txid == 0 {
        return Ok(());
    }
    let role = storage.current_role_slot(txid).ok_or_else(|| {
        sql_err!(
            sqlstate::INSUFFICIENT_PRIVILEGE,
            "current role is not present in the role catalog"
        )
    })?;
    let owner = usize::from(storage.table(set.table_slot).ownership().owner_to(txid));
    if role != owner && !storage.role_has_privileges_of(role, owner, txid) {
        return Err(sql_err!(
            sqlstate::INSUFFICIENT_PRIVILEGE,
            "must be owner of index {}",
            set.name.as_str()
        ));
    }
    Ok(())
}
