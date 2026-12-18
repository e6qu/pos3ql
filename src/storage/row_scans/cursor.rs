//! A row-at-a-time scan retains selected versions and unfinished downloads.

use super::*;
use crate::config::Config;
use crate::mem::arena::{ArenaSliceError, ArenaSliceHandle};
use crate::mem::budget::{Budget, BudgetError};
use crate::storage::{
    HeapRowRead, MemberCursor, RowReadBuffers, SpillWalkProgress, SpilledRowRepresentation,
};

pub(crate) struct CursorRow<'a> {
    pub(crate) rowid: u64,
    /// The version this scan's snapshot selected.
    pub(crate) version: crate::storage::RowVersion,
    bytes: CursorRowBytes<'a>,
}

enum CursorRowBytes<'a> {
    Heap(HeapRowRead),
    Spilled(SpilledRowRepresentation<'a>),
}

impl CursorRow<'_> {
    pub(crate) fn representation(&self) -> SpilledRowRepresentation<'_> {
        match &self.bytes {
            CursorRowBytes::Heap(bytes) => SpilledRowRepresentation::Encoded(bytes),
            CursorRowBytes::Spilled(representation) => *representation,
        }
    }
}

impl<'a> CursorRow<'a> {
    /// The row's bytes or values in `arena`, outliving the cursor row: a
    /// heap row's bytes are copied there.
    pub(crate) fn into_representation(
        self,
        arena: &'a Arena,
    ) -> Result<SpilledRowRepresentation<'a>, SqlError> {
        match self.bytes {
            CursorRowBytes::Heap(bytes) => {
                let bytes: &[u8] = &bytes;
                Ok(SpilledRowRepresentation::Encoded(
                    arena.alloc_slice_copy(bytes).map_err(cursor_capacity)?,
                ))
            }
            CursorRowBytes::Spilled(representation) => Ok(representation),
        }
    }
}

pub(crate) struct RowCursor {
    source: Option<RowScanSource>,
}

struct RowScanSource {
    snapshot: TableRowSnapshot<'static>,
    /// Captured resident rows by row identity, the order the saved-row walk
    /// searches to skip the rows they shadow.
    rows: ArenaSliceHandle<CapturedRowRecord>,
    /// Positions in `rows` in a sequential scan's heap order, the order the
    /// resident rows are returned in after the saved rows.
    order: ArenaSliceHandle<u32>,
    members: ArenaSliceHandle<MemberCursor>,
    resident: usize,
    commit: u64,
    /// The saved-row walk has returned every saved row.
    saved_done: bool,
    done: bool,
    spill: SpillWalkProgress,
}

#[derive(Clone, Copy)]
struct RowCursorPosition {
    resident: usize,
    saved_done: bool,
    spill: SpillWalkProgress,
}

impl RowCursorPosition {
    fn save(source: &RowScanSource) -> Self {
        Self {
            resident: source.resident,
            saved_done: source.saved_done,
            spill: source.spill,
        }
    }
}

#[derive(Clone, Copy)]
struct MemberPosition {
    ordinal: usize,
    offset: usize,
    raw_row: usize,
    head_offset: usize,
    head_raw_row: usize,
    head: Option<(crate::store::SstKey, bool, u32)>,
    done: bool,
}

impl MemberPosition {
    fn save(cursor: &MemberCursor) -> Self {
        Self {
            ordinal: cursor.ordinal,
            offset: cursor.offset,
            raw_row: cursor.raw_row,
            head_offset: cursor.head_offset,
            head_raw_row: cursor.head_raw_row,
            head: cursor.head,
            done: cursor.done,
        }
    }

    fn restore(self) -> MemberCursor {
        MemberCursor {
            ordinal: self.ordinal,
            offset: self.offset,
            raw_row: self.raw_row,
            head_offset: self.head_offset,
            head_raw_row: self.head_raw_row,
            head: self.head,
            done: self.done,
            ..MemberCursor::EMPTY
        }
    }
}

/// A fixed set of positions in one captured scan. The snapshot and resident
/// records stay in the scan. Restoring a spill position can reload its
/// immutable block frames from storage.
pub(crate) struct RowCursorCheckpoints<'a> {
    positions: &'a mut [Option<RowCursorPosition>],
    members: &'a mut [MemberPosition],
    width: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct RowCursorBookmark<'a> {
    position: RowCursorPosition,
    members: &'a [MemberPosition],
}

/// The scratch a row cursor reads through.
pub(crate) enum CursorScratch<'b> {
    /// A resumable reader's own buffers, which keep an unfinished row's
    /// bytes across a storage wait so the same call resumes it.
    Reader(&'b mut RowCursorBuffers),
    /// The storage's shared scan contexts, held only during each call, as
    /// the general executor's walks hold them: a statement it runs starts
    /// again after a wait, so no unfinished row has to survive one.
    Statement,
}

impl CursorScratch<'_> {
    /// The same scratch, lent to one call.
    pub(crate) fn reborrow(&mut self) -> CursorScratch<'_> {
        match self {
            Self::Reader(buffers) => CursorScratch::Reader(buffers),
            Self::Statement => CursorScratch::Statement,
        }
    }
}

pub(crate) struct RowCursorBuffers {
    scan: crate::mem::mutex::Mutex<crate::storage::ScanContext>,
    row: RowReadBuffers,
}

impl RowCursorBuffers {
    pub(crate) fn allocation_bytes(config: &Config) -> usize {
        crate::storage::ScanContext::budget_bytes(config.max_spill_generations_per_table)
            - core::mem::size_of::<crate::mem::mutex::Mutex<crate::storage::ScanContext>>()
            + RowReadBuffers::budget_bytes()
            - core::mem::size_of::<RowReadBuffers>()
    }

    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        let config = Config::default_dev();
        let mut budget = Budget::new(Self::allocation_bytes(&config));
        Self::new(&config, &mut budget).expect("test cursor buffers fit their budget")
    }

    pub(crate) fn new(config: &Config, budget: &mut Budget) -> Result<Self, BudgetError> {
        budget.draw(Self::allocation_bytes(config), "query cursor byte buffers")?;
        Ok(Self {
            scan: crate::mem::mutex::Mutex::new(crate::storage::ScanContext::new(
                config.max_spill_generations_per_table,
            )),
            row: RowReadBuffers::new(),
        })
    }
}

fn state_error(error: ArenaSliceError) -> SqlError {
    match error {
        ArenaSliceError::Stale => sql_err!(
            sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "query cursor state arena was reset or replaced"
        ),
        ArenaSliceError::Borrowed => sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "query cursor state is already in use"
        ),
        ArenaSliceError::Frozen => sql_err!(
            sqlstate::INTERNAL_ERROR,
            "query cursor state unexpectedly became immutable"
        ),
    }
}

fn cursor_capacity(error: crate::mem::arena::ArenaFull) -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "query cursor memory exhausted: {}",
        error
    )
}

impl RowCursor {
    pub(crate) fn checkpoint_storage<'a>(
        &self,
        state: &Arena,
        arena: &'a Arena,
        count: usize,
    ) -> Result<RowCursorCheckpoints<'a>, SqlError> {
        let source = self.source.as_ref().expect("an open checkpointed scan");
        let width = state
            .retained_slice_mut(source.members)
            .map_err(state_error)?
            .len();
        let members = count
            .checked_mul(width)
            .ok_or_else(crate::sql::eval::arena_full)?;
        Ok(RowCursorCheckpoints {
            positions: arena
                .alloc_slice_with(count, |_| None)
                .map_err(cursor_capacity)?,
            members: arena
                .alloc_slice_with(members, |_| MemberPosition::save(&MemberCursor::EMPTY))
                .map_err(cursor_capacity)?,
            width,
        })
    }

    pub(crate) fn save_position(
        &self,
        arena: &Arena,
        checkpoints: &mut RowCursorCheckpoints<'_>,
        index: usize,
    ) -> Result<(), SqlError> {
        let source = self.source.as_ref().expect("an open checkpointed scan");
        if !source.saved_done {
            let members = arena
                .retained_slice_mut(source.members)
                .map_err(state_error)?;
            let start = index * checkpoints.width;
            for (position, member) in checkpoints.members[start..start + checkpoints.width]
                .iter_mut()
                .zip(members.iter())
            {
                *position = MemberPosition::save(member);
            }
        }
        checkpoints.positions[index] = Some(RowCursorPosition::save(source));
        Ok(())
    }

    pub(crate) fn bookmark<'a>(
        &self,
        state: &Arena,
        arena: &'a Arena,
    ) -> Result<RowCursorBookmark<'a>, SqlError> {
        let source = self.source.as_ref().expect("an open checkpointed scan");
        let members = if source.saved_done {
            &[][..]
        } else {
            let members = state
                .retained_slice_mut(source.members)
                .map_err(state_error)?;
            arena
                .alloc_slice_with(members.len(), |index| MemberPosition::save(&members[index]))
                .map_err(cursor_capacity)?
        };
        Ok(RowCursorBookmark {
            position: RowCursorPosition::save(source),
            members,
        })
    }

    pub(crate) fn restore_position(
        &mut self,
        arena: &Arena,
        checkpoints: &RowCursorCheckpoints<'_>,
        index: usize,
    ) -> Result<(), SqlError> {
        let start = index * checkpoints.width;
        self.restore_bookmark(
            arena,
            RowCursorBookmark {
                position: checkpoints.positions[index].expect("a saved row cursor position"),
                members: &checkpoints.members[start..start + checkpoints.width],
            },
        )
    }

    pub(crate) fn restore_bookmark(
        &mut self,
        arena: &Arena,
        bookmark: RowCursorBookmark<'_>,
    ) -> Result<(), SqlError> {
        let source = self.source.as_mut().expect("an open checkpointed scan");
        let RowCursorBookmark {
            position,
            members: saved,
        } = bookmark;
        if !position.saved_done {
            let mut members = arena
                .retained_slice_mut(source.members)
                .map_err(state_error)?;
            debug_assert_eq!(members.len(), saved.len());
            for (member, position) in members.iter_mut().zip(saved) {
                *member = position.restore();
            }
        }
        source.resident = position.resident;
        source.saved_done = position.saved_done;
        source.spill = position.spill;
        source.done = false;
        Ok(())
    }

    /// Retained bytes a capture of `rows` resident rows and `members` saved
    /// generations needs.
    pub(crate) fn position_bytes(rows: usize, members: usize) -> Option<usize> {
        Arena::retained_slice_capacity::<CapturedRowRecord>(rows)?
            .checked_add(Arena::retained_slice_capacity::<u32>(rows)?)?
            .checked_add(Arena::retained_slice_capacity::<MemberCursor>(members)?)
    }

    pub(crate) const fn closed() -> Self {
        Self { source: None }
    }

    pub(crate) fn close(&mut self) {
        self.source = None;
    }

    pub(crate) fn selected_relation(&self) -> crate::storage::SelectedRelation {
        self.source
            .as_ref()
            .expect("a physical scan owns its selected relation")
            .snapshot
            .selected_relation()
    }

    /// Capturing row identities and owners performs no object-store reads.
    pub(crate) fn open(
        &mut self,
        storage: &Storage,
        table: usize,
        txid: u32,
        arena: &Arena,
    ) -> Result<(), SqlError> {
        self.close();
        let commit = storage.commit_snapshot();
        let mut rows_handle = None;
        let (snapshot, rows, _) = storage.capture_byte_partition(
            table,
            txid,
            storage.read_snapshot(),
            commit,
            None,
            |count| {
                let handle = arena
                    .retain_slice_with(count, |_| CapturedRowRecord::EMPTY)
                    .map_err(cursor_capacity)?;
                rows_handle = Some(handle);
                arena.retained_slice_mut(handle).map_err(state_error)
            },
        )?;
        // Resident rows go in a sequential scan's heap order, as the
        // general executor and data changes read them; `rows` keeps its
        // row-identity order for the saved-row walk's shadow search.
        u32::try_from(rows.len()).map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "query cursor captured more resident rows than it can order"
            )
        })?;
        let order = arena
            .retain_slice_with(rows.len(), |index| index as u32)
            .map_err(cursor_capacity)?;
        {
            let mut positions = arena.retained_slice_mut(order).map_err(state_error)?;
            positions.sort_unstable_by_key(|&position| rows[position as usize].physical_order());
        }
        drop(rows);
        let member_count = snapshot
            .roots()
            .with_view(|source| Ok(source.relation().len()))?
            .unwrap_or(0);
        let members = arena
            .retain_slice_with(member_count, |_| MemberCursor::EMPTY)
            .map_err(cursor_capacity)?;
        self.source = Some(RowScanSource {
            snapshot,
            rows: rows_handle.expect("successful capture allocated its resident selections"),
            order,
            members,
            resident: 0,
            commit,
            saved_done: false,
            done: false,
            spill: SpillWalkProgress::START,
        });
        Ok(())
    }

    /// Returns to the first row of the same snapshot: the captured resident
    /// rows and saved generations are read again in the same order.
    pub(crate) fn rewind(&mut self, arena: &Arena) -> Result<(), SqlError> {
        let source = self.source.as_mut().ok_or_else(|| {
            sql_err!(
                sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "query row cursor is closed"
            )
        })?;
        arena
            .retained_slice_mut(source.members)
            .map_err(state_error)?
            .fill(MemberCursor::EMPTY);
        source.resident = 0;
        source.saved_done = false;
        source.done = false;
        source.spill = SpillWalkProgress::START;
        Ok(())
    }

    pub(crate) fn next<'arena>(
        &mut self,
        scratch: CursorScratch<'_>,
        state_arena: &Arena,
        arena: &'arena Arena,
        decoded_columns: Option<&[bool; crate::storage::MAX_COLUMNS]>,
    ) -> Result<Option<CursorRow<'arena>>, SqlError> {
        crate::sql::query::check_timeout()?;
        let source = self.source.as_mut().ok_or_else(|| {
            sql_err!(
                sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "query row cursor is closed"
            )
        })?;
        let mut rows = state_arena
            .retained_slice_mut(source.rows)
            .map_err(state_error)?;
        if source.done {
            return Ok(None);
        }
        let (scan_context, mut row_buffers) = match scratch {
            CursorScratch::Reader(buffers) => (Some(&buffers.scan), Some(&mut buffers.row)),
            CursorScratch::Statement => (None, None),
        };
        // A sequential scan reads the saved rows no resident version
        // shadows first, by row identity, then the resident rows by heap
        // position, as `CapturedRowScan::for_each_home_physically` does.
        if !source.saved_done {
            let mut members = state_arena
                .retained_slice_mut(source.members)
                .map_err(state_error)?;
            // The bounded walk can consume a tombstone or a shadowed saved row
            // without producing a visible row. Keep its progress and ask again.
            loop {
                crate::sql::query::check_timeout()?;
                let mut row = None;
                let complete = Storage::spill_merged_walk_bytes(
                    source.snapshot.roots(),
                    arena,
                    false,
                    decoded_columns,
                    true,
                    crate::storage::SpillOverlayMode::VisibleScan(&RowScanIds::Captured(&rows)),
                    Some(source.spill.resume(&mut members, scan_context, 1, u64::MAX)),
                    &mut |rowid, commit_lsn, representation| {
                        row = Some(CursorRow {
                            rowid,
                            version: crate::storage::RowVersion::committed(commit_lsn),
                            bytes: CursorRowBytes::Spilled(representation),
                        });
                        Ok(ControlFlow::Break(()))
                    },
                )?;
                source.saved_done = complete;
                if row.is_some() {
                    return Ok(row);
                }
                if complete {
                    break;
                }
            }
        }
        let order = state_arena
            .retained_slice_mut(source.order)
            .map_err(state_error)?;
        while source.resident < order.len() {
            let record = &mut rows[order[source.resident] as usize];
            source.snapshot.resolve_saved(record, source.commit)?;
            let Some(home) = source.snapshot.read_record(*record)? else {
                source.resident += 1;
                continue;
            };
            let version = home.snapshot().row_version();
            let copy = |bytes: &[u8]| {
                arena
                    .alloc_slice_copy(bytes)
                    .map(|bytes| &*bytes)
                    .map_err(cursor_capacity)
            };
            let bytes = match home.bytes {
                crate::storage::row_images::VisibleRowBytes::Heap(bytes) => {
                    CursorRowBytes::Heap(bytes)
                }
                crate::storage::row_images::VisibleRowBytes::Spilled(row) => {
                    CursorRowBytes::Spilled(SpilledRowRepresentation::Encoded(match row_buffers {
                        Some(ref mut buffers) => row.with_bytes_in(buffers, copy)?,
                        None => row.copy_bytes(arena)?,
                    }))
                }
            };
            let rowid = record.rowid;
            source.resident += 1;
            return Ok(Some(CursorRow {
                rowid,
                version,
                bytes,
            }));
        }
        source.done = true;
        Ok(None)
    }
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;
    use crate::sql::types::{ColType, Datum};
    use crate::storage::RowState;
    use crate::storage::tests::{make_def, test_budget, test_config};

    fn advance_test_cursor(
        query: &mut crate::sql::cursor::CursorQuery,
        storage: &Storage,
        txid: u32,
        observed_at: i64,
        work: &Arena,
        buffers: &mut RowCursorBuffers,
        responder: &mut crate::pg::respond::Responder<'_>,
    ) -> Result<bool, SqlError> {
        loop {
            let mark = work.mark();
            let result: Result<Option<bool>, SqlError> = (|| {
                if !query.prepare_row(storage, txid, observed_at, work, buffers)? {
                    return Ok(Some(false));
                }
                let invocations = crate::sql::query::RoutineInvocationState::new(
                    work,
                    crate::sql::query::RoutineExecution::StatementReplay,
                );
                invocations.begin_attempt();
                if !query.evaluate_predicate(storage, txid, work, None, Some(&invocations), work)? {
                    query.finish_row(false);
                    return Ok(None);
                }
                let skipped = query.skip_row();
                let mut projected = crate::mem::arena::ArenaList::new(work);
                for index in 0..query.items_len() {
                    let values = query.evaluate_item(
                        index,
                        storage,
                        txid,
                        work,
                        None,
                        Some(&invocations),
                        work,
                    )?;
                    for value in values {
                        projected
                            .push(*value)
                            .map_err(|_| crate::sql::eval::arena_full())?;
                    }
                }
                if !skipped {
                    crate::sql::query::emit_data_row(
                        storage,
                        txid,
                        work,
                        responder,
                        projected.as_slice(),
                    )
                    .map_err(|_| {
                        crate::sql_err!(
                            sqlstate::PROGRAM_LIMIT_EXCEEDED,
                            "test cursor result buffer is full"
                        )
                    })??;
                }
                query.finish_row(!skipped);
                Ok(Some(!skipped))
            })();
            // Results have been copied into the caller-owned typed buffer;
            // failed output keeps the pending physical row in CursorQuery.
            unsafe { work.rewind_to(mark) };
            if let Some(emitted) = result? {
                return Ok(emitted);
            }
        }
    }

    #[test]
    fn cursor_owned_query_retains_a_physical_plan_after_owner_and_storage_moves() {
        use crate::mem::FixedBuf;
        use crate::pg::respond::Responder;
        use crate::sql::cursor::CursorQuery;

        // Exercise real owners with minimal unused catalog capacity under
        // Miri's interpreter, including the required built-in text objects.
        let mut config = test_config();
        config.memtable_bytes = 256;
        config.max_tables = 2;
        config.row_overlay_slots = 2;
        config.txn_rows = 2;
        config.definition_image_slots = 4;
        config.table_metadata_bytes = 64 << 10;
        config.table_metadata_leases = 128;
        config.max_catalog_versions_per_object = 1;
        config.catalog_history_bytes = 4096;
        config.max_spill_generations_per_table = 1;
        config.max_views = 1;
        config.max_materialized_views = 1;
        config.max_routines = 1;
        config.max_casts = 1;
        config.max_operators = 1;
        config.max_operator_families = 1;
        config.max_operator_classes = 1;
        config.max_composites = 1;
        config.max_domains = 1;
        config.max_enums = 1;
        config.max_triggers = 1;
        config.max_policies = 1;
        config.max_publications = 1;
        config.max_text_search_objects = crate::storage::BUILTIN_TEXT_SEARCH_SLOTS;
        config.max_large_objects = 1;
        config.large_object_pages = 1;
        config.max_extended_statistics = 1;
        config.max_subscriptions = 1;
        config.max_foreign_data_wrappers = 1;
        config.max_foreign_servers = 1;
        config.max_user_mappings = 1;
        let mut budget = test_budget(&config);
        let mut storage = Storage::new(&config, &mut budget, 0).unwrap();
        let visibility = storage.nested_statement_snapshot(7);
        let table = storage
            .create_table(make_def(
                "retained_plan",
                &[
                    ("n", ColType::Int4, true),
                    ("payload", ColType::Text, false),
                ],
            ))
            .unwrap();
        for rowid in 1..=2 {
            let location = storage
                .heap
                .append_row(&[Datum::Int4(rowid as i32), Datum::Text("value")])
                .unwrap();
            storage.tables[table]
                .rows
                .insert(rowid, RowState::committed_only_at(location, 7))
                .unwrap();
        }
        let mut read_budget = Budget::new(RowCursorBuffers::allocation_bytes(&config) + (1 << 18));
        let mut query = CursorQuery::new(&mut read_budget, 1 << 16).unwrap();
        let work = Arena::new(&mut read_budget, "retained projection work", 1 << 16).unwrap();
        let mut buffers = RowCursorBuffers::new(&config, &mut read_budget).unwrap();
        let mut description =
            FixedBuf::new(&mut read_budget, "retained description", 1024).unwrap();
        let mut rows = FixedBuf::new(&mut read_budget, "retained rows", 1024).unwrap();
        let mut small_rows = FixedBuf::new(&mut read_budget, "small retained rows", 1).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            query
                .bind(
                    "SELECT n+0,payload FROM retained_plan WHERE n>0",
                    &[],
                    &[],
                    &[],
                    crate::sql::type_inputs::InputImage::Admitted,
                    crate::sql::type_input_plans::Owner::Backend,
                    |parser| crate::sql::type_inputs::validate_restored(parser, &storage, 0),
                    |statement, _| Ok(statement),
                )
                .unwrap();
            assert!(
                query
                    .prepare_source(
                        &storage,
                        0,
                        &mut Responder::for_cursor(
                            &mut description,
                            crate::pg::respond::CursorRowOutput::Save(&mut rows)
                        ),
                        crate::sql::query::RetainedUse::Cursor,
                        &work,
                    )
                    .unwrap()
            );
        });
        assert!(rows.readable().is_empty());
        let error = crate::mem::guard::forbid_alloc(|| {
            advance_test_cursor(
                &mut query,
                &storage,
                0,
                0,
                &work,
                &mut buffers,
                &mut Responder::for_cursor(
                    &mut description,
                    crate::pg::respond::CursorRowOutput::Save(&mut small_rows),
                ),
            )
        })
        .unwrap_err();
        assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        // The pending row must own its bytes across movement and another edit.
        let mut query = Box::new(query);
        let storage = Box::new(storage);
        // A retained plan must not borrow the Storage object or its movable heap.
        storage
            .create_table(make_def("another_relation", &[("n", ColType::Int4, true)]))
            .unwrap();
        for expected in 1..=2 {
            rows.clear();
            crate::mem::guard::forbid_alloc(|| {
                assert!(
                    advance_test_cursor(
                        &mut query,
                        &storage,
                        0,
                        0,
                        &work,
                        &mut buffers,
                        &mut Responder::for_cursor(
                            &mut description,
                            crate::pg::respond::CursorRowOutput::Save(&mut rows)
                        )
                    )
                    .unwrap()
                )
            });
            let bytes = rows.readable();
            let length = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
            assert_eq!(bytes.len(), length + 4);
            let mut decoded = [Datum::Null; 2];
            crate::sql::exec::decode_projected_row_into(&bytes[4..], &work, &mut decoded).unwrap();
            assert_eq!(decoded, [Datum::Int4(expected), Datum::Text("value")]);
        }
        assert!(
            !advance_test_cursor(
                &mut query,
                &storage,
                0,
                0,
                &work,
                &mut buffers,
                &mut Responder::for_cursor(
                    &mut description,
                    crate::pg::respond::CursorRowOutput::Save(&mut rows)
                )
            )
            .unwrap()
        );
        crate::mem::guard::forbid_alloc(|| query.clear());
        assert!(storage.heap.test_exclusive_write().is_ok());
        drop(visibility);
    }

    #[test]
    fn query_row_cursor_retains_unread_heap_rows_without_borrowing_storage() {
        let config = test_config();
        let mut budget = test_budget(&config);
        let mut storage = Storage::new(&config, &mut budget, 0).unwrap();
        let _visibility = storage.nested_statement_snapshot(7);
        let table = storage
            .create_table(make_def("row_cursor", &[("n", ColType::Int4, true)]))
            .unwrap();
        for rowid in 1..=3 {
            let location = storage
                .heap
                .append_row(&[Datum::Int4(rowid as i32)])
                .unwrap();
            storage.tables[table]
                .rows
                .insert(rowid, RowState::committed_only_at(location, 7))
                .unwrap();
        }
        let mut read_budget = Budget::new(RowCursorBuffers::allocation_bytes(&config) + 8192);
        let mut cursor = RowCursor::closed();
        let mut buffers = RowCursorBuffers::new(&config, &mut read_budget).unwrap();
        let mut arena = Arena::new(&mut read_budget, "row cursor output", 4096).unwrap();
        let metadata = Arena::new(&mut read_budget, "row cursor positions", 4096).unwrap();
        assert_eq!(read_budget.remaining(), 0);
        let mut tiny_budget = Budget::new(2);
        let tiny_metadata = Arena::new(&mut tiny_budget, "small cursor positions", 1).unwrap();
        let tiny_output = Arena::new(&mut tiny_budget, "small cursor output", 1).unwrap();
        assert_eq!(
            crate::mem::guard::forbid_alloc(|| cursor.open(&storage, table, 0, &tiny_metadata))
                .err()
                .unwrap()
                .sqlstate,
            sqlstate::PROGRAM_LIMIT_EXCEEDED
        );
        assert!(storage.heap.test_exclusive_write().is_ok());
        crate::mem::guard::forbid_alloc(|| cursor.open(&storage, table, 0, &metadata)).unwrap();
        let row = crate::mem::guard::forbid_alloc(|| {
            cursor.next(
                CursorScratch::Reader(&mut buffers),
                &metadata,
                &tiny_output,
                None,
            )
        })
        .unwrap()
        .unwrap();
        assert_eq!(row.rowid, 1);
        assert_eq!(
            tiny_output.used(),
            0,
            "resident bytes already have an immutable owner"
        );
        drop(row);
        cursor.rewind(&metadata).unwrap();
        storage.commit_drop(table);
        let replacement = storage
            .create_table(make_def("replacement", &[("n", ColType::Int4, true)]))
            .unwrap();
        assert_eq!(replacement, table);
        for expected in 1..=3 {
            arena.reset();
            let row = crate::mem::guard::forbid_alloc(|| {
                cursor.next(CursorScratch::Reader(&mut buffers), &metadata, &arena, None)
            })
            .unwrap()
            .unwrap();
            assert_eq!(row.rowid, expected);
            let SpilledRowRepresentation::Encoded(bytes) = row.representation() else {
                panic!("heap row")
            };
            let mut values = [Datum::Null];
            super::super::super::rowenc::decode(bytes, &[ColType::Int4], &mut values).unwrap();
            assert_eq!(values[0], Datum::Int4(expected as i32));
        }
        assert!(
            crate::mem::guard::forbid_alloc(|| cursor.next(
                CursorScratch::Reader(&mut buffers),
                &metadata,
                &arena,
                None
            ))
            .unwrap()
            .is_none()
        );
        assert!(
            cursor
                .next(CursorScratch::Reader(&mut buffers), &metadata, &arena, None)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            crate::mem::guard::forbid_alloc(|| cursor.next(
                CursorScratch::Reader(&mut buffers),
                &tiny_metadata,
                &arena,
                None
            ))
            .err()
            .unwrap()
            .sqlstate,
            sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE
        );
        cursor.rewind(&metadata).unwrap();
        assert_eq!(
            cursor
                .next(CursorScratch::Reader(&mut buffers), &metadata, &arena, None)
                .unwrap()
                .unwrap()
                .rowid,
            1
        );
        cursor.close();
        assert!(storage.heap.test_exclusive_write().is_ok());
        assert_eq!(
            cursor
                .next(CursorScratch::Reader(&mut buffers), &metadata, &arena, None)
                .err()
                .unwrap()
                .sqlstate,
            sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE
        );
    }
}
