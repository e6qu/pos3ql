//! Whether a change to a published table can be replicated: PostgreSQL's
//! `CheckCmdReplicaIdentity` over the publication summary
//! `RelationBuildPublicationDesc` builds. An `UPDATE` or `DELETE` of a table
//! whose publications publish that change fails when a publication's row
//! filter reads a column outside the replica identity, when its column list
//! leaves out a replica identity column, when the replica identity holds a
//! generated column the publication does not publish, or when the table has
//! no replica identity at all. CREATE and ALTER PUBLICATION accept all of
//! these; the change is refused when it runs.

use super::*;

/// The changes whose old row a subscriber must find by replica identity.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplicatedChange {
    Update,
    Delete,
}

/// The columns of `table`'s replica identity index, PostgreSQL's
/// `INDEX_ATTR_BITMAP_IDENTITY_KEY`: the immediate primary key under
/// `REPLICA IDENTITY DEFAULT`, the chosen index under `USING INDEX`. `None`
/// when there is no such index: `FULL`, `NOTHING`, `DEFAULT` without an
/// immediate primary key, or `USING INDEX` whose index was dropped.
pub(crate) fn replica_identity_index_columns(
    storage: &Storage,
    table: usize,
    txid: u32,
) -> Result<Option<ColumnSet>, SqlError> {
    let definition = storage.table_def(table, txid);
    match definition.replica_identity {
        crate::storage::ReplicaIdentityMode::Nothing
        | crate::storage::ReplicaIdentityMode::Full => Ok(None),
        crate::storage::ReplicaIdentityMode::Default => {
            // A deferrable primary key is no replica identity
            // (`RelationGetIndexList`).
            if let Some(key) = definition
                .uniques()
                .iter()
                .find(|key| key.kind.is_primary())
            {
                if key.timing.is_deferrable() {
                    return Ok(None);
                }
                let mut columns = ColumnSet::EMPTY;
                for &column in key.columns() {
                    columns.insert(usize::from(column));
                }
                return Ok(Some(columns));
            }
            let mut columns = ColumnSet::EMPTY;
            for (index, column) in definition.columns().iter().enumerate() {
                if column.primary {
                    columns.insert(index);
                }
            }
            Ok((!columns.is_empty()).then_some(columns))
        }
        crate::storage::ReplicaIdentityMode::Index => {
            if let Some(key) = definition.key_index_marks.replica_identity {
                return Ok(definition.key_index_columns(key));
            }
            let mut selected = None;
            for slot in 0..storage.index_count() {
                let Some(index) = storage.index_visible_to(slot, txid) else {
                    continue;
                };
                if storage.index_table_slot_to(slot, txid) != Some(table)
                    || !index.mutable_for(txid).replica_identity
                {
                    continue;
                }
                let mut columns = ColumnSet::EMPTY;
                for &column in &index.columns[..index.n_cols] {
                    columns.insert(usize::from(column));
                }
                if selected.replace(columns).is_some() {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "relation has more than one replica identity index"
                    ));
                }
            }
            Ok(selected)
        }
    }
}

/// PostgreSQL's `CheckCmdReplicaIdentity` for one result relation of an
/// `UPDATE` or `DELETE`. A partitioned table is skipped: its leaves change.
pub(crate) fn check_replica_identity(
    storage: &Storage,
    table: usize,
    change: ReplicatedChange,
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    {
        let definition = storage.table_def(table, txid);
        // `is_publishable_relation`: a permanent local table.
        if definition.partition.is_partitioned()
            || definition.kind != crate::storage::TableKind::Local
            || definition.persistence != crate::storage::RelationPersistence::Permanent
            || table == storage.large_object_page_table()
        {
            return Ok(());
        }
    }
    if storage
        .publications_with_slots_visible_to(txid)
        .next()
        .is_none()
    {
        return Ok(());
    }
    let mark = arena.mark();
    let description = describe_publications(storage, table, txid, arena);
    // Only the verdict leaves; the ordered publication list is discarded.
    unsafe { arena.rewind_to(mark) };
    let description = description?;
    let name = storage.table_def(table, txid).name;
    let refused = |detail: &str| {
        crate::sql::error_position::with_detail(
            match change {
                ReplicatedChange::Update => sql_err!(
                    sqlstate::INVALID_COLUMN_REFERENCE,
                    "cannot update table \"{}\"",
                    name.as_str()
                ),
                ReplicatedChange::Delete => sql_err!(
                    sqlstate::INVALID_COLUMN_REFERENCE,
                    "cannot delete from table \"{}\"",
                    name.as_str()
                ),
            },
            format_args!("{detail}"),
        )
    };
    let valid = match change {
        ReplicatedChange::Update => description.update,
        ReplicatedChange::Delete => description.delete,
    };
    if !valid.row_filter {
        return Err(refused(
            "Column used in the publication WHERE expression is not part of the replica identity.",
        ));
    }
    if !valid.column_list {
        return Err(refused(
            "Column list used by the publication does not cover the replica identity.",
        ));
    }
    if !valid.generated_columns {
        return Err(refused(
            "Replica identity must not contain unpublished generated columns.",
        ));
    }
    if replica_identity_index_columns(storage, table, txid)?.is_some()
        || storage.table_def(table, txid).replica_identity
            == crate::storage::ReplicaIdentityMode::Full
    {
        return Ok(());
    }
    match change {
        ReplicatedChange::Update if description.publishes_update => {
            Err(crate::sql::error_position::with_computed_hint(
                sql_err!(
                    sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "cannot update table \"{}\" because it does not have a replica identity and publishes updates",
                    name.as_str()
                ),
                format_args!(
                    "To enable updating the table, set REPLICA IDENTITY using ALTER TABLE."
                ),
            ))
        }
        ReplicatedChange::Delete if description.publishes_delete => {
            Err(crate::sql::error_position::with_computed_hint(
                sql_err!(
                    sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "cannot delete from table \"{}\" because it does not have a replica identity and publishes deletes",
                    name.as_str()
                ),
                format_args!(
                    "To enable deleting from the table, set REPLICA IDENTITY using ALTER TABLE."
                ),
            ))
        }
        _ => Ok(()),
    }
}

/// [`check_replica_identity`] for each change in turn.
pub(crate) fn check_replica_identity_for(
    storage: &Storage,
    table: usize,
    changes: &[ReplicatedChange],
    txid: u32,
    arena: &Arena,
) -> Result<(), SqlError> {
    for &change in changes {
        check_replica_identity(storage, table, change, txid, arena)?;
    }
    Ok(())
}

/// The statement-level part of a write that [`check_write_target`] reads.
pub(crate) struct WriteTarget<'q, 'a, Definition0: crate::storage::DefinitionBacking> {
    pub(crate) table: usize,
    pub(crate) inheritance: crate::sql::ast::RelationInheritance,
    pub(crate) definition: &'q crate::storage::TableDefinition<Definition0>,
    pub(crate) alias: Option<&'q str>,
    /// The condition pruning reads: the `WHERE` of an `UPDATE` or `DELETE`,
    /// the `ON` of a `MERGE` whose target rows are not all kept.
    pub(crate) condition: Option<&'a Expr<'a>>,
    /// Whether the condition also reads a `FROM`, `USING` or `MERGE` source.
    pub(crate) joined: bool,
}

/// PostgreSQL's executor startup check of a write's result relations: the
/// target, or the members of a partitioned or inheritance target that plan
/// time and initial pruning keep, each checked for `changes` in order.
pub(crate) fn check_write_target<'a, Definition0: crate::storage::DefinitionBacking>(
    storage: &Storage,
    target: WriteTarget<'_, 'a, Definition0>,
    changes: &[ReplicatedChange],
    params: &[Datum<'a>],
    seq_session: &crate::sql::guc::SeqSession,
    txid: u32,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    if changes.is_empty()
        || storage
            .publications_with_slots_visible_to(txid)
            .next()
            .is_none()
    {
        return Ok(());
    }
    let mark = arena.mark();
    let checked = (|| {
        let catalog = crate::sql::query::storage_catalog(storage, arena, txid);
        let sequences = crate::sql::sequence::SeqEval::new(storage, seq_session, txid);
        let hooks = EvalHooks {
            catalog: Some(&catalog),
            sequences: Some(&sequences),
            ..NO_HOOKS
        };
        let leaves = dml_leaves_at(
            crate::sql::query::partition_prune::PruneStage::Startup,
            storage,
            target.table,
            target.inheritance,
            target.definition,
            target.alias,
            target.condition,
            params,
            &hooks,
            target.joined,
            txid,
            arena,
        )?;
        for &leaf in leaves {
            check_replica_identity_for(storage, leaf, changes, txid, arena)?;
        }
        Ok(())
    })();
    // Only the verdict leaves; pruning scratch is discarded.
    unsafe { arena.rewind_to(mark) };
    checked
}

/// Which parts of the replicated change are valid for one command.
#[derive(Clone, Copy)]
struct ChangeValidity {
    row_filter: bool,
    column_list: bool,
    generated_columns: bool,
}

impl ChangeValidity {
    const VALID: Self = Self {
        row_filter: true,
        column_list: true,
        generated_columns: true,
    };
}

/// PostgreSQL's `PublicationDesc` of one table.
#[derive(Clone, Copy)]
struct PublicationDescription {
    publishes_insert: bool,
    publishes_update: bool,
    publishes_delete: bool,
    publishes_truncate: bool,
    update: ChangeValidity,
    delete: ChangeValidity,
}

/// A publication that applies to the table, at the place PostgreSQL's
/// membership list puts it: the table's own publications, its schema's,
/// then each partition ancestor's and that ancestor's schema's, then the
/// `FOR ALL TABLES` ones; each group in publication OID order.
#[derive(Clone, Copy)]
struct Candidate {
    rank: u32,
    oid: i32,
    slot: usize,
}

/// `RelationBuildPublicationDesc`.
fn describe_publications(
    storage: &Storage,
    table: usize,
    txid: u32,
    arena: &Arena,
) -> Result<PublicationDescription, SqlError> {
    let mut description = PublicationDescription {
        publishes_insert: false,
        publishes_update: false,
        publishes_delete: false,
        publishes_truncate: false,
        update: ChangeValidity::VALID,
        delete: ChangeValidity::VALID,
    };
    let capacity = storage.publications_with_slots_visible_to(txid).count();
    let candidates = arena
        .alloc_slice_with(capacity, |_| Candidate {
            rank: 0,
            oid: 0,
            slot: 0,
        })
        .map_err(|_| arena_full())?;
    let mut count = 0usize;
    for (slot, publication) in storage.publications_with_slots_visible_to(txid) {
        if count == candidates.len() {
            break;
        }
        let definition = publication.definition_for(txid);
        if let Some(rank) = membership_rank(storage, &definition, table, txid) {
            candidates[count] = Candidate {
                rank,
                oid: publication.oid(),
                slot,
            };
            count += 1;
        }
    }
    let candidates = &mut candidates[..count];
    // Insertion sort: the list is short and sorting must not allocate.
    for index in 1..candidates.len() {
        let mut position = index;
        while position > 0
            && (candidates[position - 1].rank, candidates[position - 1].oid)
                > (candidates[position].rank, candidates[position].oid)
        {
            candidates.swap(position - 1, position);
            position -= 1;
        }
    }
    for candidate in candidates.iter() {
        let publication = storage.publication_at(candidate.slot).definition_for(txid);
        description.publishes_insert |= publication.publish_insert;
        description.publishes_update |= publication.publish_update;
        description.publishes_delete |= publication.publish_delete;
        description.publishes_truncate |= publication.publish_truncate;
        let changes_rows = publication.publish_update || publication.publish_delete;
        if !publication.all_tables
            && changes_rows
            && row_filter_reads_other_columns(storage, &publication, table, txid, arena)?
        {
            if publication.publish_update {
                description.update.row_filter = false;
            }
            if publication.publish_delete {
                description.delete.row_filter = false;
            }
        }
        if changes_rows {
            let (column_list, generated) = invalid_columns(storage, &publication, table, txid)?;
            // PostgreSQL assigns both verdicts whenever either fails, so a
            // later publication can make an earlier column list valid again.
            if column_list || generated {
                if publication.publish_update {
                    description.update.column_list = !column_list;
                    description.update.generated_columns = !generated;
                }
                if publication.publish_delete {
                    description.delete.column_list = !column_list;
                    description.delete.generated_columns = !generated;
                }
            }
        }
        let publishes_all = description.publishes_insert
            && description.publishes_update
            && description.publishes_delete
            && description.publishes_truncate;
        if publishes_all
            && ((!description.update.row_filter && !description.delete.row_filter)
                || (!description.update.column_list && !description.delete.column_list)
                || (!description.update.generated_columns && !description.delete.generated_columns))
        {
            break;
        }
    }
    Ok(description)
}

/// The partition parent of `table`, if it is a partition.
fn partition_parent(storage: &Storage, table: usize, txid: u32) -> Option<usize> {
    storage
        .table_def(table, txid)
        .partition
        .attachment
        .map(|attachment| usize::from(attachment.parent))
}

/// The member of `publication` that gives `table` its own membership row in
/// PostgreSQL (`pg_publication_rel`): the table itself, or an ordinary
/// inheritance ancestor listed without `ONLY`, whose row filter and column
/// list its descendants received.
pub(crate) fn relation_member(
    storage: &Storage,
    publication: &crate::storage::PublicationDefinition,
    table: usize,
    txid: u32,
) -> Option<usize> {
    let members = &publication.tables[..publication.table_count];
    members
        .iter()
        .position(|member| usize::from(*member) == table)
        .or_else(|| {
            members.iter().enumerate().position(|(index, member)| {
                let member = usize::from(*member);
                publication.table_include_descendants[index]
                    && storage.relation_descends_from(table, member, txid)
                    && !storage.partition_descends_from(table, member, txid)
            })
        })
}

/// Whether `publication` publishes the schema `table` lives in.
fn schema_member(
    storage: &Storage,
    publication: &crate::storage::PublicationDefinition,
    table: usize,
    txid: u32,
) -> bool {
    publication.schema_count != 0
        && storage
            .find_schema_visible(storage.table_def(table, txid).schema.as_str(), txid)
            .is_some_and(|schema| {
                publication.schemas[..publication.schema_count].contains(&(schema as u8))
            })
}

/// Where `publication` first appears in `table`'s membership list, or
/// `None` when it does not apply to `table`.
fn membership_rank(
    storage: &Storage,
    publication: &crate::storage::PublicationDefinition,
    table: usize,
    txid: u32,
) -> Option<u32> {
    if publication.all_tables {
        return Some(u32::MAX);
    }
    let mut rank = 0u32;
    let mut current = Some(table);
    while let Some(relation) = current {
        if relation_member(storage, publication, relation, txid).is_some() {
            return Some(rank);
        }
        if schema_member(storage, publication, relation, txid) {
            return Some(rank + 1);
        }
        rank = rank.saturating_add(2);
        current = partition_parent(storage, relation, txid);
    }
    None
}

/// The relation whose membership row supplies `table`'s row filter and
/// column list: with `publish_via_partition_root`, the topmost partition
/// ancestor in the publication (`GetTopMostAncestorInPublication`).
fn published_as(
    storage: &Storage,
    publication: &crate::storage::PublicationDefinition,
    table: usize,
    txid: u32,
) -> usize {
    if !publication.publish_via_partition_root {
        return table;
    }
    let mut topmost = table;
    let mut current = partition_parent(storage, table, txid);
    while let Some(ancestor) = current {
        if relation_member(storage, publication, ancestor, txid).is_some()
            || schema_member(storage, publication, ancestor, txid)
        {
            topmost = ancestor;
        }
        current = partition_parent(storage, ancestor, txid);
    }
    topmost
}

/// `pub_rf_contains_invalid_column`: whether the row filter `table` is
/// published with reads a column outside its replica identity index.
fn row_filter_reads_other_columns(
    storage: &Storage,
    publication: &crate::storage::PublicationDefinition,
    table: usize,
    txid: u32,
    arena: &Arena,
) -> Result<bool, SqlError> {
    if storage.table_def(table, txid).replica_identity == crate::storage::ReplicaIdentityMode::Full
    {
        return Ok(false);
    }
    let source = published_as(storage, publication, table, txid);
    let Some(member) = relation_member(storage, publication, source, txid) else {
        return Ok(false);
    };
    let filter = publication.table_filters.get(member);
    if filter.is_empty() {
        return Ok(false);
    }
    let identity =
        replica_identity_index_columns(storage, table, txid)?.unwrap_or(ColumnSet::EMPTY);
    let variables = {
        let source_definition = storage.table_def(source, txid);
        let expression = crate::sql::parser::parse_expr(filter, arena)?;
        ddl::expression_variables(expression, &*source_definition)?
    };
    if variables.has_whole_row() {
        return Ok(true);
    }
    // The filter names the published relation's columns; the identity is
    // the changed table's, matched by name.
    Ok(variables
        .columns()
        .iter()
        .any(|column| !identity_has(storage, source, column, table, identity, txid)))
}

/// Whether column `column` of `source` is, by name, a column of `table` in
/// `identity`.
fn identity_has(
    storage: &Storage,
    source: usize,
    column: usize,
    table: usize,
    identity: ColumnSet,
    txid: u32,
) -> bool {
    let name = storage.table_def(source, txid).columns()[column].name;
    storage
        .table_def(table, txid)
        .column_index(name.as_str())
        .is_some_and(|column| identity.contains(column))
}

/// `pub_contains_invalid_column`: whether the column list leaves out a
/// replica identity column, and whether the replica identity holds a
/// generated column the publication does not publish.
fn invalid_columns(
    storage: &Storage,
    publication: &crate::storage::PublicationDefinition,
    table: usize,
    txid: u32,
) -> Result<(bool, bool), SqlError> {
    let source = published_as(storage, publication, table, txid);
    let column_list = if publication.all_tables {
        None
    } else {
        relation_member(storage, publication, source, txid)
            .map(|member| publication.table_column_masks[member])
            .filter(|columns| !columns.is_empty())
    };
    let publishes_stored =
        publication.publish_generated_columns == crate::storage::PublishGeneratedColumns::Stored;
    let unpublished = |generation: Option<crate::storage::Generation>| match generation {
        Some(crate::storage::Generation::Stored) => !publishes_stored,
        Some(crate::storage::Generation::Virtual) => true,
        None => false,
    };
    if storage.table_def(table, txid).replica_identity == crate::storage::ReplicaIdentityMode::Full
    {
        // FULL allows no column list, and its row holds every generated
        // column: stored ones are published only with
        // `publish_generated_columns = stored`, virtual ones never.
        let generated = storage
            .table_def(table, txid)
            .columns()
            .iter()
            .any(|column| unpublished(column.default.generation()));
        return Ok((column_list.is_some(), generated));
    }
    let identity =
        replica_identity_index_columns(storage, table, txid)?.unwrap_or(ColumnSet::EMPTY);
    let mut invalid_column_list = false;
    let mut invalid_generated = false;
    for column in identity.iter() {
        let Some(listed) = column_list else {
            if unpublished(
                storage.table_def(table, txid).columns()[column]
                    .default
                    .generation(),
            ) {
                invalid_generated = true;
                break;
            }
            continue;
        };
        invalid_column_list |= !identity_has(storage, table, column, source, listed, txid);
        if invalid_column_list && invalid_generated {
            break;
        }
    }
    Ok((invalid_column_list, invalid_generated))
}
