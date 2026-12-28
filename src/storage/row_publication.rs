//! Prepare row images without publication locks, then validate and publish.

use super::row_versions::RowVersionState;
use super::*;

struct PreparedPendingWrite {
    image: Option<super::row_heap::HeapRowRead>,
    target: TableDefinitionTarget,
    rowid: u64,
    expected: Option<RowState>,
    pending_identity: Option<u64>,
    committed: Option<RowHome>,
    committed_lsn: u64,
    committed_generation: Option<u64>,
    change: PendingChange,
    existed: bool,
    track_statistics: bool,
    keys: super::pending_keys::PreparedPendingKeys,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RowTableSource {
    origin: super::type_references::CatalogOrigin,
    table: usize,
    database: DatabaseOid,
    incarnation: u64,
}

impl RowTableSource {
    fn capture(
        storage: &Storage,
        table: usize,
        identity: table_definitions::TableIdentity,
    ) -> Self {
        Self {
            origin: storage.catalog_sources.origin(),
            table,
            database: identity.database,
            incarnation: identity.created_at,
        }
    }

    fn matches(
        self,
        storage: &Storage,
        table: usize,
        identity: table_definitions::TableIdentity,
    ) -> bool {
        self.origin == storage.catalog_sources.origin()
            && self.table == table
            && self.database == identity.database
            && self.incarnation == identity.created_at
            && identity.existence != CatalogDdlState::Absent
    }
}

impl TableDefinitionTarget {
    fn validate_row_write(
        &self,
        storage: &Storage,
        definition: &table_definitions::DefinitionState,
    ) -> Result<(), SqlError> {
        if !self.source.matches_lifetime(
            storage,
            definition.identity.database,
            definition.identity.created_at,
            definition.identity.existence,
        ) || !definition.identity.existence.visible_to(self.transaction)
        {
            return Err(sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "pending row belongs to a retired table incarnation"
            ));
        }
        if self.committed_revision != definition.committed_revision
            || self.pending_revision
                != storage
                    .pending_table_defs
                    .selected_revision(definition, self.transaction)
        {
            return Err(sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "table definition changed while a row write was prepared"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RowWriteStatistics {
    Tracked,
    Untracked,
}

/// How the columns a pending image changes are found.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangeFootprint {
    /// Compared with the committed image when statistics are tracked;
    /// otherwise every column.
    Compared,
    /// A table rewrite's image of the row: every column but those whose
    /// values the rewrite kept, and those the row's earlier pending version
    /// changed.
    Rewrite,
    /// A prepared transaction's final image of the row, replayed from its
    /// journal: the columns whose values its definitions' rewrites did not
    /// keep, and the kept ones whose values differ from the committed row's.
    Replayed,
}

enum PendingPublication {
    Written(PendingWriteUndo),
    Retry,
    OverlayFull(crate::mem::fixed_map::MapFull),
    HistoryFull(SqlError),
    DefinitionBusy,
    Wait(u32, &'static str),
}

/// A row identifier reserved for one insert. No durable version can have this identity.
pub(crate) struct NewRowId(u64);

impl NewRowId {
    pub(crate) fn get(&self) -> u64 {
        self.0
    }
}

pub(crate) enum WriteRowIdentity {
    New(NewRowId),
    Existing(u64),
}

impl WriteRowIdentity {
    pub(crate) fn get(&self) -> u64 {
        match self {
            Self::New(row) => row.get(),
            Self::Existing(rowid) => *rowid,
        }
    }
}

impl Storage {
    pub(crate) fn reserve_row_for_insert(&self) -> Result<NewRowId, SqlError> {
        self.next_rowid().map(NewRowId)
    }

    /// The target is selected with the definition used to prepare input values.
    #[cfg(test)]
    pub(crate) fn write_pending_image(
        &self,
        target: TableDefinitionTarget,
        rowid: u64,
        cid: u32,
        image: Option<super::row_heap::HeapRowRead>,
        statistics: RowWriteStatistics,
    ) -> Result<PendingWriteUndo, SqlError> {
        self.write_pending_image_at(
            target,
            WriteRowIdentity::Existing(rowid),
            cid,
            image,
            statistics,
        )
    }

    /// Writes against the definition the executor selected for the input values.
    pub(crate) fn write_pending_image_at(
        &self,
        target: TableDefinitionTarget,
        row: WriteRowIdentity,
        cid: u32,
        image: Option<super::row_heap::HeapRowRead>,
        statistics: RowWriteStatistics,
    ) -> Result<PendingWriteUndo, SqlError> {
        self.write_pending_image_inner(
            target,
            row,
            cid,
            image,
            matches!(statistics, RowWriteStatistics::Tracked),
            false,
            ChangeFootprint::Compared,
        )
    }

    /// Writes a table rewrite's image of the row under the rewritten
    /// definition `target` selects. Its bindings keep the row's entries for
    /// the columns whose values the rewrite kept.
    pub(crate) fn write_rewritten_image(
        &self,
        target: TableDefinitionTarget,
        rowid: u64,
        cid: u32,
        image: super::row_heap::HeapRowRead,
    ) -> Result<PendingWriteUndo, SqlError> {
        self.write_pending_image_inner(
            target,
            WriteRowIdentity::Existing(rowid),
            cid,
            Some(image),
            false,
            false,
            ChangeFootprint::Rewrite,
        )
    }

    /// Writes a prepared transaction's final image of the row, replayed from
    /// its journal. Its bindings keep the row's entries for the columns whose
    /// values the transaction kept.
    pub(crate) fn write_replayed_image(
        &self,
        target: TableDefinitionTarget,
        rowid: u64,
        cid: u32,
        image: super::row_heap::HeapRowRead,
    ) -> Result<PendingWriteUndo, SqlError> {
        self.write_pending_image_inner(
            target,
            WriteRowIdentity::Existing(rowid),
            cid,
            Some(image),
            false,
            false,
            ChangeFootprint::Replayed,
        )
    }

    /// Deletes the row an `UPDATE` or `MERGE` moves to another partition and
    /// marks the deletion as that move.
    pub(crate) fn write_pending_move_out(
        &self,
        target: TableDefinitionTarget,
        rowid: u64,
        cid: u32,
        statistics: RowWriteStatistics,
    ) -> Result<PendingWriteUndo, SqlError> {
        self.write_pending_image_inner(
            target,
            WriteRowIdentity::Existing(rowid),
            cid,
            None,
            matches!(statistics, RowWriteStatistics::Tracked),
            true,
            ChangeFootprint::Compared,
        )
    }

    /// Fixture adapter; production callers supply owned images.
    #[cfg(test)]
    pub fn write_pending(
        &self,
        table_index: usize,
        rowid: u64,
        txid: u32,
        cid: u32,
        loc: Option<RowLoc>,
    ) -> Result<PendingWriteUndo, SqlError> {
        self.write_pending_inner(table_index, rowid, txid, cid, loc, true)
    }

    /// Fixture adapter for untracked reconstruction.
    #[cfg(test)]
    pub(crate) fn write_pending_untracked(
        &self,
        table_index: usize,
        rowid: u64,
        txid: u32,
        cid: u32,
        loc: Option<RowLoc>,
    ) -> Result<PendingWriteUndo, SqlError> {
        self.write_pending_inner(table_index, rowid, txid, cid, loc, false)
    }

    #[cfg(test)]
    pub(super) fn write_pending_inner(
        &self,
        table_index: usize,
        rowid: u64,
        txid: u32,
        cid: u32,
        loc: Option<RowLoc>,
        track_statistics: bool,
    ) -> Result<PendingWriteUndo, SqlError> {
        let image = loc.map(|location| self.heap.get(location)).transpose()?;
        self.write_pending_image_inner(
            self.select_table_definition(table_index, txid).0,
            WriteRowIdentity::Existing(rowid),
            cid,
            image,
            track_statistics,
            false,
            ChangeFootprint::Compared,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn write_pending_image_inner(
        &self,
        target: TableDefinitionTarget,
        row: WriteRowIdentity,
        cid: u32,
        mut image: Option<super::row_heap::HeapRowRead>,
        track_statistics: bool,
        moved_out: bool,
        footprint: ChangeFootprint,
    ) -> Result<PendingWriteUndo, SqlError> {
        let table_index = target.table();
        if table_index >= self.tables.len() {
            return Err(sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "row definition selection belongs to another storage"
            ));
        }
        let txid = target.transaction();
        let mut reclaimed_history = false;
        loop {
            {
                let definition = self.tables[table_index].definition.read();
                target.validate_row_write(self, &definition)?;
            }
            if let Some(input) = &image {
                image = Some(self.heap.retain_for_publication(input)?);
            }
            let prepared = self.prepare_pending_write_image_for(
                target,
                &row,
                cid,
                image.as_ref(),
                track_statistics,
                moved_out,
                footprint,
            )?;
            match self.publish_pending_write(prepared)? {
                PendingPublication::Written(undo) => return Ok(undo),
                PendingPublication::Retry => continue,
                PendingPublication::OverlayFull(error) => {
                    if !self.reclaim_row_overlay_slot(table_index) {
                        return Err(self.row_capacity_exhausted(sql_err!(
                            sqlstate::PROGRAM_LIMIT_EXCEEDED,
                            "{}",
                            error
                        )));
                    }
                }
                PendingPublication::HistoryFull(error) => {
                    if reclaimed_history {
                        return Err(self.row_capacity_exhausted(error));
                    }
                    reclaimed_history = true;
                    // Bound foreground cleanup and retain its shared cursor.
                    // Retrying consumes the same owned input, not SQL effects.
                    if self.advance_history_cleanup(super::snapshot_reclamation::SLOTS_PER_BATCH)
                        != HistoryReclamation::Advanced
                    {
                        return Err(self.row_capacity_exhausted(error));
                    }
                }
                PendingPublication::DefinitionBusy => {
                    // Wait outside the snapshot registry and retain the original
                    // request identity when byte preparation needs another turn.
                    let definition = self.tables[table_index].definition.read();
                    target.validate_row_write(self, &definition)?;
                }
                PendingPublication::Wait(owner, message) => {
                    return Err(self.pending_write_wait(txid, owner, message));
                }
            }
        }
    }

    fn pending_write_wait(&self, txid: u32, owner: u32, message: &'static str) -> SqlError {
        match self.wait_for_transaction(txid, owner) {
            Err(error) => error,
            Ok(()) => sql_err!(sqlstate::INTERNAL_LOCK_WAIT, "{}", message),
        }
    }

    #[cfg(test)]
    fn prepare_pending_write(
        &self,
        table: usize,
        rowid: u64,
        txid: u32,
        cid: u32,
        loc: Option<RowLoc>,
        track_statistics: bool,
    ) -> Result<PreparedPendingWrite, SqlError> {
        let image = loc.map(|location| self.heap.get(location)).transpose()?;
        self.prepare_pending_write_image(table, rowid, txid, cid, image.as_ref(), track_statistics)
    }

    #[cfg(test)]
    fn prepare_pending_write_image(
        &self,
        table: usize,
        rowid: u64,
        txid: u32,
        cid: u32,
        image: Option<&super::row_heap::HeapRowRead>,
        track_statistics: bool,
    ) -> Result<PreparedPendingWrite, SqlError> {
        let definition = self.table_def(table, txid);
        let target = self.table_definition_target(table, txid, &definition);
        drop(definition);
        self.prepare_pending_write_image_for(
            target,
            &WriteRowIdentity::Existing(rowid),
            cid,
            image,
            track_statistics,
            false,
            ChangeFootprint::Compared,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_pending_write_image_for(
        &self,
        target: TableDefinitionTarget,
        row: &WriteRowIdentity,
        cid: u32,
        image: Option<&super::row_heap::HeapRowRead>,
        track_statistics: bool,
        moved_out: bool,
        footprint: ChangeFootprint,
    ) -> Result<PreparedPendingWrite, SqlError> {
        if moved_out && image.is_some() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a partition move's deletion cannot carry a row image"
            ));
        }
        let table = target.table();
        let rowid = row.get();
        let txid = target.transaction();
        // Copy the decoding schema under the same owner as its version. Cold
        // reads and comparisons retain no live catalog or row-map owner.
        let loc = image.map(super::row_heap::HeapRowRead::location);
        let mut schema = [ColType::Bool; MAX_COLUMNS];
        let columns = {
            let definition = self.table_def(table, txid);
            target.validate_row_write(self, &definition.state)?;
            if let Some(owner) = definition.locked_by_other(txid) {
                drop(definition);
                return Err(self.pending_write_wait(
                    txid,
                    owner,
                    "statement is waiting for a concurrent table definition change",
                ));
            }
            definition.schema(&mut schema)
        };
        let rewrite = match footprint {
            ChangeFootprint::Rewrite => Some(self.pending_rewrite(target)?),
            ChangeFootprint::Compared | ChangeFootprint::Replayed => None,
        };
        let rewritten =
            rewrite
                .as_ref()
                .map(|(kept_values, _)| super::pending_keys::RewrittenKeys {
                    rowid,
                    kept_values: *kept_values,
                });
        let keys = self.prepare_pending_keys(table, txid, image, &schema[..columns], rewritten)?;
        let resident = self.resident_row_state(table, rowid)?;
        if let Some(owner) = resident
            .as_ref()
            .and_then(|state| state.locked_by_other(txid))
        {
            drop(resident);
            return Err(self.pending_write_wait(
                txid,
                owner,
                "statement is waiting for a concurrent row update",
            ));
        }
        let (expected, pending_identity, existed) = match resident.as_ref() {
            Some(state) => (
                Some(**state),
                state.pending_head_identity(),
                state
                    .visible_at(txid, SNAPSHOT_ALL, u64::MAX)
                    .flatten()
                    .is_some(),
            ),
            None => (None, None, false),
        };
        // No chain/map guard survives into a cold point read or comparison.
        let spilled = if expected.is_none() && matches!(row, WriteRowIdentity::Existing(_)) {
            self.spill_row_state_at(table, rowid, u64::MAX)?
        } else {
            None
        };
        let committed_state =
            expected.or_else(|| spilled.as_ref().map(|source| source.metadata().0));
        let (committed, committed_lsn, committed_generation) = match committed_state {
            Some(state) => (
                state.committed,
                state.committed_lsn,
                state.committed_generation,
            ),
            None => (None, 0, None),
        };
        let changes_existence = committed.is_some() != image.is_some();
        let changed_columns = if let Some((kept_values, transition)) = &rewrite {
            let prior = resident
                .as_ref()
                .and_then(|state| state.pending_last())
                .filter(|pending| pending.txid == txid);
            rewrite_change_footprint(columns, *kept_values, transition, prior)
        } else if footprint == ChangeFootprint::Replayed
            && committed.is_some()
            && let Some(input) = image
        {
            let committed_image = match resident {
                Some(state) => self.committed_row_home(table, rowid, state)?,
                None => match spilled {
                    Some(source) => source.visible_at(u64::MAX)?.map(VisibleRowHome::spilled),
                    None => None,
                },
            }
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "replayed update has no retained row source"
                )
            })?;
            self.replayed_change_footprint(
                target,
                rowid,
                committed_image,
                input,
                &schema[..columns],
            )?
        } else if track_statistics
            && target.pending_revision == 0
            && committed.is_some()
            && let Some(input) = image
        {
            let committed_image = match resident {
                Some(state) => self.committed_row_home(table, rowid, state)?,
                None => match spilled {
                    Some(source) => source.visible_at(u64::MAX)?.map(VisibleRowHome::spilled),
                    None => None,
                },
            }
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "committed update has no retained row source"
                )
            })?;
            self.pending_change_footprint(table, rowid, committed_image, input, &schema[..columns])?
        } else if track_statistics
            && committed.is_some()
            && let Some(input) = image
            && let Some(prior) = resident
                .as_ref()
                .and_then(|state| state.pending_last())
                .filter(|prior| prior.txid == txid)
            && let Some(prior_location) = prior.loc
        {
            // Under this transaction's own definition the committed image
            // has another layout; this row's earlier pending image has the
            // current one and holds every change before this write.
            let prior_image = self.heap.get(prior_location)?;
            prior.changed_columns.union(super::image_change_footprint(
                &prior_image,
                input,
                &schema[..columns],
            )?)
        } else {
            ColumnSet::all(columns)
        };
        Ok(PreparedPendingWrite {
            image: image.cloned(),
            target,
            rowid,
            expected,
            pending_identity,
            committed,
            committed_lsn,
            committed_generation,
            change: PendingChange {
                txid,
                cid,
                loc,
                changed_columns,
                changes_existence,
                moved_out,
            },
            existed: existed || (expected.is_none() && committed.is_some()),
            track_statistics,
            keys,
        })
    }

    /// The columns whose values the rewrite `target` selects kept, and its
    /// transition from the preceding definition's ordinals.
    fn pending_rewrite(
        &self,
        target: TableDefinitionTarget,
    ) -> Result<(ColumnSet, crate::mem::lease_pool::SharedSlice<u16>), SqlError> {
        let state = self.tables[target.table()].definition.read();
        let pending = self
            .pending_table_defs
            .latest_locked(&state)
            .filter(|version| {
                version.txid == target.transaction() && version.revision == target.pending_revision
            })
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::SERIALIZATION_FAILURE,
                    "a rewritten row's table definition is no longer pending"
                )
            })?;
        let RowRewrite::Rewritten { kept_values } = pending.row_rewrite else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a rewritten row's table definition rewrote no rows"
            ));
        };
        Ok((kept_values, pending.transition.clone()))
    }

    fn publish_pending_write(
        &self,
        prepared: PreparedPendingWrite,
    ) -> Result<PendingPublication, SqlError> {
        let PreparedPendingWrite {
            image,
            target,
            rowid,
            expected,
            pending_identity,
            committed,
            committed_lsn,
            committed_generation,
            change,
            existed,
            track_statistics,
            keys,
        } = prepared;
        let table = target.table();
        if table >= self.tables.len() {
            return Err(sql_err!(
                sqlstate::SERIALIZATION_FAILURE,
                "row definition selection belongs to another storage"
            ));
        }
        let owners = super::row_ownership::acquire(|| {
            let snapshots =
                super::row_ownership::try_mutex(&self.snapshots, "snapshot state lock poisoned")?;
            let definition = match self.tables[table].definition.try_read() {
                Ok(definition) => definition,
                Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    panic!("table definition lock poisoned")
                }
            };
            let publication = super::row_ownership::try_write(
                &self.tables[table].publication,
                "table publication lock poisoned",
            )?;
            let versions = self.row_versions.try_write_for_batch()?;
            let rows = self.tables[table].rows.try_write_for_batch()?;
            Ok(Some((snapshots, definition, publication, versions, rows)))
        });
        let Some((snapshots, definition, publication, mut versions, mut rows)) = owners else {
            return Ok(PendingPublication::DefinitionBusy);
        };
        target.validate_row_write(self, &definition)?;
        if let Some(owner) = definition
            .identity
            .existence
            .pending_txid()
            .or_else(|| definition.pending.map(|head| head.transaction))
            .filter(|&owner| owner != change.txid)
        {
            return Ok(PendingPublication::Wait(
                owner,
                "statement is waiting for a concurrent table definition change",
            ));
        }
        // Retention selection and history pruning share registry ownership.
        // A newly registered reader cannot appear between those operations.
        let oldest = snapshots.oldest();
        // Never perform byte or object reads while owning publication guards;
        // statistics failure is undone before releasing the selected version.
        // The owned bytes remain pinned until publication releases its owners.
        // Never put an old allocation's location into the current row maps.
        if image
            .as_ref()
            .is_some_and(|image| !self.heap.accepts_publication(image))
        {
            return Ok(PendingPublication::Retry);
        }
        if keys.stale(&versions) {
            return Ok(PendingPublication::Retry);
        }
        let current = rows.get(&rowid).copied();
        if let Some(owner) = current.and_then(|state| {
            pending_last(&versions.pending_row_versions, state.pending)
                .filter(|head| head.txid != change.txid)
                .map(|head| head.txid)
        }) {
            return Ok(PendingPublication::Wait(
                owner,
                "statement is waiting for a concurrent row update",
            ));
        }
        let current_identity = current
            .and_then(|state| state.pending.tail)
            .map(|slot| versions.pending_row_versions[slot].identity);
        if current.map(|state| publication.row_layout.visible_state(state)) != expected
            || current_identity != pending_identity
        {
            return Ok(PendingPublication::Retry);
        }
        let mut entry = match rows.prepare_entry(rowid) {
            Ok(entry) => entry,
            Err(error) => return Ok(PendingPublication::OverlayFull(error)),
        };
        let mut state = current.unwrap_or(RowState {
            committed,
            committed_lsn,
            committed_generation,
            checkpoint_change_lsn: 0,
            history: CommittedHistory::empty(),
            pending: PendingVersions::empty(),
            committed_moved_out: false,
        });
        if publication.row_layout.obsolete(&state) {
            prune_committed_history(&mut versions.committed_row_versions, &mut state, None);
            state.committed = None;
        }
        prune_committed_history(&mut versions.committed_row_versions, &mut state, oldest);
        // Pruning releases slots, so publish its chain handles even if a later
        // capacity check fails. Readers can never traverse a released chain.
        if current.is_some() {
            entry.replace_existing_state(state);
        }
        if oldest.is_some()
            && state.pending.is_none()
            && state.has_committed_version()
            && state.history.len() == self.max_row_versions_per_row
        {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "active snapshot history for row {} reached max_row_versions_per_row ({})",
                rowid,
                self.max_row_versions_per_row
            ));
        }
        keys.admit(&versions)?;
        let identity = push_pending_version(
            &mut versions.pending_row_versions,
            &mut state.pending,
            self.max_row_versions_per_row,
            change,
        )?;
        keys.publish(
            &mut versions,
            state.pending.tail.expect("pushed pending version"),
            rowid,
        );
        if self.transaction_mode == crate::config::TransactionMode::Mvcc
            && state.pending.len() == 1
            && state.has_committed_version()
        {
            match reserve_history_slot(&mut versions.committed_row_versions) {
                Ok(reservation) => {
                    state.pending.history_reservation =
                        super::row_versions::PendingHistory::Reserved(reservation)
                }
                Err(error) => {
                    pop_pending_version(&mut versions, &mut state.pending);
                    return Ok(PendingPublication::HistoryFull(error));
                }
            }
        }
        let undo = PendingWriteUndo {
            source: RowTableSource::capture(self, table, definition.identity),
            identity,
        };
        entry.publish(state);
        if track_statistics
            && let Err(error) =
                self.record_relation_write(change.txid, table, existed, change.loc.is_some())
        {
            Self::restore_pending_locked(&mut versions, &mut rows, table, rowid, change.txid, undo);
            return Err(error);
        }
        Ok(PendingPublication::Written(undo))
    }

    /// Undo checks and removes one exact head under the same publication locks.
    pub fn restore_pending(&self, table: usize, rowid: u64, txid: u32, undo: PendingWriteUndo) {
        if undo.source.table != table || undo.source.origin != self.catalog_sources.origin() {
            return;
        }
        let restored = {
            let (definition, mut versions, mut rows) = super::row_ownership::acquire(|| {
                Ok((
                    self.tables[table].definition.try_read_for_batch()?,
                    self.row_versions.try_write_for_batch()?,
                    self.tables[table].rows.try_write_for_batch()?,
                ))
            });
            undo.source.matches(self, table, definition.identity)
                && Self::restore_pending_locked(&mut versions, &mut rows, table, rowid, txid, undo)
        };
        if restored {
            // A key check can wait for this image even while the transaction
            // still owns the row lock after a statement or savepoint rewind.
            self.wake_transaction_waiters(txid);
        }
    }

    fn restore_pending_locked(
        versions: &mut RowVersionState,
        rows: &mut RowEntries,
        table: usize,
        rowid: u64,
        txid: u32,
        undo: PendingWriteUndo,
    ) -> bool {
        let Some(state) = rows.get_mut(&rowid) else {
            return false;
        };
        let Some(slot) = state.pending.tail else {
            return false;
        };
        let head = &versions.pending_row_versions[slot];
        if head.identity != undo.identity || head.change.txid != txid {
            return false;
        }
        pop_pending_version(versions, &mut state.pending);
        // The older image is the row's newest again; a key registered after
        // it was published has no entry for it yet.
        if let Some(slot) = state.pending.tail
            && versions.pending_row_versions[slot].change.loc.is_some()
        {
            let head = versions.pending_row_versions[slot].keys;
            versions.pending_keys.expose(table, head);
        }
        // A committed deletion still shadows older immutable SST images.
        if (!state.has_committed_version() && state.history.is_empty() && state.pending.is_none())
            || Self::redundant_spilled_row_state(state)
        {
            rows.remove(&rowid);
        }
        true
    }

    #[cfg(test)]
    pub(super) fn evict_redundant_rows(rows: &mut RowEntries) {
        rows.retain(|_, state| !Self::redundant_spilled_row_state(state));
    }
}

impl Storage {
    /// The columns of `pending`, a transaction's replayed image of a row
    /// under the definition `target` selects, that differ from the row's
    /// `committed` image: every column whose values a rewrite among the
    /// transaction's definitions did not keep, and each kept one whose value
    /// differs from the committed column it holds.
    fn replayed_change_footprint(
        &self,
        target: TableDefinitionTarget,
        rowid: u64,
        committed: VisibleRowHome,
        pending: &super::row_heap::HeapRowRead,
        schema: &[ColType],
    ) -> Result<ColumnSet, SqlError> {
        let table = target.table();
        let mut committed_schema = [ColType::Bool; MAX_COLUMNS];
        let (committed_columns, sources) = {
            let state = self.tables[table].definition.read();
            let committed_columns = state.committed().schema(&mut committed_schema);
            (
                committed_columns,
                self.pending_table_defs.kept_value_sources(
                    &state,
                    target.transaction(),
                    schema.len(),
                )?,
            )
        };
        let mut pending_payloads = [&[][..]; MAX_COLUMNS];
        let mut pending_nulls = [false; MAX_COLUMNS];
        rowenc::encoded_columns(pending, schema, &mut pending_payloads, &mut pending_nulls)?;
        self.with_row_bytes(table, rowid, committed, |committed| {
            let mut committed_payloads = [&[][..]; MAX_COLUMNS];
            let mut committed_nulls = [false; MAX_COLUMNS];
            rowenc::encoded_columns(
                committed,
                &committed_schema[..committed_columns],
                &mut committed_payloads,
                &mut committed_nulls,
            )?;
            let mut changed = ColumnSet::EMPTY;
            for column in 0..schema.len() {
                let source = usize::from(sources[column]);
                if sources[column] == u16::MAX
                    || source >= committed_columns
                    || committed_nulls[source] != pending_nulls[column]
                    || committed_payloads[source] != pending_payloads[column]
                {
                    changed.insert(column);
                }
            }
            Ok(changed)
        })
    }
}

/// The columns of a rewritten definition's `columns` a table rewrite's image
/// changes relative to the committed row: those whose values the rewrite did
/// not keep, and those `prior`, the row's pending version under the
/// preceding definition, changed, renumbered by `transition`.
fn rewrite_change_footprint(
    columns: usize,
    kept_values: ColumnSet,
    transition: &[u16],
    prior: Option<PendingChange>,
) -> ColumnSet {
    let mut changed = ColumnSet::all(columns).difference(kept_values);
    for column in prior
        .map_or(ColumnSet::EMPTY, |prior| prior.changed_columns)
        .iter()
    {
        if let Some(&renumbered) = transition.get(column)
            && renumbered != u16::MAX
        {
            changed.insert(usize::from(renumbered));
        }
    }
    changed
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::super::tests::{make_def, test_budget, test_config};
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    fn fixture(config: &Config) -> (Storage, usize) {
        let mut budget = test_budget(config);
        let storage = Storage::new(config, &mut budget, 0).unwrap();
        let table = storage
            .create_table(make_def("publication", &[("id", ColType::Int4, false)]))
            .unwrap();
        (storage, table)
    }

    #[test]
    fn pending_row_rewind_wakes_waiters_while_the_writer_keeps_its_lock() {
        use crate::sql::ast::{LockStrength, LockWait};
        use crate::sql::lock::LockDecision;

        let mut config = test_config();
        config.max_connections = 3;
        let (storage, table) = fixture(&config);
        crate::mem::guard::forbid_alloc(|| {
            crate::sql::set_execution_connection_id(11);
            let writer = storage.start_transaction_identity().unwrap();
            crate::sql::set_execution_connection_id(22);
            let reader = storage.start_transaction_identity().unwrap();
            crate::sql::set_execution_connection_id(33);
            let unrelated = storage.start_transaction_identity().unwrap();
            crate::sql::set_execution_connection_id(22);
            let image = storage.heap.append_row_image(&[Datum::Int4(1)]).unwrap();
            let undo = storage
                .write_pending_image(
                    storage.select_table_definition(table, writer).0,
                    1,
                    1,
                    Some(image),
                    RowWriteStatistics::Tracked,
                )
                .unwrap();
            assert_eq!(
                storage
                    .acquire_row_lock(table, 1, writer, LockStrength::Update, LockWait::Wait)
                    .unwrap(),
                LockDecision::Acquired
            );
            let observed_at = storage.lock_generation();
            storage.wake_transaction_waiters(unrelated);
            storage.finish_transaction_identity(unrelated, false);
            crate::sql::lock::begin_step(observed_at);
            storage.wait_for_transaction(reader, writer).unwrap();
            crate::sql::lock::end_step();
            assert!(!storage.lock_wait_ready(22));
            storage.restore_pending(table, 1, writer, undo);
            assert!(storage.lock_wait_ready(22));
            crate::sql::lock::begin_step(observed_at);
            storage.wait_for_transaction(reader, writer).unwrap();
            crate::sql::lock::end_step();
            assert!(
                storage.lock_wait_ready(22),
                "the observed row image was removed"
            );
            assert_eq!(
                storage
                    .acquire_row_lock(table, 1, reader, LockStrength::Update, LockWait::Wait)
                    .unwrap(),
                LockDecision::Waiting
            );
            storage.restore_pending(table, 1, writer, undo);
            assert!(!storage.lock_wait_ready(22));
            storage.release_row_locks(writer);
            assert!(storage.lock_wait_ready(22));
            storage.finish_transaction_identity(writer, false);
            crate::sql::lock::begin_step(storage.lock_generation());
            storage.wait_for_transaction(reader, writer).unwrap();
            crate::sql::lock::end_step();
            assert!(
                storage.lock_wait_ready(22),
                "a retired transaction cannot block"
            );
            storage.finish_transaction_identity(reader, false);
            crate::sql::set_execution_connection_id(0);
        });
    }

    fn relocation_scratch() -> FixedVec<HeapRelocationEntry> {
        FixedVec::new(&mut Budget::new(4096), "publication relocation test", 16).unwrap()
    }

    fn rename_definition(
        storage: &Storage,
        table: usize,
        txid: u32,
        name: &str,
    ) -> TableDefinitionChange {
        let (target, selected_definition) = storage.select_table_definition(table, txid);
        let mut definition = TableDefBuilder::from_definition(&selected_definition);
        definition.columns[0].name = SqlName::parse(name).unwrap();
        let mut mapping = [None; MAX_COLUMNS];
        for (column, mapped) in mapping.iter_mut().enumerate().take(definition.n_columns) {
            *mapped = Some(definition.columns[column].name);
        }
        storage
            .write_table_def(
                target,
                definition,
                &mapping,
                crate::storage::RowRewrite::Preserved,
                crate::storage::ColumnSet::EMPTY,
            )
            .unwrap()
    }

    #[test]
    fn statement_row_source_rejects_a_definition_changed_before_input_preparation() {
        let (storage, table) = fixture(&test_config());
        let definitions = storage.table_definition_images();
        crate::mem::guard::forbid_alloc(|| {
            let (target, original) = definitions.selection(&storage, table, 7).unwrap();
            let change = rename_definition(&storage, table, 7, "changed_before_encoding");
            assert_eq!(original.columns()[0].name.as_str(), "id");
            let input = storage.heap.append_row_image(&[Datum::Int4(41)]).unwrap();
            assert_eq!(
                storage
                    .write_pending_image(target, 1, 1, Some(input), RowWriteStatistics::Tracked)
                    .unwrap_err()
                    .sqlstate,
                sqlstate::SERIALIZATION_FAILURE
            );
            assert!(storage.tables[table].rows.is_empty());
            assert!(
                storage
                    .cumulative_statistics()
                    .relation_transactions
                    .is_empty()
            );
            storage.rollback_table_def(change);
            let input = storage.heap.append_row_image(&[Datum::Int4(42)]).unwrap();
            let undo = storage
                .write_pending_image(target, 1, 1, Some(input), RowWriteStatistics::Tracked)
                .unwrap();
            storage.restore_pending(table, 1, 7, undo);
        });
    }

    #[test]
    fn statement_row_source_transaction_ownership_and_full_undo_log_preserve_the_first_write() {
        let mut config = test_config();
        config.txn_rows = 1;
        let (storage, table) = fixture(&config);
        let mut budget = Budget::new(crate::sql::txn::TxnState::budget_bytes_with_config(&config));
        let mut transaction =
            crate::sql::txn::TxnState::new_with_config(&mut budget, &config).unwrap();
        assert_eq!(budget.remaining(), 0);
        transaction.txid = 8;
        crate::mem::guard::forbid_alloc(|| {
            let target = storage.select_table_definition(table, 7).0;
            let input = storage.heap.append_row_image(&[Datum::Int4(1)]).unwrap();
            assert_eq!(
                transaction
                    .write_row(
                        &storage,
                        target,
                        1,
                        4,
                        Some(input),
                        RowWriteStatistics::Tracked
                    )
                    .unwrap_err()
                    .sqlstate,
                sqlstate::SERIALIZATION_FAILURE
            );
            assert!(storage.tables[table].rows.is_empty());
            assert!(transaction.touched().is_empty());
            transaction.txid = 7;
            let input = storage.heap.append_row_image(&[Datum::Int4(2)]).unwrap();
            let first = transaction
                .write_row(
                    &storage,
                    target,
                    1,
                    4,
                    Some(input),
                    RowWriteStatistics::Tracked,
                )
                .unwrap();
            assert_eq!(transaction.touched().len(), 1);
            let input = storage.heap.append_row_image(&[Datum::Int4(3)]).unwrap();
            assert_eq!(
                transaction
                    .write_row(
                        &storage,
                        target,
                        1,
                        9,
                        Some(input),
                        RowWriteStatistics::Tracked
                    )
                    .unwrap_err()
                    .sqlstate,
                sqlstate::PROGRAM_LIMIT_EXCEEDED
            );
            assert_eq!(transaction.touched().len(), 1);
            let row = storage.resident_row_state(table, 1).unwrap().unwrap();
            assert_eq!(row.pending.len(), 1);
            assert_eq!(row.pending_head_identity(), Some(first.identity));
            assert_eq!(row.pending_last().unwrap().cid, 4);
            drop(row);
            storage.restore_pending(table, 1, 7, first);
            assert!(storage.tables[table].rows.is_empty());
        });
    }

    #[test]
    fn statement_row_source_rewrite_uses_the_target_returned_by_definition_installation() {
        let config = test_config();
        let (storage, table) = fixture(&config);
        let mut budget = Budget::new(crate::sql::txn::TxnState::budget_bytes_with_config(&config));
        let mut transaction =
            crate::sql::txn::TxnState::new_with_config(&mut budget, &config).unwrap();
        transaction.txid = 7;
        crate::mem::guard::forbid_alloc(|| {
            let original = storage.select_table_definition(table, 7).0;
            let expanded = make_def(
                "publication",
                &[
                    ("id", ColType::Int4, false),
                    ("amount", ColType::Int8, false),
                ],
            );
            let mut mapping = [None; MAX_COLUMNS];
            mapping[0] = Some(expanded.columns[0].name);
            let installed = transaction
                .write_table_definition(
                    &storage,
                    original,
                    expanded,
                    &mapping,
                    crate::storage::RowRewrite::Rewritten {
                        kept_values: crate::storage::ColumnSet::EMPTY,
                    },
                    crate::storage::ColumnSet::EMPTY,
                )
                .unwrap();
            let input = storage
                .heap
                .append_row_image(&[Datum::Int4(1), Datum::Int8(12)])
                .unwrap();
            assert_eq!(
                transaction
                    .write_row(
                        &storage,
                        original,
                        1,
                        2,
                        Some(input),
                        RowWriteStatistics::Untracked
                    )
                    .unwrap_err()
                    .sqlstate,
                sqlstate::SERIALIZATION_FAILURE
            );
            let input = storage
                .heap
                .append_row_image(&[Datum::Int4(1), Datum::Int8(12)])
                .unwrap();
            let undo = transaction
                .write_row(
                    &storage,
                    installed,
                    1,
                    2,
                    Some(input),
                    RowWriteStatistics::Untracked,
                )
                .unwrap();
            assert_eq!(transaction.touched().len(), 1);
            assert!(
                storage
                    .cumulative_statistics()
                    .relation_transactions
                    .is_empty()
            );
            let crate::sql::txn::DdlUndo::TableAltered(change) = transaction.ddl()[0] else {
                panic!("installed definition has an owned undo")
            };
            storage.rollback_table_def(change);
            storage.restore_pending(table, 1, 7, undo);
            assert!(storage.tables[table].rows.is_empty());
        });
    }

    #[test]
    fn statement_row_source_rejects_foreign_storage_before_indexing_its_table_slot() {
        let mut config = test_config();
        config.max_tables = 3;
        let (first, _) = fixture(&config);
        first
            .create_table(make_def("second_source", &[("id", ColType::Int4, false)]))
            .unwrap();
        let table = first
            .create_table(make_def("third_source", &[("id", ColType::Int4, false)]))
            .unwrap();
        config.max_tables = 1;
        let (second, _) = fixture(&config);
        assert!(table >= second.tables.len());
        crate::mem::guard::forbid_alloc(|| {
            let target = first.select_table_definition(table, 7).0;
            let input = second.heap.append_row_image(&[Datum::Int4(1)]).unwrap();
            assert_eq!(
                second
                    .write_pending_image(target, 1, 1, Some(input), RowWriteStatistics::Tracked)
                    .unwrap_err()
                    .sqlstate,
                sqlstate::SERIALIZATION_FAILURE
            );
            assert!(second.tables.iter().all(|table| table.rows.is_empty()));
        });
    }

    #[test]
    fn row_definition_admission_rejects_committed_and_private_changes_before_mutation() {
        for committed in [false, true] {
            for tracked in [false, true] {
                for deletion in [false, true] {
                    let (storage, table) = fixture(&test_config());
                    let input = storage.heap.append_row_image(&[Datum::Int4(1)]).unwrap();
                    crate::mem::guard::forbid_alloc(|| {
                        let prepared = storage
                            .prepare_pending_write_image(
                                table,
                                1,
                                7,
                                1,
                                (!deletion).then_some(&input),
                                tracked,
                            )
                            .unwrap();
                        let change = rename_definition(&storage, table, 7, "renamed");
                        if committed {
                            assert_eq!(
                                crate::storage::tests::publish_table_definition(&storage, change)
                                    .unwrap(),
                                Some(false)
                            );
                        }
                        let error = storage.publish_pending_write(prepared).err().unwrap();
                        assert_eq!(error.sqlstate, sqlstate::SERIALIZATION_FAILURE);
                        assert!(storage.tables[table].rows.is_empty());
                        assert!(
                            storage
                                .cumulative_statistics()
                                .relation_transactions
                                .is_empty()
                        );
                        let versions = storage.row_versions.read();
                        for slot in 0..versions.pending_row_versions.len() {
                            assert!(!versions.pending_row_versions[slot].used);
                        }
                        drop(versions);
                        if !committed {
                            storage.rollback_table_def(change);
                        }
                    });
                }
            }
        }
    }

    #[test]
    fn row_definition_admission_retry_keeps_the_original_schema_after_relocation_and_wait() {
        let (storage, table) = fixture(&test_config());
        let input = storage.heap.append_row_image(&[Datum::Int4(1)]).unwrap();
        let mut scratch = relocation_scratch();
        crate::mem::guard::forbid_alloc(|| {
            let prepared = storage
                .prepare_pending_write_image(table, 1, 7, 1, Some(&input), true)
                .unwrap();
            let target = prepared.target;
            let definition = storage.tables[table].definition.write();
            assert!(matches!(
                storage.publish_pending_write(prepared).unwrap(),
                PendingPublication::DefinitionBusy
            ));
            drop(definition);
            storage.compact_heap(&mut scratch).unwrap();
            let change = rename_definition(&storage, table, 7, "after_wait");
            let error = storage
                .prepare_pending_write_image_for(
                    target,
                    &WriteRowIdentity::Existing(1),
                    1,
                    Some(&input),
                    true,
                    false,
                    ChangeFootprint::Compared,
                )
                .err()
                .unwrap();
            assert_eq!(error.sqlstate, sqlstate::SERIALIZATION_FAILURE);
            assert!(storage.tables[table].rows.is_empty());
            storage.rollback_table_def(change);
            let prepared = storage
                .prepare_pending_write_image_for(
                    target,
                    &WriteRowIdentity::Existing(1),
                    1,
                    Some(&input),
                    true,
                    false,
                    ChangeFootprint::Compared,
                )
                .unwrap();
            assert!(matches!(
                storage.publish_pending_write(prepared).unwrap(),
                PendingPublication::Retry
            ));
            let image = storage.heap.retain_for_publication(&input).unwrap();
            let prepared = storage
                .prepare_pending_write_image_for(
                    target,
                    &WriteRowIdentity::Existing(1),
                    1,
                    Some(&image),
                    true,
                    false,
                    ChangeFootprint::Compared,
                )
                .unwrap();
            let PendingPublication::Written(undo) =
                storage.publish_pending_write(prepared).unwrap()
            else {
                panic!("restoring the original definition permits its original request");
            };
            storage.restore_pending(table, 1, 7, undo);
        });
    }

    #[test]
    fn row_definition_admission_does_not_adopt_a_recreated_private_revision() {
        let (storage, table) = fixture(&test_config());
        let input = storage.heap.append_row_image(&[Datum::Int4(1)]).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let first = rename_definition(&storage, table, 7, "same_name");
            let prepared = storage
                .prepare_pending_write_image(table, 1, 7, 1, Some(&input), true)
                .unwrap();
            storage.rollback_table_def(first);
            let second = rename_definition(&storage, table, 7, "same_name");
            assert_ne!(first.revision, second.revision);
            assert_eq!(
                storage
                    .publish_pending_write(prepared)
                    .err()
                    .unwrap()
                    .sqlstate,
                sqlstate::SERIALIZATION_FAILURE
            );
            assert!(storage.tables[table].rows.is_empty());
            storage.rollback_table_def(second);
        });
    }

    #[test]
    fn row_definition_admission_uses_private_column_count_and_allows_unrelated_edits() {
        let (storage, table) = fixture(&test_config());
        let other = storage
            .create_table(make_def(
                "other_definition",
                &[("id", ColType::Int4, false)],
            ))
            .unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let (target, _) = storage.select_table_definition(table, 7);
            let expanded = make_def(
                "publication",
                &[
                    ("id", ColType::Int4, false),
                    ("added", ColType::Int8, false),
                ],
            );
            let mut mapping = [None; MAX_COLUMNS];
            mapping[0] = Some(expanded.columns[0].name);
            let change = storage
                .write_table_def(
                    target,
                    expanded,
                    &mapping,
                    crate::storage::RowRewrite::Rewritten {
                        kept_values: crate::storage::ColumnSet::EMPTY,
                    },
                    crate::storage::ColumnSet::EMPTY,
                )
                .unwrap();
            let input = storage
                .heap
                .append_row_image(&[Datum::Int4(1), Datum::Int8(9)])
                .unwrap();
            let prepared = storage
                .prepare_pending_write_image(table, 1, 7, 1, Some(&input), true)
                .unwrap();
            assert!(
                prepared
                    .change
                    .changed_columns
                    .intersects(ColumnSet::all(2))
            );
            assert_ne!(prepared.change.changed_columns, ColumnSet::all(1));
            let other_change = rename_definition(&storage, other, 8, "unrelated");
            let PendingPublication::Written(undo) =
                storage.publish_pending_write(prepared).unwrap()
            else {
                panic!("unrelated definitions must not invalidate the selected table");
            };
            storage.rollback_table_def(other_change);
            storage.rollback_table_def(change);
            storage.restore_pending(table, 1, 7, undo);
            assert!(storage.tables[table].rows.is_empty());
        });
    }

    #[test]
    fn row_undo_source_rejects_foreign_storage_even_when_pending_counters_match() {
        let (first, table) = fixture(&test_config());
        let (second, other) = fixture(&test_config());
        assert_eq!(table, other);
        crate::mem::guard::forbid_alloc(|| {
            let a = first.heap.append_row_image(&[Datum::Int4(1)]).unwrap();
            let b = second.heap.append_row_image(&[Datum::Int4(2)]).unwrap();
            let undo_a = first
                .write_pending_image(
                    first.select_table_definition(table, 7).0,
                    1,
                    1,
                    Some(a),
                    crate::storage::RowWriteStatistics::Tracked,
                )
                .unwrap();
            let undo_b = second
                .write_pending_image(
                    second.select_table_definition(other, 7).0,
                    1,
                    1,
                    Some(b),
                    crate::storage::RowWriteStatistics::Tracked,
                )
                .unwrap();
            assert_eq!(undo_a.identity, undo_b.identity);
            second.restore_pending(other, 1, 7, undo_a);
            first.restore_pending(table, 1, 7, undo_b);
            assert_eq!(
                first
                    .resident_row_state(table, 1)
                    .unwrap()
                    .unwrap()
                    .pending
                    .len(),
                1
            );
            assert_eq!(
                second
                    .resident_row_state(other, 1)
                    .unwrap()
                    .unwrap()
                    .pending
                    .len(),
                1
            );
            first.restore_pending(table, 1, 7, undo_a);
            second.restore_pending(other, 1, 7, undo_b);
            assert!(first.tables[table].rows.is_empty());
            assert!(second.tables[other].rows.is_empty());
        });
    }

    #[test]
    fn row_definition_admission_rejects_preparation_from_another_storage_owner() {
        let (first, table) = fixture(&test_config());
        let (second, other) = fixture(&test_config());
        assert_eq!(table, other);
        crate::mem::guard::forbid_alloc(|| {
            let a = first.heap.append_row_image(&[Datum::Int4(1)]).unwrap();
            let b = second.heap.append_row_image(&[Datum::Int4(2)]).unwrap();
            let prepared = first
                .prepare_pending_write_image(table, 1, 7, 1, Some(&a), true)
                .unwrap();
            let undo = second
                .write_pending_image(
                    second.select_table_definition(other, 8).0,
                    2,
                    1,
                    Some(b),
                    crate::storage::RowWriteStatistics::Tracked,
                )
                .unwrap();
            assert_eq!(
                second
                    .publish_pending_write(prepared)
                    .err()
                    .unwrap()
                    .sqlstate,
                sqlstate::SERIALIZATION_FAILURE
            );
            assert!(second.resident_row_state(other, 1).unwrap().is_none());
            assert_eq!(
                second
                    .resident_row_state(other, 2)
                    .unwrap()
                    .unwrap()
                    .pending
                    .len(),
                1
            );
            second.restore_pending(other, 2, 8, undo);
        });
    }

    #[test]
    fn row_undo_source_wait_releases_owners_and_preserves_unrelated_progress() {
        let (storage, table) = fixture(&test_config());
        let other = storage
            .create_table(make_def("undo_progress", &[("id", ColType::Int4, false)]))
            .unwrap();
        let image = storage.heap.append_row_image(&[Datum::Int4(1)]).unwrap();
        let undo = storage
            .write_pending_image(
                storage.select_table_definition(table, 7).0,
                1,
                1,
                Some(image),
                crate::storage::RowWriteStatistics::Tracked,
            )
            .unwrap();
        let held = storage.tables[table].definition.write();
        let started = AtomicBool::new(false);
        let finished = AtomicBool::new(false);
        let progressed = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                started.store(true, Ordering::Release);
                crate::mem::guard::forbid_alloc(|| storage.restore_pending(table, 1, 7, undo));
                finished.store(true, Ordering::Release);
            });
            let deadline = crate::test_wait::deadline();
            while !started.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let started_in_time = started.load(Ordering::Acquire);
            let completed_before_release = finished.load(Ordering::Acquire);
            scope.spawn(|| {
                crate::mem::guard::forbid_alloc(|| {
                    let image = storage.heap.append_row_image(&[Datum::Int4(2)]).unwrap();
                    let undo = storage
                        .write_pending_image(
                            storage.select_table_definition(other, 8).0,
                            1,
                            1,
                            Some(image),
                            crate::storage::RowWriteStatistics::Tracked,
                        )
                        .unwrap();
                    storage.restore_pending(other, 1, 8, undo);
                    assert!(storage.tables[other].rows.is_empty());
                });
                progressed.store(true, Ordering::Release);
            });
            let deadline = crate::test_wait::deadline();
            while !progressed.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let progress = progressed.load(Ordering::Acquire);
            drop(held);
            assert!(started_in_time);
            assert!(
                !completed_before_release,
                "undo bypassed the original definition owner"
            );
            assert!(progress);
        });
        assert!(finished.load(Ordering::Acquire));
        assert!(storage.tables[table].rows.is_empty());
    }

    #[test]
    fn row_undo_source_survives_definition_changes_but_rejects_retirement_and_database_rebinding() {
        let (storage, table) = fixture(&test_config());
        crate::mem::guard::forbid_alloc(|| {
            let image = storage.heap.append_row_image(&[Datum::Int4(1)]).unwrap();
            let undo = storage
                .write_pending_image(
                    storage.select_table_definition(table, 7).0,
                    1,
                    1,
                    Some(image),
                    crate::storage::RowWriteStatistics::Tracked,
                )
                .unwrap();
            let change = rename_definition(&storage, table, 7, "new_shape");
            storage.restore_pending(table, 1, 7, undo);
            assert!(storage.tables[table].rows.is_empty());
            storage.rollback_table_def(change);
            let image = storage.heap.append_row_image(&[Datum::Int4(2)]).unwrap();
            let undo = storage
                .write_pending_image(
                    storage.select_table_definition(table, 7).0,
                    1,
                    1,
                    Some(image),
                    crate::storage::RowWriteStatistics::Tracked,
                )
                .unwrap();
            {
                let mut definition = storage.tables[table].definition.write();
                definition.identity.database = DatabaseOid::TEMPLATE1;
            }
            storage.restore_pending(table, 1, 7, undo);
            assert_eq!(
                storage
                    .resident_row_state(table, 1)
                    .unwrap()
                    .unwrap()
                    .pending
                    .len(),
                1
            );
            {
                let mut definition = storage.tables[table].definition.write();
                definition.identity.database = DatabaseOid::POSTGRES;
            }
            storage.restore_pending(table, 1, 7, undo);
            assert!(storage.tables[table].rows.is_empty());
            storage.commit_drop(table);
            assert_eq!(
                storage
                    .create_table(make_def("replacement", &[("id", ColType::Int4, false)]))
                    .unwrap(),
                table
            );
            let image = storage.heap.append_row_image(&[Datum::Int4(3)]).unwrap();
            let replacement = storage
                .write_pending_image(
                    storage.select_table_definition(table, 7).0,
                    1,
                    1,
                    Some(image),
                    crate::storage::RowWriteStatistics::Tracked,
                )
                .unwrap();
            storage.restore_pending(table, 1, 7, undo);
            assert_eq!(
                storage
                    .resident_row_state(table, 1)
                    .unwrap()
                    .unwrap()
                    .pending
                    .len(),
                1
            );
            storage.restore_pending(table, 1, 7, replacement);
        });
    }

    #[test]
    fn heap_eviction_preserves_unpublished_heap_deleted_historical_and_pending_rows() {
        const REDUNDANT: usize = 1536;
        let mut config = test_config();
        config.row_overlay_slots = 2048;
        let (mut storage, table) = fixture(&config);
        crate::mem::guard::forbid_alloc(|| {
            let location = storage.heap.append_bytes(b"kept").unwrap();
            let spilled = RowState {
                committed: Some(RowHome::Spilled {
                    len: 4,
                    sst: crate::storage::SpillGenerationId::fixture(0),
                    commit_lsn: 7,
                }),
                committed_lsn: 7,
                committed_generation: Some(0),
                checkpoint_change_lsn: 0,
                history: CommittedHistory::empty(),
                pending: PendingVersions::empty(),
                committed_moved_out: false,
            };
            let mut retained = [spilled; 5];
            retained[0].checkpoint_change_lsn = 7;
            retained[1].committed = Some(RowHome::Heap(location));
            retained[2].committed = None;
            {
                let versions = storage.row_versions.exclusive();
                push_committed_version(
                    &mut versions.committed_row_versions,
                    &mut retained[3].history,
                    config.max_row_versions_per_row,
                    CommittedVersion {
                        home: Some(RowHome::Heap(location)),
                        lsn: 6,
                    },
                )
                .unwrap();
                push_pending_version(
                    &mut versions.pending_row_versions,
                    &mut retained[4].pending,
                    config.max_row_versions_per_row,
                    PendingChange {
                        txid: 9,
                        cid: 1,
                        loc: Some(location),
                        changed_columns: ColumnSet::EMPTY,
                        changes_existence: false,
                        moved_out: false,
                    },
                )
                .unwrap();
            }
            {
                let mut rows = storage.tables[table].rows.write();
                for rowid in 0..REDUNDANT {
                    rows.insert(rowid as u64, spilled).unwrap();
                }
                for (index, state) in retained.iter().enumerate() {
                    rows.insert((REDUNDANT + index) as u64, *state).unwrap();
                }
                Storage::evict_redundant_rows(&mut rows);
                assert_eq!(rows.len(), retained.len());
                for rowid in 0..REDUNDANT {
                    assert!(rows.get(&(rowid as u64)).is_none());
                }
                for (index, state) in retained.iter().enumerate() {
                    assert_eq!(rows.get(&((REDUNDANT + index) as u64)), Some(state));
                }
                Storage::evict_redundant_rows(&mut rows);
                assert_eq!(rows.len(), retained.len());
            }
            let historical = storage
                .resident_row_state(table, (REDUNDANT + 3) as u64)
                .unwrap()
                .unwrap();
            assert_eq!(
                historical.visible_at(0, SNAPSHOT_ALL, 6),
                Some(Some(RowHome::Heap(location)))
            );
            drop(historical);
            let pending = storage
                .resident_row_state(table, (REDUNDANT + 4) as u64)
                .unwrap()
                .unwrap();
            assert_eq!(
                pending.visible_at(9, SNAPSHOT_ALL, u64::MAX),
                Some(Some(RowHome::Heap(location)))
            );
        });
    }

    #[test]
    fn owned_write_inputs_mixed_allocations_publish_and_release_with_fixed_memory() {
        for tracked in [true, false] {
            let (storage, table) = fixture(&test_config());
            let mut scratch = relocation_scratch();
            let mut budget = Budget::new(4096);
            let arena = crate::mem::arena::Arena::new(&mut budget, "owned writes", 4096).unwrap();
            crate::mem::guard::forbid_alloc(|| {
                let mut images = arena.alloc_owned_slice_with(3, |_| None).unwrap();
                images[0] = Some(storage.heap.append_row_image(&[Datum::Int4(1)]).unwrap());
                images[1] = Some(storage.heap.append_row_image(&[Datum::Int4(2)]).unwrap());
                storage.compact_heap(&mut scratch).unwrap();
                images[2] = Some(storage.heap.append_row_image(&[Datum::Int4(3)]).unwrap());
                assert_eq!(
                    storage.compact_heap(&mut scratch).unwrap_err().sqlstate,
                    sqlstate::PROGRAM_LIMIT_EXCEEDED
                );
                let mut undos = [None; 3];
                for index in 0..3 {
                    let image = images[index].take();
                    undos[index] = Some(
                        if tracked {
                            storage.write_pending_image(
                                storage.select_table_definition(table, 7).0,
                                index as u64 + 1,
                                1,
                                image,
                                crate::storage::RowWriteStatistics::Tracked,
                            )
                        } else {
                            storage.write_pending_image(
                                storage.select_table_definition(table, 7).0,
                                index as u64 + 1,
                                1,
                                image,
                                crate::storage::RowWriteStatistics::Untracked,
                            )
                        }
                        .unwrap(),
                    );
                }
                drop(images);
                for (index, undo) in undos.into_iter().enumerate() {
                    let rowid = index as u64 + 1;
                    let row = storage.resident_row_state(table, rowid).unwrap().unwrap();
                    let Some(Some(RowHome::Heap(location))) =
                        row.visible_at(7, SNAPSHOT_ALL, u64::MAX)
                    else {
                        panic!("owned input must be visible")
                    };
                    let bytes = storage.heap.get(location).unwrap();
                    let mut values = [Datum::Null; 1];
                    rowenc::decode(&bytes, &[ColType::Int4], &mut values).unwrap();
                    assert_eq!(values[0], Datum::Int4(rowid as i32));
                    drop(bytes);
                    drop(row);
                    storage.restore_pending(table, rowid, 7, undo.unwrap());
                }
                assert!(storage.tables[table].rows.is_empty());
                if !tracked {
                    assert!(
                        storage
                            .cumulative_statistics()
                            .relation_transactions
                            .is_empty()
                    );
                }
                let current = storage.heap.retain_allocation();
                storage.compact_heap(&mut scratch).unwrap();
                drop(current);
                assert_eq!(storage.heap.used(), 0);
            });
        }
    }

    #[test]
    fn owned_write_inputs_failed_publication_drops_unconsumed_rewrite_images() {
        let mut config = test_config();
        config.max_row_versions_per_row = 1;
        let (storage, table) = fixture(&config);
        let mut scratch = relocation_scratch();
        let mut budget = Budget::new(4096);
        let arena =
            crate::mem::arena::Arena::new(&mut budget, "failed owned writes", 4096).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let mut undo = None;
            let result = (|| -> Result<(), SqlError> {
                let mut images = arena.alloc_owned_slice_with(3, |_| None).map_err(|_| {
                    sql_err!(
                        sqlstate::PROGRAM_LIMIT_EXCEEDED,
                        "test statement arena full"
                    )
                })?;
                images[0] = Some(storage.heap.append_row_image(&[Datum::Int4(1)])?);
                images[2] = Some(storage.heap.append_row_image(&[Datum::Int4(3)])?);
                storage.compact_heap(&mut scratch)?;
                images[1] = Some(storage.heap.append_row_image(&[Datum::Int4(2)])?);
                undo = Some(storage.write_pending_image(
                    storage.select_table_definition(table, 7).0,
                    1,
                    1,
                    images[0].take(),
                    crate::storage::RowWriteStatistics::Untracked,
                )?);
                storage.write_pending_image(
                    storage.select_table_definition(table, 7).0,
                    1,
                    2,
                    images[1].take(),
                    crate::storage::RowWriteStatistics::Untracked,
                )?;
                Ok(())
            })();
            assert_eq!(
                result.unwrap_err().sqlstate,
                sqlstate::PROGRAM_LIMIT_EXCEEDED
            );
            let row = storage.resident_row_state(table, 1).unwrap().unwrap();
            assert_eq!(row.pending.len(), 1);
            drop(row);
            storage.restore_pending(table, 1, 7, undo.unwrap());
            assert!(storage.tables[table].rows.is_empty());
            // The third, unconsumed input belonged to the spare buffer.
            let current = storage.heap.retain_allocation();
            storage.compact_heap(&mut scratch).unwrap();
            drop(current);
            assert_eq!(storage.heap.used(), 0);
        });
    }

    #[test]
    fn pending_image_ownership_insert_survives_relocation_before_publication() {
        let (storage, table) = fixture(&test_config());
        let mut scratch = relocation_scratch();
        storage.heap.append_bytes(b"unpublished garbage").unwrap();
        let location = storage.heap.append_row(&[Datum::Int4(41)]).unwrap();
        let input = storage.heap.get(location).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let prepared = storage
                .prepare_pending_write_image(table, 1, 7, 1, Some(&input), true)
                .unwrap();
            storage.compact_heap(&mut scratch).unwrap();
            assert_eq!(storage.heap.used(), 0);
            assert!(!storage.heap.is_current_allocation(&input));
            assert!(matches!(
                storage.publish_pending_write(prepared).unwrap(),
                PendingPublication::Retry
            ));
            let undo = storage
                .write_pending_image_inner(
                    storage.select_table_definition(table, 7).0,
                    WriteRowIdentity::Existing(1),
                    1,
                    Some(input.clone()),
                    true,
                    false,
                    ChangeFootprint::Compared,
                )
                .unwrap();
            let row = storage.resident_row_state(table, 1).unwrap().unwrap();
            let Some(Some(RowHome::Heap(current))) = row.visible_at(7, SNAPSHOT_ALL, u64::MAX)
            else {
                panic!("inserted image must be visible to its writer")
            };
            assert_ne!(current.generation, location.generation);
            assert_eq!(&*storage.heap.get(current).unwrap(), &*input);
            drop(row);
            storage.restore_pending(table, 1, 7, undo);
            assert!(storage.resident_row_state(table, 1).unwrap().is_none());
        });
    }

    #[test]
    fn pending_image_ownership_update_preserves_readers_and_rollback() {
        let (mut storage, table) = fixture(&test_config());
        let mut scratch = relocation_scratch();
        storage
            .heap
            .append_bytes(b"garbage before live row")
            .unwrap();
        let old = storage.heap.append_row(&[Datum::Int4(10)]).unwrap();
        storage.tables[table]
            .rows
            .insert(1, RowState::committed_only_at(old, 7))
            .unwrap();
        storage.set_lsn(7);
        let reader = storage.heap.get(old).unwrap();
        let location = storage.heap.append_row(&[Datum::Int4(29)]).unwrap();
        let input = storage.heap.get(location).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let prepared = storage
                .prepare_pending_write_image(table, 1, 8, 1, Some(&input), true)
                .unwrap();
            storage.compact_heap(&mut scratch).unwrap();
            assert!(matches!(
                storage.publish_pending_write(prepared).unwrap(),
                PendingPublication::Retry
            ));
            let undo = storage
                .write_pending_image_inner(
                    storage.select_table_definition(table, 8).0,
                    WriteRowIdentity::Existing(1),
                    1,
                    Some(input.clone()),
                    true,
                    false,
                    ChangeFootprint::Compared,
                )
                .unwrap();
            let row = storage.resident_row_state(table, 1).unwrap().unwrap();
            let Some(Some(RowHome::Heap(updated))) = row.visible_at(8, SNAPSHOT_ALL, 7) else {
                panic!("writer must see its update")
            };
            let Some(Some(RowHome::Heap(committed))) = row.visible_at(9, SNAPSHOT_ALL, 7) else {
                panic!("other reader must see the committed row")
            };
            assert_eq!(&*storage.heap.get(updated).unwrap(), &*input);
            assert_eq!(&*storage.heap.get(committed).unwrap(), &*reader);
            drop(row);
            storage.restore_pending(table, 1, 8, undo);
            let row = storage.resident_row_state(table, 1).unwrap().unwrap();
            assert!(row.pending.is_none());
            assert_eq!(
                row.visible_at(8, SNAPSHOT_ALL, 7),
                Some(Some(RowHome::Heap(committed)))
            );
            assert_eq!(&*storage.heap.get(committed).unwrap(), &*reader);
        });
    }

    #[test]
    fn pending_image_ownership_capacity_error_releases_old_allocation() {
        let mut config = test_config();
        config.memtable_bytes = 128;
        let (storage, table) = fixture(&config);
        let mut scratch = relocation_scratch();
        let filler = [0u8; 128];
        let location = storage.heap.append_row(&[Datum::Int4(41)]).unwrap();
        let input = storage.heap.get(location).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let prepared = storage
                .prepare_pending_write_image(table, 1, 7, 1, Some(&input), true)
                .unwrap();
            storage.compact_heap(&mut scratch).unwrap();
            assert!(matches!(
                storage.publish_pending_write(prepared).unwrap(),
                PendingPublication::Retry
            ));
            storage.heap.append_bytes(&filler).unwrap();
            let error = storage
                .write_pending_image_inner(
                    storage.select_table_definition(table, 7).0,
                    WriteRowIdentity::Existing(1),
                    1,
                    Some(input),
                    true,
                    false,
                    ChangeFootprint::Compared,
                )
                .unwrap_err();
            assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
            assert!(storage.resident_row_state(table, 1).unwrap().is_none());
            assert!(
                storage
                    .cumulative_statistics()
                    .relation_transactions
                    .is_empty()
            );
            // Force a copy into the old allocation. A leaked input owner would
            // prevent this reclamation even though no row was published.
            let current = storage.heap.retain_allocation();
            storage.compact_heap(&mut scratch).unwrap();
            assert_eq!(storage.heap.used(), 0);
            drop(current);
            let versions = storage.row_versions.read();
            for slot in 0..versions.pending_row_versions.len() {
                assert!(!versions.pending_row_versions[slot].used);
            }
        });
    }

    #[test]
    fn pending_image_ownership_reused_target_rejects_before_relocation_retry() {
        let (storage, table) = fixture(&test_config());
        let mut scratch = relocation_scratch();
        let location = storage.heap.append_row(&[Datum::Int4(41)]).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let prepared = storage
                .prepare_pending_write(table, 1, 7, 1, Some(location), true)
                .unwrap();
            storage.compact_heap(&mut scratch).unwrap();
            storage.commit_drop(table);
            let replacement = storage
                .create_table(make_def("replacement", &[("id", ColType::Int4, false)]))
                .unwrap();
            assert_eq!(replacement, table);
            let error = storage.publish_pending_write(prepared).err().unwrap();
            assert_eq!(error.sqlstate, sqlstate::SERIALIZATION_FAILURE);
            assert!(storage.tables[table].rows.is_empty());
            // Publication failure must release the last owner of the old buffer.
            let current = storage.heap.retain_allocation();
            storage.compact_heap(&mut scratch).unwrap();
            drop(current);
            assert_eq!(storage.heap.used(), 0);
        });
    }

    #[test]
    fn row_read_ownership_retained_metadata_allows_unrelated_publication() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;
        let config = test_config();
        let (mut storage, table) = fixture(&config);
        let original = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        storage.tables[table]
            .rows
            .insert(1, RowState::committed_only_at(original, 7))
            .unwrap();
        storage.set_lsn(7);
        let retained = storage.resident_row_state(table, 1).unwrap().unwrap();
        let location = storage.heap.append_row(&[Datum::Int4(20)]).unwrap();
        let finished = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                crate::mem::guard::forbid_alloc(|| {
                    let undo = storage
                        .write_pending(table, 2, 8, 1, Some(location))
                        .unwrap();
                    storage.restore_pending(table, 2, 8, undo);
                    finished.store(true, Ordering::Release);
                });
            });
            let deadline = crate::test_wait::deadline();
            while !finished.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let progressed = finished.load(Ordering::Acquire);
            assert_eq!(retained.committed_lsn, 7);
            // Release before reporting a failure so a regression cannot hang CI.
            drop(retained);
            assert!(
                progressed,
                "retained metadata blocked an unrelated row publication"
            );
        });
    }

    #[test]
    fn shared_row_publication_completes_with_a_retained_visible_reader() {
        let (mut storage, table) = fixture(&test_config());
        let old = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        storage.tables[table]
            .rows
            .insert(1, RowState::committed_only_at(old, 7))
            .unwrap();
        let row = storage.resident_row_state(table, 1).unwrap().unwrap();
        let image = storage
            .visible_row_home_at(table, 1, row, 8, SNAPSHOT_ALL, 7)
            .unwrap()
            .unwrap();
        let completed = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let storage = &storage;
            let completed = &completed;
            let writer = scope.spawn(move || {
                crate::mem::guard::forbid_alloc(|| {
                    let next = storage.heap.append_row(&[Datum::Int4(2)]).unwrap();
                    let undo = storage.write_pending(table, 2, 7, 1, Some(next)).unwrap();
                    completed.store(true, Ordering::Release);
                    undo
                })
            });
            let deadline = crate::test_wait::deadline();
            while !completed.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let progressed = completed.load(Ordering::Acquire);
            crate::mem::guard::forbid_alloc(|| {
                storage
                    .with_row_bytes(table, 1, image, |bytes| {
                        assert_eq!(bytes, &*storage.heap.get(old).unwrap());
                        Ok(())
                    })
                    .unwrap();
            });
            let undo = writer.join().unwrap();
            assert!(
                progressed,
                "publication must complete before the retained reader releases bytes"
            );
            crate::mem::guard::forbid_alloc(|| {
                assert_eq!(
                    storage
                        .resident_row_state(table, 2)
                        .unwrap()
                        .unwrap()
                        .pending_last()
                        .unwrap()
                        .txid,
                    7
                );
                storage.restore_pending(table, 2, 7, undo);
                assert!(storage.resident_row_state(table, 2).unwrap().is_none());
            });
        });
    }

    #[test]
    fn shared_row_publication_defers_definition_waits_without_reserving_other_tables() {
        let (storage, table) = fixture(&test_config());
        let other = storage
            .create_table(make_def(
                "unrelated_admission",
                &[("id", ColType::Int4, false)],
            ))
            .unwrap();
        let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        let prepared = storage
            .prepare_pending_write(table, 1, 7, 1, Some(location), true)
            .unwrap();
        let definition = storage.tables[table].definition.write();
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::scope(|scope| {
            let storage = &storage;
            scope.spawn(move || {
                let result =
                    crate::mem::guard::forbid_alloc(|| storage.publish_pending_write(prepared));
                send.send(result).unwrap();
            });
            let result = receive.recv_timeout(crate::test_wait::hang());
            // Release before assertions so even the blocking regression can
            // finish its scope without stranding a worker.
            if matches!(result, Ok(Ok(PendingPublication::DefinitionBusy))) {
                crate::mem::guard::forbid_alloc(|| {
                    let undo = storage
                        .write_pending(other, 1, 8, 1, Some(location))
                        .unwrap();
                    storage.restore_pending(other, 1, 8, undo);
                });
            }
            drop(definition);
            assert!(
                matches!(result, Ok(Ok(PendingPublication::DefinitionBusy))),
                "a held definition must defer without retaining the global snapshot registry"
            );
        });
        crate::mem::guard::forbid_alloc(|| {
            let undo = storage
                .write_pending(table, 1, 7, 1, Some(location))
                .unwrap();
            storage.restore_pending(table, 1, 7, undo);
        });
    }

    #[test]
    fn shared_row_publication_rejects_retirement_before_and_after_slot_reuse() {
        for retirement in 0..3 {
            let (storage, table) = fixture(&test_config());
            let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
            crate::mem::guard::forbid_alloc(|| {
                let retired = storage
                    .prepare_pending_write(table, 1, 7, 1, Some(location), true)
                    .unwrap();
                let reused = storage
                    .prepare_pending_write(table, 1, 7, 1, Some(location), false)
                    .unwrap();
                match retirement {
                    0 => storage.commit_drop(table),
                    1 => storage.rollback_create(table),
                    _ => storage.drop_table(table).unwrap(),
                }
                let error = storage.publish_pending_write(retired).err().unwrap();
                assert_eq!(error.sqlstate, sqlstate::SERIALIZATION_FAILURE);
                assert!(storage.tables[table].rows.is_empty());
                for tracked in [true, false] {
                    let error = storage
                        .write_pending_inner(table, 1, 7, 1, Some(location), tracked)
                        .unwrap_err();
                    assert_eq!(error.sqlstate, sqlstate::SERIALIZATION_FAILURE);
                }
                let next = storage
                    .create_table_in(
                        make_def("replacement_publication", &[("id", ColType::Int4, false)]),
                        7,
                    )
                    .unwrap();
                assert_eq!(next, table);
                let error = storage.publish_pending_write(reused).err().unwrap();
                assert_eq!(error.sqlstate, sqlstate::SERIALIZATION_FAILURE);
                assert!(storage.tables[table].rows.is_empty());
                let undo = storage
                    .write_pending(table, 1, 7, 1, Some(location))
                    .unwrap();
                storage.restore_pending(table, 1, 7, undo);
                assert!(storage.tables[table].rows.is_empty());
                let versions = storage.row_versions.read();
                for slot in 0..versions.pending_row_versions.len() {
                    assert!(!versions.pending_row_versions[slot].used);
                }
            });
        }
    }

    #[test]
    fn shared_row_publication_rejects_database_replacement_with_the_same_catalog_stamp() {
        let (storage, table) = fixture(&test_config());
        let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let prepared = storage
                .prepare_pending_write(table, 1, 7, 1, Some(location), true)
                .unwrap();
            let stamp = storage.tables[table].created_at();
            {
                let mut definition = storage.tables[table].definition.write();
                // Database cloning preserves catalog stamps; the owner must
                // remain part of a prepared write's identity.
                definition.identity.database =
                    if definition.identity.database == DatabaseOid::POSTGRES {
                        DatabaseOid::TEMPLATE1
                    } else {
                        DatabaseOid::POSTGRES
                    };
            }
            assert_eq!(storage.tables[table].created_at(), stamp);
            let error = storage.publish_pending_write(prepared).err().unwrap();
            assert_eq!(error.sqlstate, sqlstate::SERIALIZATION_FAILURE);
            assert!(storage.tables[table].rows.is_empty());
        });
    }

    #[test]
    fn shared_row_publication_admission_preserves_pending_create_and_drop_rollback() {
        let config = test_config();
        let mut budget = test_budget(&config);
        let storage = Storage::new(&config, &mut budget, 0).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let table = storage
                .create_table_in(
                    make_def("pending_admission", &[("id", ColType::Int4, false)]),
                    7,
                )
                .unwrap();
            let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
            let undo = storage
                .write_pending(table, 1, 7, 1, Some(location))
                .unwrap();
            storage.restore_pending(table, 1, 7, undo);
            let dropped = storage.drop_table_in(table, 7).unwrap();
            assert_eq!(
                storage
                    .write_pending(table, 1, 7, 1, Some(location))
                    .unwrap_err()
                    .sqlstate,
                sqlstate::SERIALIZATION_FAILURE
            );
            storage.finish_table_drop(dropped, crate::storage::CatalogDdlDecision::Rollback);
            storage.commit_create(table);
            let prepared = storage
                .prepare_pending_write(table, 1, 7, 1, Some(location), true)
                .unwrap();
            let dropped = storage.drop_table_in(table, 8).unwrap();
            assert!(matches!(
                storage.publish_pending_write(prepared).unwrap(),
                PendingPublication::Wait(8, _)
            ));
            storage.finish_table_drop(dropped, crate::storage::CatalogDdlDecision::Rollback);
            let undo = storage
                .write_pending(table, 1, 7, 1, Some(location))
                .unwrap();
            storage.restore_pending(table, 1, 7, undo);
            assert!(storage.tables[table].rows.is_empty());
        });
    }

    #[test]
    fn shared_row_publication_conflicting_preparations_cannot_both_publish() {
        let (storage, table) = fixture(&test_config());
        let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        let first = storage
            .prepare_pending_write(table, 1, 7, 1, Some(location), true)
            .unwrap();
        let second = storage
            .prepare_pending_write(table, 1, 8, 1, Some(location), true)
            .unwrap();
        let barrier = crate::mem::mutex::Barrier::new(3);
        std::thread::scope(|scope| {
            let run = |prepared| {
                barrier.wait();
                crate::mem::guard::forbid_alloc(|| storage.publish_pending_write(prepared).unwrap())
            };
            let first = scope.spawn(move || run(first));
            let second = scope.spawn(move || run(second));
            barrier.wait();
            let results = [first.join().unwrap(), second.join().unwrap()];
            assert_eq!(
                results
                    .iter()
                    .filter(|result| matches!(result, PendingPublication::Written(_)))
                    .count(),
                1
            );
            let row = storage.resident_row_state(table, 1).unwrap().unwrap();
            let owner = row.pending_last().unwrap().txid;
            assert_eq!(row.pending.len(), 1);
            assert!(results.iter().any(
                |result| matches!(result, PendingPublication::Wait(blocker, _) if *blocker == owner)
            ));
            drop(row);
            let loser = if owner == 7 { 8 } else { 7 };
            assert_eq!(
                storage
                    .write_pending(table, 1, loser, 1, Some(location))
                    .unwrap_err()
                    .sqlstate,
                sqlstate::INTERNAL_LOCK_WAIT
            );
        });
    }

    #[test]
    fn shared_row_publication_revalidates_reused_pending_slots_and_undo() {
        let (storage, table) = fixture(&test_config());
        let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let prior = storage
                .write_pending(table, 1, 7, 1, Some(location))
                .unwrap();
            let stale = storage
                .prepare_pending_write(table, 1, 7, 2, None, true)
                .unwrap();
            storage.restore_pending(table, 1, 7, prior);
            let current = storage
                .write_pending(table, 1, 7, 1, Some(location))
                .unwrap();
            assert_eq!(stale.expected, storage.tables[table].rows.get(&1));
            assert!(matches!(
                storage.publish_pending_write(stale).unwrap(),
                PendingPublication::Retry
            ));
            storage.restore_pending(table, 1, 7, prior);
            assert_eq!(
                storage
                    .resident_row_state(table, 1)
                    .unwrap()
                    .unwrap()
                    .pending
                    .len(),
                1
            );
            let deletion = storage.write_pending(table, 1, 7, 2, None).unwrap();
            storage.restore_pending(table, 1, 7, current);
            assert_eq!(
                storage
                    .resident_row_state(table, 1)
                    .unwrap()
                    .unwrap()
                    .pending
                    .len(),
                2
            );
            storage.restore_pending(table, 1, 7, deletion);
            storage.restore_pending(table, 1, 7, current);
            assert!(storage.resident_row_state(table, 1).unwrap().is_none());
        });
    }

    #[test]
    fn shared_row_publication_parallel_writers_keep_images_and_statistics_coherent() {
        let mut config = test_config();
        config.max_connections = 4;
        let (storage, table) = fixture(&config);
        let barrier = crate::mem::mutex::Barrier::new(5);
        std::thread::scope(|scope| {
            for worker in 0..4u32 {
                let storage = &storage;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    crate::mem::guard::forbid_alloc(|| {
                        for item in 1..=16 {
                            let rowid = u64::from(worker * 16 + item);
                            let location = storage
                                .heap
                                .append_row(&[Datum::Int4(rowid as i32)])
                                .unwrap();
                            storage
                                .write_pending(table, rowid, worker + 7, 1, Some(location))
                                .unwrap();
                        }
                    });
                });
            }
            barrier.wait();
        });
        crate::mem::guard::forbid_alloc(|| {
            for rowid in 1..=64 {
                let row = storage.resident_row_state(table, rowid).unwrap().unwrap();
                let pending = row.pending_last().unwrap();
                assert_eq!(pending.txid, ((rowid - 1) / 16) as u32 + 7);
                let bytes = storage.heap.get(pending.loc.unwrap()).unwrap();
                let mut values = [Datum::Null];
                rowenc::decode(&bytes, &[ColType::Int4], &mut values).unwrap();
                assert_eq!(values, [Datum::Int4(rowid as i32)]);
            }
            let statistics = storage.cumulative_statistics();
            assert_eq!(statistics.relation_transactions.len(), 4);
            assert!(
                statistics
                    .relation_transactions
                    .iter()
                    .all(|entry| entry.n_tup_ins == 16 && entry.n_tup_upd == 0)
            );
        });
    }

    #[test]
    fn shared_row_publication_statistics_failure_is_hidden_from_readers() {
        let (storage, table) = fixture(&test_config());
        let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        let prepared = storage
            .prepare_pending_write(table, 1, 7, 1, Some(location), true)
            .unwrap();
        let mut statistics = storage.cumulative_statistics();
        while statistics.relation_transactions.len() < statistics.relation_transactions.capacity() {
            statistics
                .relation_transactions
                .push(RelationTransactionStatistics::new(
                    8,
                    storage.select_relation(table),
                    1,
                ))
                .unwrap();
        }
        std::thread::scope(|scope| {
            let storage = &storage;
            let writer = scope.spawn(move || {
                crate::mem::guard::forbid_alloc(|| {
                    storage
                        .publish_pending_write(prepared)
                        .err()
                        .unwrap()
                        .sqlstate
                })
            });
            let deadline = crate::test_wait::deadline();
            let mut publishing = false;
            while Instant::now() < deadline {
                if storage.tables[table].rows.test_write().is_err() {
                    publishing = true;
                    break;
                }
                std::thread::yield_now();
            }
            let reader = scope.spawn(move || {
                crate::mem::guard::forbid_alloc(|| {
                    storage.resident_row_state(table, 1).unwrap().is_none()
                })
            });
            drop(statistics);
            assert_eq!(writer.join().unwrap(), sqlstate::PROGRAM_LIMIT_EXCEEDED);
            assert!(
                reader.join().unwrap(),
                "a failed pending head must never become visible"
            );
            assert!(
                publishing,
                "writer must reach the statistics check under publication ownership"
            );
        });
        assert!(storage.row_versions.test_write().is_ok());
        assert!(storage.tables[table].rows.test_write().is_ok());
    }

    #[test]
    fn shared_row_publication_rollback_preserves_committed_deletion_markers() {
        let (mut storage, table) = fixture(&test_config());
        let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        let marker = RowState {
            committed: None,
            committed_lsn: 9,
            committed_generation: Some(0),
            checkpoint_change_lsn: 9,
            history: CommittedHistory::empty(),
            pending: PendingVersions::empty(),
            committed_moved_out: false,
        };
        storage.tables[table].rows.insert(1, marker).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let undo = storage
                .write_pending(table, 1, 7, 1, Some(location))
                .unwrap();
            storage.restore_pending(table, 1, 7, undo);
            assert_eq!(storage.tables[table].rows.get(&1), Some(marker));
            let row = storage.resident_row_state(table, 1).unwrap().unwrap();
            assert_eq!(row.visible_at(8, SNAPSHOT_ALL, 9), Some(None));
            assert_eq!(row.checkpoint_change_lsn, 9);
        });
    }

    #[test]
    fn shared_row_publication_capacity_failures_preserve_reusable_ownership() {
        let mut config = test_config();
        config.row_overlay_slots = 1;
        config.txn_rows = 1;
        config.max_row_versions_per_row = 1;
        let (storage, table) = fixture(&config);
        let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let undo = storage
                .write_pending(table, 1, 7, 1, Some(location))
                .unwrap();
            for rowid in [1, 2] {
                assert_eq!(
                    storage
                        .write_pending(table, rowid, 7, 2, None)
                        .unwrap_err()
                        .sqlstate,
                    sqlstate::PROGRAM_LIMIT_EXCEEDED
                );
            }
            assert_eq!(
                storage
                    .resident_row_state(table, 1)
                    .unwrap()
                    .unwrap()
                    .pending
                    .len(),
                1
            );
            storage.restore_pending(table, 1, 7, undo);
            storage
                .write_pending(table, 2, 7, 2, Some(location))
                .unwrap();
            assert!(storage.row_versions.test_write().is_ok());
            assert!(storage.tables[table].rows.test_write().is_ok());
        });
    }

    #[test]
    fn shared_row_publication_pool_exhaustion_leaves_no_row_or_statistics() {
        let mut config = test_config();
        config.max_connections = 1;
        config.max_prepared_transactions = 0;
        config.txn_rows = 1;
        let capacity = pending_row_version_capacity(&config) as u64;
        config.row_overlay_slots = capacity as usize + 1;
        let (storage, table) = fixture(&config);
        let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let undo = storage
                .write_pending(table, 1, 7, 1, Some(location))
                .unwrap();
            for rowid in 2..=capacity {
                storage
                    .write_pending(table, rowid, 7, 1, Some(location))
                    .unwrap();
            }
            assert_eq!(
                storage
                    .write_pending(table, capacity + 1, 7, 1, Some(location))
                    .unwrap_err()
                    .sqlstate,
                sqlstate::PROGRAM_LIMIT_EXCEEDED
            );
            assert!(
                storage
                    .resident_row_state(table, capacity + 1)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                storage.cumulative_statistics().relation_transactions[0].n_tup_ins,
                capacity
            );
            storage.restore_pending(table, 1, 7, undo);
            storage
                .write_pending(table, capacity + 1, 7, 1, Some(location))
                .unwrap();
            assert!(storage.resident_row_state(table, 1).unwrap().is_none());
        });
    }

    #[test]
    fn shared_row_publication_rejects_retired_table_preparations() {
        let (storage, table) = fixture(&test_config());
        let location = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        let stale = storage
            .prepare_pending_write(table, 1, 7, 1, Some(location), true)
            .unwrap();
        storage.drop_table(table).unwrap();
        let replacement = storage
            .create_table(make_def("replacement", &[("id", ColType::Int4, false)]))
            .unwrap();
        assert_eq!(replacement, table);
        crate::mem::guard::forbid_alloc(|| {
            assert_eq!(
                storage.publish_pending_write(stale).err().unwrap().sqlstate,
                sqlstate::SERIALIZATION_FAILURE
            );
            assert!(storage.resident_row_state(table, 1).unwrap().is_none());
            assert!(
                storage
                    .cumulative_statistics()
                    .relation_transactions
                    .is_empty()
            );
        });
    }

    #[test]
    fn shared_row_publication_preserves_active_history_on_capacity_failure() {
        let mut config = test_config();
        config.max_row_versions_per_row = 1;
        let (mut storage, table) = fixture(&config);
        let old = storage.heap.append_row(&[Datum::Int4(1)]).unwrap();
        let current = storage.heap.append_row(&[Datum::Int4(2)]).unwrap();
        let mut state = RowState::committed_only_at(current, 9);
        push_committed_version(
            &mut storage.row_versions.exclusive().committed_row_versions,
            &mut state.history,
            1,
            CommittedVersion {
                home: Some(RowHome::Heap(old)),
                lsn: 7,
            },
        )
        .unwrap();
        storage.tables[table].rows.insert(1, state).unwrap();
        storage.register_snapshot(8, 7).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            assert_eq!(
                storage
                    .write_pending(table, 1, 7, 1, None)
                    .unwrap_err()
                    .sqlstate,
                sqlstate::PROGRAM_LIMIT_EXCEEDED
            );
            let row = storage.resident_row_state(table, 1).unwrap().unwrap();
            assert_eq!(
                row.visible_at(8, SNAPSHOT_ALL, 7),
                Some(Some(RowHome::Heap(old)))
            );
            assert!(row.pending.is_none());
        });
        storage.release_snapshot(8);
        crate::mem::guard::forbid_alloc(|| {
            storage.write_pending(table, 1, 7, 1, None).unwrap();
            assert!(
                storage
                    .resident_row_state(table, 1)
                    .unwrap()
                    .unwrap()
                    .history
                    .is_empty()
            );
        });
    }
}
