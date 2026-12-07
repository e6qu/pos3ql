//! Index keys keep one table shape through decoding, evaluation and publication.

use super::*;

#[allow(clippy::large_enum_variant)] // Inline storage avoids runtime heap allocation.
pub(super) enum EnforcerRows {
    Rebuild,
    ReusePrepared,
    RebuildRecovered,
    /// Rebuilds every binding but other indexes' expression or partial
    /// ones, whose keys `REINDEX INDEX` does not compute.
    RebuildIndex(u64),
    /// After a rewrite that kept the values of `kept_values` (new ordinals),
    /// keeps each published binding that reads only those, its columns
    /// renumbered by `transition` (published ordinal to new ordinal), and
    /// rebuilds the others.
    ReuseKept {
        kept_values: ColumnSet,
        transition: SharedSlice<u16>,
    },
}

pub(super) struct ValueKeyPreparation {
    definitions: TableDefinitionImages,
    target: TableDefinitionTarget,
    layout: row_layout::RowLayout,
}

impl ValueKeyPreparation {
    pub(super) fn capture(
        storage: &Storage,
        table: usize,
        transaction: u32,
    ) -> Result<Self, SqlError> {
        let definitions = storage.table_definition_images();
        let (target, _) = definitions.selection(storage, table, transaction)?;
        let (definition, publication) = row_ownership::acquire(|| {
            Ok((
                storage.tables[table].definition.try_read_for_batch()?,
                row_ownership::try_read(
                    &storage.tables[table].publication,
                    "table publication lock poisoned",
                )?,
            ))
        });
        if !target.matches_definition(storage, &definition) {
            return Err(Self::changed());
        }
        Ok(Self {
            definitions,
            target,
            layout: publication.row_layout,
        })
    }

    fn changed() -> SqlError {
        sql_err!(
            sqlstate::SERIALIZATION_FAILURE,
            "table definition changed while index keys were being prepared"
        )
    }

    pub(super) fn definition(&self) -> &TableDef {
        self.definitions
            .retained_definition(self.target.table(), self.target.transaction())
            .expect("key preparation owns its selected definition")
    }

    pub(super) fn matches_index_source(&self, index: &IndexDef) -> bool {
        matches!(index.relation, IndexRelationSource::Table)
            && index
                .table_binding
                .is_some_and(|binding| binding.source == self.target.source)
    }

    pub(super) fn validate_definition(
        &self,
        storage: &Storage,
        definition: &table_definitions::DefinitionState,
    ) -> Result<(), SqlError> {
        if self.target.matches_definition(storage, definition) {
            Ok(())
        } else {
            Err(Self::changed())
        }
    }

    pub(super) fn validate_row(&self, home: &RowByteRead) -> Result<(), SqlError> {
        let identity = self
            .definitions
            .retained_identity(self.target.table(), self.target.transaction())
            .expect("key preparation retains its table lifetime");
        validate_row_layout(home, identity.created_at, self.layout)
    }

    pub(super) fn index(&self, storage: &Storage, created_at: u64) -> Result<IndexDef, SqlError> {
        self.find_index(storage, created_at)?.ok_or_else(|| {
            sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "index definition changed while its keys were being prepared"
            )
        })
    }

    /// The index created at `created_at` in this table shape, if the
    /// transaction sees one.
    pub(super) fn find_index(
        &self,
        storage: &Storage,
        created_at: u64,
    ) -> Result<Option<IndexDef>, SqlError> {
        let (definition, indexes) = row_ownership::acquire(|| {
            Ok((
                storage.tables[self.target.table()]
                    .definition
                    .try_read_for_batch()?,
                row_ownership::try_mutex(&storage.index_catalog, "index catalog lock poisoned")?,
            ))
        });
        self.validate_definition(storage, &definition)?;
        Ok(indexes
            .iter()
            .find(|index| {
                index.visible_to(self.target.transaction())
                    && matches!(index.relation, IndexRelationSource::Table)
                    && index.created_at == created_at
                    && index.database == definition.identity.database
            })
            .and_then(|index| {
                storage.project_index_binding_locked(*index, &definition, self.target.transaction())
            }))
    }
}

pub(super) struct ValueBindingRead {
    enforcer: EnforcerSnapshot,
    schema: [ColType; MAX_COLUMNS],
    n_columns: usize,
    created_at: u64,
    layout: row_layout::RowLayout,
    definition: Option<ValueKeyPreparation>,
}

impl ValueBindingRead {
    pub(super) fn capture(
        storage: &Storage,
        table: usize,
        binding: usize,
    ) -> Result<Self, SqlError> {
        let transaction = storage.tables[table]
            .publication_read()
            .enforcer_transaction;
        let definition = storage.table_def(table, transaction);
        let target = storage.table_definition_target(table, transaction, &definition);
        let (enforcer, layout) = {
            let publication = storage.tables[table].publication_read();
            if publication.enforcer_transaction != transaction {
                return Err(ValueKeyPreparation::changed());
            }
            let enforcer = publication
                .enforcers
                .get(binding)
                .and_then(Option::as_ref)
                .cloned()
                .map(|selected| EnforcerSnapshot {
                    binding: selected,
                    state: publication.enforcer_state[binding],
                    evaluation_txid: publication.enforcer_transaction,
                })
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::SERIALIZATION_FAILURE,
                        "selected index binding no longer exists"
                    )
                })?;
            (enforcer, publication.row_layout)
        };
        let mut schema = [ColType::Bool; MAX_COLUMNS];
        let n_columns = definition.schema(&mut schema);
        let created_at = definition.identity().created_at;
        drop(definition);
        let definition = if enforcer.source != super::BindingSource::Columns {
            let selection = ValueKeyPreparation::capture(storage, table, transaction)?;
            let definition = storage.tables[table].definition.read();
            if !target.matches_definition(storage, &definition) {
                return Err(ValueKeyPreparation::changed());
            }
            selection.validate_definition(storage, &definition)?;
            Some(selection)
        } else {
            None
        };
        Ok(Self {
            enforcer,
            schema,
            n_columns,
            created_at,
            layout,
            definition,
        })
    }

    pub(super) fn schema(&self) -> &[ColType] {
        &self.schema[..self.n_columns]
    }

    pub(super) fn validate_row(&self, home: &RowByteRead) -> Result<(), SqlError> {
        validate_row_layout(home, self.created_at, self.layout)
    }

    pub(super) fn with_values<R>(
        &self,
        storage: &Storage,
        arena: &Arena,
        values: &[Datum],
        visit: impl FnOnce(Option<&[Datum]>, &[Datum], &EnforcerSnapshot) -> Result<R, SqlError>,
    ) -> Result<R, SqlError> {
        if values.len() != self.n_columns {
            return Err(sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "row values do not match the selected index definition"
            ));
        }
        match &self.definition {
            Some(selection) => storage.with_value_binding_values_for(
                arena,
                selection,
                &self.enforcer,
                self.enforcer.evaluation_txid,
                values,
                |key, values, _| visit(key, values, &self.enforcer),
            ),
            None => Storage::with_plain_value_binding_values(
                &self.enforcer,
                values,
                |key, values, _| visit(key, values, &self.enforcer),
            ),
        }
    }
}

fn validate_row_layout(
    home: &RowByteRead,
    created_at: u64,
    layout: row_layout::RowLayout,
) -> Result<(), SqlError> {
    let snapshot = match &home.0 {
        RowByteSource::Visible(image) => image.snapshot(),
        RowByteSource::Snapshot(snapshot) => *snapshot,
        // Exclusive replay and maintenance supply physical metadata explicitly.
        RowByteSource::Physical(_) => return Ok(()),
    };
    if snapshot.created_at != created_at || snapshot.row_layout != layout {
        return Err(sql_err!(
            sqlstate::SERIALIZATION_FAILURE,
            "retained row layout does not match the selected index definition"
        ));
    }
    Ok(())
}

pub(super) struct PreparedRowKeys {
    target: TableDefinitionTarget,
    columns: SharedSlice<ColumnMeta>,
    bindings: SharedSlice<Option<Enforcer>>,
    evaluation_txid: u32,
    pub(super) hashes: MutableSlice<(usize, u64)>,
    pub(super) count: usize,
}

pub(super) struct PreparedCommittedRow {
    pub(super) origin: type_references::CatalogOrigin,
    pub(super) table: usize,
    pub(super) rowid: u64,
    pub(super) transaction: u32,
    pub(super) head: u64,
    pub(super) keys: PreparedRowKeyImage,
    pub(super) rewritten: bool,
}

#[derive(Debug, Clone)]
pub(super) struct PreparedRowKeyImage {
    target: TableDefinitionTarget,
    columns: SharedSlice<ColumnMeta>,
    bindings: SharedSlice<Option<Enforcer>>,
    pub(super) hashes: SharedSlice<(usize, u64)>,
    evaluation_txid: u32,
}

impl PreparedRowKeyImage {
    pub(super) fn capture(
        storage: &Storage,
        table: usize,
        rowid: u64,
        home: Option<VisibleRowHome>,
        change: &PendingChange,
        transaction: u32,
    ) -> Result<Self, SqlError> {
        let mut prepared =
            PreparedRowKeys::capture(storage, table, rowid, home, change, transaction)?;
        while prepared.hashes.len() > prepared.count {
            let _ = prepared.hashes.pop();
        }
        let hashes = prepared.hashes.freeze();
        Ok(Self {
            target: prepared.target,
            columns: prepared.columns,
            bindings: prepared.bindings,
            hashes,
            evaluation_txid: prepared.evaluation_txid,
        })
    }

    pub(super) fn validate_definition(
        &self,
        storage: &Storage,
        definition: &table_definitions::DefinitionState,
    ) -> Result<(), SqlError> {
        let same_lifetime = self.target.source.matches(
            storage,
            definition.identity.database,
            definition.identity.created_at,
            definition.identity.existence,
        );
        let promoted = self.target.pending_revision != 0
            && definition.committed_revision
                == TableDefinitionRevision::catalog(self.target.pending_revision);
        // Definition publication precedes row publication. Renames and foreign
        // key reference moves can also advance dependent definition revisions
        // without changing their encoded columns or prepared index hashes.
        let committed_columns = definition.committed().columns();
        let same_encoding = self.columns.len() == committed_columns.len()
            && self
                .columns
                .iter()
                .zip(committed_columns)
                .all(|(selected, current)| {
                    selected.ctype == current.ctype
                        && selected.user_type == current.user_type
                        && selected.type_mod == current.type_mod
                });
        if self.target.matches_definition(storage, definition)
            || (same_lifetime && (promoted || same_encoding))
        {
            Ok(())
        } else {
            Err(ValueKeyPreparation::changed())
        }
    }

    pub(super) fn validate_bindings(&self, publication: &TablePublication) -> Result<(), SqlError> {
        if self.evaluation_txid == publication.enforcer_transaction
            && same_bindings(&self.bindings, &publication.enforcers, false)
        {
            Ok(())
        } else {
            Err(sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "index bindings changed after row keys were prepared"
            ))
        }
    }
}

impl PreparedRowKeys {
    /// Computes the keys `change` moves in the published bindings: only
    /// those whose entry for the row it replaces.
    pub(super) fn capture(
        storage: &Storage,
        table: usize,
        rowid: u64,
        home: Option<VisibleRowHome>,
        change: &PendingChange,
        transaction: u32,
    ) -> Result<Self, SqlError> {
        let definition = storage.table_def(table, transaction);
        let target = storage.table_definition_target(table, transaction, &definition);
        let (bindings, layout, evaluation_txid) = {
            let publication = storage.tables[table].publication();
            (
                publication.enforcers.clone(),
                publication.row_layout,
                publication.enforcer_transaction,
            )
        };
        let plain = bindings
            .iter()
            .flatten()
            .all(|binding| binding.source == super::BindingSource::Columns);
        let mut schema = [ColType::Bool; MAX_COLUMNS];
        let n_columns = if plain {
            definition.schema(&mut schema)
        } else {
            0
        };
        let created_at = definition.identity().created_at;
        let columns = definition.columns.clone();
        drop(definition);
        let hash_capacity = if home.is_some() { bindings.len() } else { 0 };
        let mut hashes = storage
            .metadata_pool
            .lease(hash_capacity)
            .map_err(|error| sql_err!(sqlstate::PROGRAM_LIMIT_EXCEEDED, "{}", error))?;
        for _ in 0..hash_capacity {
            hashes
                .push_reserved((0usize, 0u64))
                .expect("reserved binding hash count");
        }
        let mut result = Self {
            target,
            columns,
            bindings,
            evaluation_txid,
            hashes,
            count: 0,
        };
        let count = result
            .bindings
            .iter()
            .take_while(|entry| entry.is_some())
            .count();
        if let Some(home) = home.filter(|_| count != 0) {
            if plain {
                let home = RowByteRead::from(home);
                validate_row_layout(&home, created_at, layout)?;
                storage.with_row_bytes(table, rowid, home, |bytes| {
                    let mut values = [Datum::Null; MAX_COLUMNS];
                    rowenc::decode(bytes, &schema[..n_columns], &mut values)?;
                    for (binding, enforcer) in result.bindings[..count].iter().enumerate() {
                        let enforcer = enforcer.as_ref().expect("selected binding");
                        if !change.moves_binding_entry(enforcer.dependency_mask)
                            || (!enforcer.holds_null_keys
                                && enforcer
                                    .columns()
                                    .iter()
                                    .any(|&column| values[usize::from(column)].is_null()))
                        {
                            continue;
                        }
                        result.hashes[result.count] = (
                            binding,
                            hash_key_catalog(
                                storage,
                                result.evaluation_txid,
                                &values[..n_columns],
                                enforcer.columns(),
                            )?,
                        );
                        result.count += 1;
                    }
                    Ok(())
                })?;
                return Ok(result);
            }
            let selection = ValueKeyPreparation::capture(storage, table, transaction)?;
            let definition = storage.tables[table].definition.read();
            result.validate_definition(storage, &definition)?;
            selection.validate_definition(storage, &definition)?;
            drop(definition);
            let mut moved = storage
                .metadata_pool
                .lease(count)
                .map_err(|error| sql_err!(sqlstate::PROGRAM_LIMIT_EXCEEDED, "{}", error))?;
            for enforcer in &result.bindings[..count] {
                moved
                    .push_reserved(
                        enforcer
                            .as_ref()
                            .filter(|enforcer| change.moves_binding_entry(enforcer.dependency_mask))
                            .cloned(),
                    )
                    .expect("reserved binding count");
            }
            result.count = storage.row_enforcer_hashes_for(
                table,
                rowid,
                home,
                &selection,
                EnforcerBindings {
                    entries: &moved[..count],
                    evaluation_txid: result.evaluation_txid,
                },
                &mut result.hashes,
            )?;
        }
        Ok(result)
    }

    pub(super) fn validate_definition(
        &self,
        storage: &Storage,
        definition: &table_definitions::DefinitionState,
    ) -> Result<(), SqlError> {
        if self.target.matches_definition(storage, definition) {
            Ok(())
        } else {
            Err(ValueKeyPreparation::changed())
        }
    }

    #[cfg(test)]
    pub(super) fn validate_bindings(&self, publication: &TablePublication) -> Result<(), SqlError> {
        if same_bindings(&self.bindings, &publication.enforcers, false) {
            Ok(())
        } else {
            Err(sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "index bindings changed while row publication was being prepared"
            ))
        }
    }
}

pub(super) fn same_bindings(
    selected: &[Option<Enforcer>],
    current: &[Option<Enforcer>],
    include_publication_state: bool,
) -> bool {
    selected.len() == current.len()
        && selected
            .iter()
            .zip(current)
            .all(|(selected, current)| match (selected, current) {
                (None, None) => true,
                (Some(selected), Some(current)) => {
                    // Selected leases prevent these pool slots from being reused.
                    selected.cache.slot() == current.cache.slot()
                        && (!include_publication_state || selected.metadata == current.metadata)
                }
                _ => false,
            })
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;
    use crate::storage::tests::{make_def, test_budget, test_config};

    fn fixture(caches: usize) -> (Storage, usize) {
        let mut config = test_config();
        config.max_value_indexes = caches;
        let mut budget = test_budget(&config);
        let mut storage = Storage::new(&config, &mut budget, 0).unwrap();
        let mut definition = make_def(
            "key_orders",
            &[
                ("id", ColType::Int4, true),
                ("amount", ColType::Int4, false),
            ],
        );
        definition.columns[0].primary = true;
        definition.columns[0].unique = true;
        let table = storage.create_table(definition).unwrap();
        let home = storage
            .heap
            .append_row(&[Datum::Int4(1), Datum::Int4(11)])
            .unwrap();
        let generation = storage.table(table).generation();
        storage.tables[table]
            .rows
            .insert(1, RowState::committed_in_generation(home, 7, generation))
            .unwrap();
        storage.set_lsn(7);
        storage.refresh_enforcers(table).unwrap();
        (storage, table)
    }

    fn key_rows(storage: &Storage, table: usize, id: i32) -> usize {
        let hash = hash_key_catalog(storage, 0, &[Datum::Int4(id)], &[0]).unwrap();
        let mut count = 0;
        assert!(
            storage
                .probe_value(table, &[0], hash, |_, _| {
                    count += 1;
                    Ok(())
                })
                .unwrap()
        );
        count
    }

    fn pending(storage: &Storage, table: usize, rowid: u64, txid: u32, id: i32) {
        let home = storage
            .heap
            .append_row(&[Datum::Int4(id), Datum::Int4(11)])
            .unwrap();
        storage
            .write_pending(table, rowid, txid, 1, Some(home))
            .unwrap();
    }

    #[test]
    fn key_preparation_retains_bindings_without_metadata_admission_after_durability() {
        let (storage, table) = fixture(4);
        pending(&storage, table, 1, 8, 2);
        storage
            .prepare_commit_row_keys(8, core::iter::once((table, 1)))
            .unwrap();
        storage
            .prepare_commit_generations(8, core::iter::once((table, 1)), core::iter::empty())
            .unwrap();
        let selected_bindings = storage.tables[table].enforcers();
        let mut occupied = Vec::new();
        while let Ok(lease) = storage.metadata_pool.lease::<u8>(64) {
            occupied.push(lease);
        }
        crate::mem::guard::forbid_alloc(|| {
            let error = storage
                .build_enforcers_visible(table, None, EnforcerRows::Rebuild, None)
                .unwrap_err();
            assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
            assert!(error.message.as_str().contains("table metadata"));
            assert!(same_bindings(
                &selected_bindings,
                &storage.tables[table].enforcers(),
                true
            ));
            storage.publish_row(table, 1, 8, 9, false).unwrap();
            assert_eq!(key_rows(&storage, table, 1), 0);
            assert_eq!(key_rows(&storage, table, 2), 1);
        });
        drop(occupied);
        crate::mem::guard::forbid_alloc(|| {
            storage
                .build_enforcers_visible(table, None, EnforcerRows::Rebuild, None)
                .unwrap();
            assert_eq!(key_rows(&storage, table, 2), 1);
        });
    }

    #[test]
    fn key_preparation_index_undo_restores_roots_with_no_metadata_space() {
        let (storage, table) = fixture(4);
        let original = storage.tables[table].enforcers();
        let mut index = IndexDef {
            schema: SqlName::parse("public").unwrap(),
            table: SqlName::parse("key_orders").unwrap(),
            name: SqlName::parse("first_amount_index").unwrap(),
            n_cols: 1,
            collations: [Collation::None; MAX_INDEX_COLS],
            ..IndexDef::EMPTY
        };
        index.columns[0] = 1;
        let first = storage.create_index(index, 8).unwrap();
        storage
            .prepare_index_enforcers(
                table,
                8,
                BindingChange::IndexCreate {
                    created_at: storage.index(first).created_at,
                    slot: first as u32,
                },
            )
            .unwrap();
        index.name = SqlName::parse("second_amount_index").unwrap();
        let second = storage.create_index(index, 8).unwrap();
        storage
            .prepare_index_enforcers(
                table,
                8,
                BindingChange::IndexCreate {
                    created_at: storage.index(second).created_at,
                    slot: second as u32,
                },
            )
            .unwrap();
        assert_eq!(storage.tables[table].enforcer_count(), 2);
        let mut occupied = Vec::new();
        while let Ok(lease) = storage.metadata_pool.lease::<u8>(64) {
            occupied.push(lease);
        }
        crate::mem::guard::forbid_alloc(|| {
            storage.rollback_index_create(second);
            assert_eq!(storage.tables[table].enforcer_count(), 2);
            storage.rollback_index_create(first);
            assert!(same_bindings(
                &original,
                &storage.tables[table].enforcers(),
                true
            ));
            assert_eq!(storage.tables[table].publication().enforcer_transaction, 0);
            assert!(
                storage.tables[table]
                    .publication()
                    .binding_versions
                    .is_empty()
            );
            assert_eq!(key_rows(&storage, table, 1), 1);
            let spare: [_; 3] = core::array::from_fn(|_| storage.value_indexes.acquire().unwrap());
            assert!(storage.value_indexes.acquire().is_none());
            drop(spare);
        });
        drop(occupied);
    }

    #[test]
    fn key_preparation_failed_rebuild_preserves_working_cache_and_releases_candidates() {
        let (storage, table) = fixture(2);
        crate::mem::guard::forbid_alloc(|| {
            let before = storage.tables[table].enforcers();
            assert_eq!(key_rows(&storage, table, 1), 1);
            let mut index = IndexDef {
                schema: SqlName::parse("public").unwrap(),
                name: SqlName::parse("amount_index").unwrap(),
                table: SqlName::parse("key_orders").unwrap(),
                n_cols: 1,
                collations: [Collation::None; MAX_INDEX_COLS],
                ..IndexDef::EMPTY
            };
            index.columns[0] = 1;
            let slot = storage.create_index(index, 0).unwrap();
            storage.commit_index_create(slot).unwrap();
            let error = storage
                .build_enforcers_visible(table, None, EnforcerRows::Rebuild, None)
                .unwrap_err();
            assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
            assert!(same_bindings(
                &before,
                &storage.tables[table].enforcers(),
                true
            ));
            assert_eq!(key_rows(&storage, table, 1), 1);
            let spare = storage
                .value_indexes
                .acquire()
                .expect("failed candidate releases its reservation");
            assert!(storage.value_indexes.acquire().is_none());
            drop(spare);
            drop(before);
            assert_eq!(
                storage.drop_index("public", "amount_index", 8).unwrap(),
                Some(slot)
            );
            storage.commit_index_drop(slot).unwrap();
            storage
                .build_enforcers_visible(table, None, EnforcerRows::Rebuild, None)
                .unwrap();
            assert_eq!(key_rows(&storage, table, 1), 1);
        });
    }

    #[test]
    fn key_preparation_expression_failure_preserves_working_bindings() {
        let (storage, table) = fixture(4);
        crate::mem::guard::forbid_alloc(|| {
            let before = storage.tables[table].enforcers();
            let mut index = IndexDef {
                schema: SqlName::parse("public").unwrap(),
                name: SqlName::parse("bad_expression").unwrap(),
                table: SqlName::parse("key_orders").unwrap(),
                n_cols: 1,
                collations: [Collation::None; MAX_INDEX_COLS],
                ..IndexDef::EMPTY
            };
            index.expressions[0] = Some(index_expression_stackstr("id / (amount - 11)").unwrap());
            let slot = storage.create_index(index, 0).unwrap();
            storage.commit_index_create(slot).unwrap();
            assert_eq!(
                storage
                    .build_enforcers_visible(table, None, EnforcerRows::Rebuild, None)
                    .unwrap_err()
                    .sqlstate,
                sqlstate::DIVISION_BY_ZERO
            );
            assert!(same_bindings(
                &before,
                &storage.tables[table].enforcers(),
                true
            ));
            assert_eq!(key_rows(&storage, table, 1), 1);
            assert_eq!(
                storage.drop_index("public", "bad_expression", 8).unwrap(),
                Some(slot)
            );
            storage.commit_index_drop(slot).unwrap();
            storage
                .build_enforcers_visible(table, None, EnforcerRows::Rebuild, None)
                .unwrap();
            assert_eq!(key_rows(&storage, table, 1), 1);
        });
    }

    #[test]
    fn key_preparation_competing_rebuilds_keep_a_complete_published_cache() {
        let (storage, table) = fixture(8);
        let start = crate::mem::mutex::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let storage = &storage;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    crate::mem::guard::forbid_alloc(|| {
                        for _ in 0..16 {
                            if let Err(error) = storage.build_enforcers_visible(
                                table,
                                None,
                                EnforcerRows::Rebuild,
                                None,
                            ) {
                                assert!(
                                    error.sqlstate == sqlstate::SERIALIZATION_FAILURE
                                        || error.sqlstate == sqlstate::PROGRAM_LIMIT_EXCEEDED
                                );
                            }
                            assert_eq!(key_rows(storage, table, 1), 1);
                        }
                    });
                });
            }
        });
        crate::mem::guard::forbid_alloc(|| {
            storage
                .build_enforcers_visible(table, None, EnforcerRows::Rebuild, None)
                .unwrap();
            assert_eq!(key_rows(&storage, table, 1), 1);
        });
    }

    #[test]
    fn key_preparation_unindexed_creation_needs_no_statement_image_reservation() {
        let mut config = test_config();
        config.query_workspace_slots = 0;
        let mut budget = test_budget(&config);
        let storage = Storage::new(&config, &mut budget, 0).unwrap();
        let table = storage
            .create_table(make_def(
                "key_orders",
                &[
                    ("id", ColType::Int4, false),
                    ("amount", ColType::Int4, false),
                ],
            ))
            .unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert_eq!(storage.tables[table].enforcer_count(), 0);
            let deletion = PendingChange {
                txid: 0,
                cid: 0,
                loc: None,
                changed_columns: ColumnSet::EMPTY,
                changes_existence: true,
                moved_out: false,
            };
            let prepared =
                PreparedRowKeys::capture(&storage, table, 1, None, &deletion, 0).unwrap();
            assert_eq!(prepared.count, 0);
            prepared
                .validate_bindings(&storage.tables[table].publication())
                .unwrap();
            prepared
                .validate_definition(&storage, &storage.tables[table].definition.read())
                .unwrap();
        });
    }

    #[test]
    fn key_preparation_plain_indexes_do_not_copy_or_reserve_complete_definitions() {
        for indexed in [false, true] {
            let mut config = test_config();
            config.max_tables = 1;
            config.max_catalog_versions_per_object = 1;
            config.query_workspace_slots = 1;
            config.definition_image_slots = 2;
            let capacity = config.definition_image_slots;
            let mut budget = test_budget(&config);
            let storage = Storage::new(&config, &mut budget, 0).unwrap();
            let mut definition = make_def(
                "key_orders",
                &[
                    ("id", ColType::Int4, true),
                    ("amount", ColType::Int4, false),
                ],
            );
            definition.columns[0].primary = indexed;
            definition.columns[0].unique = indexed;
            let table = storage.create_table(definition).unwrap();
            storage.refresh_enforcers(table).unwrap();
            let mut readers = Vec::with_capacity(capacity);
            crate::mem::guard::forbid_alloc(|| {
                for _ in 0..capacity {
                    let reader = storage.table_definition_images();
                    reader.definition(&storage, table, 0).unwrap();
                    readers.push(reader);
                }
                let exhausted = storage.table_definition_images();
                let Err(error) = exhausted.definition(&storage, table, 0) else {
                    panic!("all definition images are held by readers");
                };
                assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
                pending(&storage, table, 1, 8, 2);
                storage.commit_row(table, 1, 8, 7).unwrap();
                if indexed {
                    assert_eq!(key_rows(&storage, table, 2), 1);
                    let state = storage.resident_row_state(table, 1).unwrap().unwrap();
                    let home = storage
                        .visible_row_home_at(table, 1, state, 0, SNAPSHOT_ALL, 7)
                        .unwrap()
                        .unwrap();
                    let mut output = [0; 128];
                    let (key_len, _, _) = storage
                        .encode_value_binding_entry(table, 0, 1, home, &mut output)
                        .unwrap()
                        .unwrap();
                    let mut key = [Datum::Null];
                    rowenc::decode(&output[..key_len], &[ColType::Int4], &mut key).unwrap();
                    assert!(matches!(key[0], Datum::Int4(2)));
                } else {
                    let row = storage.resident_row_state(table, 1).unwrap().unwrap();
                    assert_eq!(row.committed_lsn, 7);
                    assert!(row.pending_last().is_none());
                }
            });
        }
    }

    #[test]
    fn key_preparation_recovery_reuses_unexposed_buffers_and_keeps_durable_identity() {
        let (storage, table) = fixture(2);
        crate::mem::guard::forbid_alloc(|| {
            let handle = crate::store::ValueIndexHandle {
                roster: crate::store::BlockId([9; 32]),
                entries: 1,
                published_lsn: 7,
            };
            {
                let mut publication = storage.tables[table].publication();
                let enforcer = &mut publication.enforcer_state[0];
                enforcer.durable = Some(handle);
                enforcer.durable_dirty = false;
                enforcer.durable_rebuild = false;
            }
            let held = storage.value_indexes.acquire().unwrap();
            assert!(storage.value_indexes.acquire().is_none());
            storage.rebuild_recovered_enforcers().unwrap();
            assert!(!storage.statistics_wal_dirty(table));
            let enforcer = storage.tables[table].enforcer(0).unwrap();
            assert_eq!(enforcer.state.durable, Some(handle));
            assert!(!enforcer.state.durable_dirty);
            assert!(!enforcer.state.durable_rebuild);
            assert_eq!(key_rows(&storage, table, 1), 1);
            drop(held);
        });
    }

    #[test]
    fn key_preparation_recovery_uses_each_database_and_restores_context_after_errors() {
        let mut config = test_config();
        config.max_tables = 2;
        config.max_value_indexes = 2;
        let mut budget = test_budget(&config);
        let mut storage = Storage::new(&config, &mut budget, 0).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let mut tables = [0; 2];
            for (position, database) in [DatabaseOid::POSTGRES, DatabaseOid::TEMPLATE1]
                .into_iter()
                .enumerate()
            {
                storage.select_database_for_recovery(database).unwrap();
                let mut definition = make_def(
                    "key_orders",
                    &[
                        ("id", ColType::Int4, true),
                        ("amount", ColType::Int4, false),
                    ],
                );
                definition.columns[0].unique = true;
                let table = storage.create_table(definition).unwrap();
                let home = storage
                    .heap
                    .append_row(&[Datum::Int4(position as i32 + 1), Datum::Int4(11)])
                    .unwrap();
                let generation = storage.tables[table].generation();
                storage.tables[table]
                    .rows
                    .insert(1, RowState::committed_in_generation(home, 7, generation))
                    .unwrap();
                tables[position] = table;
            }
            storage.set_lsn(7);
            storage
                .select_database_for_recovery(DatabaseOid::POSTGRES)
                .unwrap();
            storage.rebuild_recovered_enforcers().unwrap();
            assert_eq!(storage.current_database_oid(), DatabaseOid::POSTGRES);
            assert_eq!(key_rows(&storage, tables[0], 1), 1);
            storage
                .select_database_for_recovery(DatabaseOid::TEMPLATE1)
                .unwrap();
            assert_eq!(key_rows(&storage, tables[1], 2), 1);
            let retained = storage.tables[tables[1]].enforcer(0).unwrap();
            storage
                .select_database_for_recovery(DatabaseOid::POSTGRES)
                .unwrap();
            assert_eq!(
                storage.rebuild_recovered_enforcers().unwrap_err().sqlstate,
                sqlstate::PROGRAM_LIMIT_EXCEEDED
            );
            assert_eq!(storage.current_database_oid(), DatabaseOid::POSTGRES);
            assert_eq!(retained.cache.read().len(), 1);
            drop(retained);
            storage.rebuild_recovered_enforcers().unwrap();
            assert_eq!(storage.current_database_oid(), DatabaseOid::POSTGRES);
            assert_eq!(key_rows(&storage, tables[0], 1), 1);
            storage
                .select_database_for_recovery(DatabaseOid::TEMPLATE1)
                .unwrap();
            assert_eq!(key_rows(&storage, tables[1], 2), 1);
            storage
                .select_database_for_recovery(DatabaseOid::POSTGRES)
                .unwrap();
        });
    }

    #[test]
    fn key_preparation_replaced_bindings_reject_publication_without_changing_rows() {
        let (storage, table) = fixture(4);
        crate::mem::guard::forbid_alloc(|| {
            pending(&storage, table, 1, 8, 2);
            let selected = storage.resident_row_state(table, 1).unwrap().unwrap();
            let prepared = storage
                .prepare_committed_row(table, 1, 8, false, selected)
                .unwrap()
                .unwrap();
            storage
                .prepare_commit_generations(8, core::iter::once((table, 1)), core::iter::empty())
                .unwrap();
            storage
                .build_enforcers_visible(table, None, EnforcerRows::Rebuild, None)
                .unwrap();
            let before = storage.tables[table].generation();
            let error = storage.publish_prepared_row(9, prepared).unwrap_err();
            assert_eq!(error.sqlstate, sqlstate::SERIALIZATION_FAILURE);
            assert_eq!(storage.tables[table].generation(), before);
            assert_eq!(key_rows(&storage, table, 1), 1);
            assert_eq!(key_rows(&storage, table, 2), 0);
            let row = storage.resident_row_state(table, 1).unwrap().unwrap();
            assert_eq!(row.committed_lsn, 7);
            assert_eq!(row.pending_last().unwrap().txid, 8);
            assert!(row.history.is_empty());
            drop(row);
            storage.release_commit_generations(8);
            storage.commit_row(table, 1, 8, 9).unwrap();
            assert_eq!(key_rows(&storage, table, 1), 0);
            assert_eq!(key_rows(&storage, table, 2), 1);
        });
    }

    #[test]
    fn key_preparation_index_commit_preserves_prepared_rows_without_another_reservation() {
        let (storage, table) = fixture(2);
        crate::mem::guard::forbid_alloc(|| {
            let index = IndexDef {
                schema: SqlName::parse("public").unwrap(),
                name: SqlName::parse("prepared_order_index").unwrap(),
                table: SqlName::parse("key_orders").unwrap(),
                n_cols: 1,
                collations: [Collation::None; MAX_INDEX_COLS],
                ..IndexDef::EMPTY
            };
            let slot = storage.create_index(index, 8).unwrap();
            storage
                .prepare_index_enforcers(
                    table,
                    8,
                    BindingChange::IndexCreate {
                        created_at: storage.index(slot).created_at,
                        slot: slot as u32,
                    },
                )
                .unwrap();
            storage.commit_index_create(slot).unwrap();
            pending(&storage, table, 1, 8, 2);
            storage.commit_row(table, 1, 8, 9).unwrap();
            let before = storage.tables[table].enforcers();
            let spare = storage.value_indexes.acquire().unwrap();
            assert!(storage.value_indexes.acquire().is_none());
            storage.finish_bindings(table, 8);
            let after = storage.tables[table].enforcers();
            assert!(same_bindings(&before, &after, false));
            assert_eq!(storage.tables[table].publication().enforcer_transaction, 0);
            assert_eq!(key_rows(&storage, table, 1), 0);
            assert_eq!(key_rows(&storage, table, 2), 1);
            assert_eq!(
                storage
                    .build_enforcers_visible(table, None, EnforcerRows::Rebuild, None)
                    .unwrap_err()
                    .sqlstate,
                sqlstate::PROGRAM_LIMIT_EXCEEDED
            );
            assert_eq!(key_rows(&storage, table, 2), 1);
            drop(spare);
        });
    }

    #[test]
    fn key_preparation_index_drop_retains_remaining_caches_with_a_full_pool() {
        let (storage, table) = fixture(4);
        crate::mem::guard::forbid_alloc(|| {
            let mut index = IndexDef {
                schema: SqlName::parse("public").unwrap(),
                name: SqlName::parse("dropped_amount_index").unwrap(),
                table: SqlName::parse("key_orders").unwrap(),
                n_cols: 1,
                collations: [Collation::None; MAX_INDEX_COLS],
                ..IndexDef::EMPTY
            };
            index.columns[0] = 1;
            let slot = storage.create_index(index, 8).unwrap();
            storage
                .prepare_index_enforcers(
                    table,
                    8,
                    BindingChange::IndexCreate {
                        created_at: storage.index(slot).created_at,
                        slot: slot as u32,
                    },
                )
                .unwrap();
            storage.commit_index_create(slot).unwrap();
            let selected = storage.tables[table].enforcers();
            let held = [
                storage.value_indexes.acquire().unwrap(),
                storage.value_indexes.acquire().unwrap(),
            ];
            assert!(storage.value_indexes.acquire().is_none());
            assert_eq!(
                storage
                    .drop_index("public", "dropped_amount_index", 8)
                    .unwrap(),
                Some(slot)
            );
            storage
                .prepare_index_enforcers(
                    table,
                    8,
                    BindingChange::IndexDrop {
                        created_at: storage.index(slot).created_at,
                        slot: slot as u32,
                    },
                )
                .unwrap();
            storage.commit_index_drop(slot).unwrap();
            storage.finish_bindings(table, 8);
            let current = storage.tables[table].enforcers();
            assert_eq!(storage.tables[table].enforcer_count(), 1);
            assert_eq!(
                current[0].as_ref().unwrap().cache.slot(),
                selected[0].as_ref().unwrap().cache.slot()
            );
            assert_eq!(key_rows(&storage, table, 1), 1);
            assert_eq!(selected[1].as_ref().unwrap().cache.read().len(), 1);
            assert!(
                storage.value_indexes.acquire().is_none(),
                "the old reader still owns the dropped cache"
            );
            drop(selected);
            let released = storage
                .value_indexes
                .acquire()
                .expect("last reader releases the dropped cache");
            drop(released);
            drop(held);
        });
    }

    #[test]
    fn key_preparation_other_row_publication_keeps_prepared_keys_valid() {
        let (storage, table) = fixture(4);
        crate::mem::guard::forbid_alloc(|| {
            pending(&storage, table, 1, 8, 2);
            let selected = storage.resident_row_state(table, 1).unwrap().unwrap();
            let prepared = storage
                .prepare_committed_row(table, 1, 8, false, selected)
                .unwrap()
                .unwrap();
            storage
                .prepare_commit_generations(8, core::iter::once((table, 1)), core::iter::empty())
                .unwrap();
            pending(&storage, table, 2, 10, 3);
            storage.commit_row(table, 2, 10, 9).unwrap();
            storage.publish_prepared_row(10, prepared).unwrap();
            assert_eq!(key_rows(&storage, table, 1), 0);
            assert_eq!(key_rows(&storage, table, 2), 1);
            assert_eq!(key_rows(&storage, table, 3), 1);
        });
    }

    #[test]
    fn key_preparation_rewritten_publication_rejects_another_storage_instance() {
        let (first, table) = fixture(4);
        let (second, other) = fixture(4);
        crate::mem::guard::forbid_alloc(|| {
            pending(&first, table, 1, 8, 2);
            pending(&second, other, 1, 8, 3);
            let selected = first.resident_row_state(table, 1).unwrap().unwrap();
            let prepared = first
                .prepare_committed_row(table, 1, 8, true, selected)
                .unwrap()
                .unwrap();
            first
                .prepare_commit_generations(8, core::iter::once((table, 1)), core::iter::empty())
                .unwrap();
            let generation = second.tables[other].generation();
            assert_eq!(
                second
                    .publish_prepared_row(9, prepared)
                    .unwrap_err()
                    .sqlstate,
                sqlstate::SERIALIZATION_FAILURE
            );
            assert_eq!(second.tables[other].generation(), generation);
            assert_eq!(key_rows(&second, other, 1), 1);
            let row = second.resident_row_state(other, 1).unwrap().unwrap();
            assert_eq!(row.committed_lsn, 7);
            assert_eq!(row.pending_last().unwrap().txid, 8);
        });
    }

    #[test]
    fn key_preparation_old_row_layout_is_rejected_before_key_decoding() {
        let (storage, table) = fixture(4);
        crate::mem::guard::forbid_alloc(|| {
            let state = storage.resident_row_state(table, 1).unwrap().unwrap();
            let selected = storage
                .visible_row_home_at(table, 1, state, 0, SNAPSHOT_ALL, 7)
                .unwrap()
                .unwrap();
            let (target, selected_definition) = storage.select_table_definition(table, 8);
            let mut definition = TableDefBuilder::from_definition(&selected_definition);
            definition.columns[0].ctype = ColType::Int8;
            let mut mapping = [None; MAX_COLUMNS];
            mapping[0] = Some(definition.columns[0].name);
            mapping[1] = Some(definition.columns[1].name);
            let change = storage
                .write_table_def(
                    target,
                    definition,
                    &mapping,
                    crate::storage::RowRewrite::Rewritten {
                        kept_values: crate::storage::ColumnSet::EMPTY,
                    },
                    crate::storage::ColumnSet::EMPTY,
                )
                .unwrap();
            let rewritten = storage
                .heap
                .append_row(&[Datum::Int8(1), Datum::Int4(11)])
                .unwrap();
            storage
                .write_pending(table, 1, 8, 1, Some(rewritten))
                .unwrap();
            assert_eq!(
                crate::storage::tests::publish_table_definition(&storage, change).unwrap(),
                Some(true)
            );
            let mut output = [0; 128];
            let error = storage
                .encode_value_binding_entry(table, 0, 1, selected, &mut output)
                .unwrap_err();
            assert_eq!(error.sqlstate, sqlstate::SERIALIZATION_FAILURE);
            assert!(error.message.as_str().contains("row layout"));
            assert_eq!(output, [0; 128]);
        });
    }

    #[test]
    fn key_preparation_retained_definition_rejects_later_index_lookup_after_rename() {
        let (storage, table) = fixture(4);
        crate::mem::guard::forbid_alloc(|| {
            let index = IndexDef {
                schema: SqlName::parse("public").unwrap(),
                name: SqlName::parse("order_index").unwrap(),
                table: SqlName::parse("key_orders").unwrap(),
                n_cols: 1,
                collations: [Collation::None; MAX_INDEX_COLS],
                ..IndexDef::EMPTY
            };
            let slot = storage.create_index(index, 0).unwrap();
            storage.commit_index_create(slot).unwrap();
            let created_at = storage.index(slot).created_at;
            let selection = ValueKeyPreparation::capture(&storage, table, 0).unwrap();
            assert!(selection.index(&storage, created_at).is_ok());
            let (target, selected_definition) = storage.select_table_definition(table, 8);
            let mut definition = TableDefBuilder::from_definition(&selected_definition);
            definition.name = SqlName::parse("renamed_orders").unwrap();
            let mut mapping = [None; MAX_COLUMNS];
            mapping[0] = Some(definition.columns[0].name);
            mapping[1] = Some(definition.columns[1].name);
            let change = storage
                .write_table_def(
                    target,
                    definition,
                    &mapping,
                    crate::storage::RowRewrite::Preserved,
                    crate::storage::ColumnSet::EMPTY,
                )
                .unwrap();
            crate::storage::tests::publish_table_definition(&storage, change).unwrap();
            assert_eq!(selection.definition().name.as_str(), "key_orders");
            assert_eq!(
                selection
                    .index(&storage, created_at)
                    .err()
                    .unwrap()
                    .sqlstate,
                sqlstate::SERIALIZATION_FAILURE
            );
        });
    }

    #[test]
    fn key_preparation_selects_the_visible_replacement_of_a_retained_index_identity() {
        let (storage, table) = fixture(4);
        crate::mem::guard::forbid_alloc(|| {
            let mut definition = IndexDef {
                schema: SqlName::parse("public").unwrap(),
                name: SqlName::parse("selected_expression").unwrap(),
                table: SqlName::parse("key_orders").unwrap(),
                n_cols: 1,
                collations: [Collation::None; MAX_INDEX_COLS],
                ..IndexDef::EMPTY
            };
            definition.expressions[0] = Some(index_expression_stackstr("amount + 1").unwrap());
            let original = storage.create_index(definition, 0).unwrap();
            storage.commit_index_create(original).unwrap();
            let mut replacement = storage.index_visible_to(original, 8).unwrap();
            let identity = replacement.created_at;
            let owner = ValueKeyPreparation::capture(&storage, table, 8).unwrap();
            let reader = ValueKeyPreparation::capture(&storage, table, 9).unwrap();
            storage
                .drop_index("public", "selected_expression", 8)
                .unwrap();
            replacement.expressions[0] = Some(index_expression_stackstr("amount + 2").unwrap());
            let new_slot = storage.create_index(replacement, 8).unwrap();
            assert_ne!(original, new_slot);
            assert_eq!(storage.index(new_slot).created_at, identity);
            assert_eq!(
                owner.index(&storage, identity).unwrap().expressions[0]
                    .unwrap()
                    .as_str(),
                "amount + 2"
            );
            assert_eq!(
                reader.index(&storage, identity).unwrap().expressions[0]
                    .unwrap()
                    .as_str(),
                "amount + 1"
            );
            storage.rollback_index_create(new_slot);
            storage.rollback_index_drop(original, 8);
            assert_eq!(
                owner.index(&storage, identity).unwrap().expressions[0]
                    .unwrap()
                    .as_str(),
                "amount + 1"
            );
        });
    }
}
