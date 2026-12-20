//! The scan node of a plan PostgreSQL's join search chose: one plain table
//! read by its chosen sequential, index, index-only or bitmap heap path, a
//! row at a time.
//!
//! The node keeps everything its scan needs between rows in its own record:
//! the sequential scan's [`RowCursor`], or the path's candidates in their
//! scan order with the [`CandidateCursor`] reading them, the scan's filter,
//! the chosen path's `EXPLAIN ANALYZE` counts and the rows a `LIMIT` still
//! takes. A storage wait, while the candidates are found or while a row is
//! read, returns to the caller with that state intact; the same call resumes
//! it without counting anything twice. A rescan finds the candidates again
//! for the new outer row and reuses the node's storage for them.
//!
//! The node holds no `Storage` reference: every call takes the storage it
//! reads, so a retained reader that keeps the node between calls borrows
//! none. An index's statistics counter is captured for each read only.

use super::*;
use crate::mem::arena::ArenaMark;
use crate::storage::{CandidateCursor, Candidates, CursorScratch, RowCursor};

/// The candidates of an index, index-only or bitmap path, in its order.
/// They live in the statement arena's persistent tail, which front rewinds
/// never reclaim; a rescan reuses them and grows them geometrically, so
/// rescans hold at most twice the most candidates any one execution found.
struct CandidateRows<'a> {
    cursor: CandidateCursor,
    /// The table the candidates were selected from.
    relation: crate::storage::SelectedRelation,
    rowids: &'a mut [u64],
    len: usize,
    /// The index whose statistics each row read counts in, captured
    /// again for each read.
    index: Option<crate::storage::IndexStatisticsTicket>,
}

/// Where the rows of the running execution come from.
#[derive(Clone, Copy)]
enum Rows {
    /// Before the first execution.
    None,
    /// The table's rows in a sequential scan's order.
    Sequential,
    Candidates,
    /// A condition that reads no column of the table is false: nothing is
    /// read.
    Empty,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// The next call finds the execution's rows: the first call after
    /// [`PathScan::rescan`], or a call after that one waited.
    Opening,
    Reading,
    /// The execution returned its last row.
    Done,
}

#[derive(Clone, Copy)]
struct CursorPosition {
    state: State,
    remaining: Option<u64>,
    candidate: Option<CandidateCursor>,
}

/// Positions within an unparameterized cursor's fixed candidate list, or
/// within the sequential scan used by a single-row path.
pub(crate) struct PathScanCheckpoints<'a> {
    positions: &'a mut [CursorPosition],
    sequential: Option<crate::storage::RowCursorCheckpoints<'a>>,
}

#[derive(Clone, Copy)]
enum ReadPosition<'a> {
    Unopened,
    Empty,
    Sequential(crate::storage::RowCursorBookmark<'a>),
    Candidates {
        cursor: CandidateCursor,
        relation: crate::storage::SelectedRelation,
        index: Option<crate::storage::IndexStatisticsTicket>,
        len: usize,
        /// A parameterized scan can replace its list at every outer row.
        rowids: Option<&'a [u64]>,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct PathBookmark<'a> {
    input: ReadPosition<'a>,
    state: State,
    remaining: Option<u64>,
}

/// The nodes one execution counts in under `EXPLAIN ANALYZE`, open while it
/// runs.
#[allow(dead_code, reason = "the loops end when dropped")]
struct ExecutionLoops<'a>(instrument::Loop, instrument::Loop, instrument::Loops<'a>);

/// The scan of one plain table by its chosen path.
pub(crate) struct PathScan<'a> {
    txid: u32,
    slot: usize,
    scope: QueryScope<'a>,
    path: super::super::index_paths::ScanPath<'a>,
    /// The scan's condition as planned, whose constant parts decide whether
    /// it reads anything.
    condition: Option<&'a Expr<'a>>,
    /// The condition each row is checked by: simplified, folded and ordered
    /// by cost once.
    filter: Option<&'a Expr<'a>>,
    schema: &'a [ColType],
    /// The current row's values and its identity, valid until the next call.
    values: &'a mut [Datum<'a>],
    rowid: [Option<u64>; 1],
    sequential: Option<RowCursor>,
    candidates: Option<CandidateRows<'a>>,
    index_keys: Option<super::super::index_paths::KeyReader<'a>>,
    /// A LATERAL subquery keeps the index chosen for its own query level.
    lateral_index: bool,
    ordering: Option<IndexScanKeys>,
    /// The caller keeps this scan's open state across a storage wait.
    retain_open: bool,
    rows: Rows,
    state: State,
    /// A row read successfully whose qualification may still be waiting.
    input_mark: Option<ArenaMark>,
    /// The rows a `LIMIT` above an ordered path still takes in this
    /// execution.
    remaining: Option<u64>,
    counts: Option<ChosenScanCounts>,
    scan_node: instrument::Node,
    bitmap_node: instrument::Node,
    tree_nodes: &'a [instrument::Node],
    loops: Option<ExecutionLoops<'a>>,
    /// The rows the scan's `Filter` removed since [`Self::take_removed`]
    /// last read them, counted as its node counts them.
    removed: core::cell::Cell<u64>,
}

/// The written columns a path scan must check permissions for. Its physical
/// read of an entire row can include columns the statement never observes.
pub(crate) enum PathReadColumns<'a> {
    All,
    Selected(ColumnSet),
    Lateral(&'a Select<'a>),
}

impl<'a> PathScan<'a> {
    /// Opens the input of a planned LATERAL subquery. The enclosing node
    /// projects its qualified rows and applies its bounds.
    pub(crate) fn lateral(
        storage: &Storage,
        txid: u32,
        select: &'a Select<'a>,
        path: super::super::index_paths::join_query::LateralScanPath<'a>,
        arena: &'a Arena,
        hooks: &EvalHooks<'_, 'a>,
    ) -> Result<Self, SqlError> {
        use super::super::index_paths::{ScanKind, ScanPath, SortKind};

        let path = match path {
            super::super::index_paths::join_query::LateralScanPath::Indexed(path) => *path,
            super::super::index_paths::join_query::LateralScanPath::Sequential => ScanPath {
                kind: ScanKind::Seq,
                index_oid: 0,
                index_name: crate::util::StackStr::new(),
                keys: &[],
                conditions: &[],
                predicate: &[],
                bitmap: &[],
                recheck: &[],
                absorbed: &[],
                rows: 0.0,
                width: 0,
                startup_cost: 0.0,
                total_cost: 0.0,
                backward: false,
                sort: SortKind::None,
                deduplicated: false,
                stop_after: None,
                single_row: false,
                sort_cost: None,
                limit_cost: None,
                grouped: None,
            },
        };
        let mut scan = Self::new(
            storage,
            txid,
            select.from.as_ref().expect("planned LATERAL source"),
            select.where_clause,
            path,
            arena,
            &[],
            hooks,
            PathReadColumns::Lateral(select),
        )?;
        scan.lateral_index = path.kind != ScanKind::Seq;
        scan.retain_open_on_wait();
        Ok(scan)
    }

    /// The rows the scan's `Filter` removed since the last call.
    pub(crate) fn take_removed(&self) -> u64 {
        self.removed.replace(0)
    }

    /// The scan of `from`, a plain table, by `path` under `condition`.
    /// Its nodes count in the current `EXPLAIN ANALYZE` block. The first
    /// call to [`Self::next`] after [`Self::rescan`] starts an execution.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        storage: &Storage,
        txid: u32,
        from: &'a FromClause<'a>,
        condition: Option<&'a Expr<'a>>,
        path: super::super::index_paths::ScanPath<'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        hooks: &EvalHooks<'_, 'a>,
        read_columns: PathReadColumns<'a>,
    ) -> Result<Self, SqlError> {
        let scope = QueryScope::resolve_exec(
            storage,
            from,
            condition,
            txid,
            arena,
            params,
            hooks.sequences,
        )?;
        if scope.n != 1 || scope.slots[0] == usize::MAX || scope.derived[0].is_some() {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a chosen scan path reads one table"
            ));
        }
        let demand = match read_columns {
            PathReadColumns::All => PaxReadDemand::full_row(PaxFullRowReason::WildcardProjection),
            PathReadColumns::Selected(columns) => PaxReadDemand::for_path_columns(columns),
            PathReadColumns::Lateral(select) => super::super::streaming_pax_columns_ordered(
                &scope,
                from,
                select.items,
                condition,
                select.order_by,
            ),
        };
        admit_sources(storage, &scope, txid, demand)?;
        validate_materialized_view_reads(storage, &scope, condition, arena, txid)?;
        let filter = match condition {
            Some(condition) => {
                let simplified = simplify_qual(condition, arena)?;
                let simplified =
                    super::super::plan::fold_catalog_inputs(simplified, arena, params, hooks)?;
                Some(reorder_qual(
                    fold_null(simplified, &scope, arena)?,
                    &scope,
                    storage,
                    txid,
                    arena,
                )?)
            }
            None => None,
        };
        let slot = scope.slots[0];
        let definition = scope.defs.stored(0).expect("a chosen path scans a table");
        let mut schema = [ColType::Bool; MAX_COLUMNS];
        let n_columns = definition.schema(&mut schema);
        let schema = arena
            .alloc_slice_copy(&schema[..n_columns])
            .map_err(|_| arena_full())?;
        let values = arena
            .alloc_slice_with(scope.stored_width(0).max(n_columns), |_| Datum::Null)
            .map_err(|_| arena_full())?;
        use super::super::index_paths::ScanKind;
        let index_keys = matches!(path.kind, ScanKind::Index | ScanKind::IndexOnly)
            .then(|| {
                super::super::index_paths::KeyReader::new(
                    storage,
                    txid,
                    slot,
                    path.index_name.as_str(),
                    path.keys,
                    arena,
                )
            })
            .transpose()?;
        let (scan_node, bitmap_node, tree_nodes, counts) = if instrument::active() {
            let scan_node = instrument::node(instrument::Role::Scan(0));
            let bitmap_node = if path.kind == ScanKind::Bitmap {
                instrument::node(instrument::Role::BitmapIndex(0))
            } else {
                instrument::Node::NONE
            };
            // A bitmap tree counts each of its nodes.
            let tree_nodes: &'a [instrument::Node] = if path.bitmap.len() > 1 {
                arena
                    .alloc_slice_with(path.bitmap.len(), |at| {
                        instrument::node(instrument::Role::BitmapNode(
                            u16::try_from(at).unwrap_or(u16::MAX),
                        ))
                    })
                    .map_err(|_| arena_full())?
            } else {
                &[]
            };
            let counts = chosen_scan_counts(
                storage,
                txid,
                slot,
                &path,
                scan_node,
                bitmap_node,
                tree_nodes,
            );
            (scan_node, bitmap_node, tree_nodes, Some(counts))
        } else {
            (
                instrument::Node::NONE,
                instrument::Node::NONE,
                &[][..],
                None,
            )
        };
        Ok(Self {
            txid,
            slot,
            scope,
            path,
            condition,
            filter,
            schema,
            values,
            rowid: [None],
            sequential: None,
            candidates: None,
            index_keys,
            lateral_index: false,
            ordering: None,
            retain_open: false,
            rows: Rows::None,
            state: State::Done,
            input_mark: None,
            remaining: None,
            counts,
            scan_node,
            bitmap_node,
            tree_nodes,
            loops: None,
            removed: core::cell::Cell::new(0),
        })
    }

    pub(crate) fn retain_open_on_wait(&mut self) {
        self.retain_open = true;
    }

    /// Ends the running execution; the next call to [`Self::next`] starts
    /// another, for the outer row its caller passes then.
    pub(crate) fn rescan(&mut self) {
        self.loops = None;
        self.ordering = None;
        self.state = State::Opening;
        self.input_mark = None;
    }

    /// Rewinds a cursor's unparameterized path under its opening snapshot.
    /// Its candidate list and order were decided at the first read.
    pub(crate) fn rewind_cursor(&mut self, state: &Arena) -> Result<(), SqlError> {
        debug_assert!(self.input_mark.is_none() && self.ordering.is_none());
        match self.rows {
            Rows::Sequential => self
                .sequential
                .as_mut()
                .expect("sequential cursor")
                .rewind(state)?,
            Rows::Candidates => self
                .candidates
                .as_mut()
                .expect("cursor candidates")
                .cursor
                .rewind(),
            Rows::None | Rows::Empty => return Ok(()),
        }
        self.remaining = self.path.stop_after.filter(|&rows| rows > 0);
        self.state = State::Reading;
        Ok(())
    }

    pub(crate) fn checkpoint_storage<'p>(
        &self,
        state: &Arena,
        arena: &'p Arena,
        count: usize,
    ) -> Result<PathScanCheckpoints<'p>, SqlError> {
        let sequential = self
            .sequential
            .as_ref()
            .map(|cursor| cursor.checkpoint_storage(state, arena, count))
            .transpose()?;
        let positions = arena
            .alloc_slice_with(count, |_| CursorPosition {
                state: State::Opening,
                remaining: None,
                candidate: None,
            })
            .map_err(|_| arena_full())?;
        Ok(PathScanCheckpoints {
            positions,
            sequential,
        })
    }

    pub(crate) fn save_cursor_position(
        &self,
        state: &Arena,
        saved: &mut PathScanCheckpoints<'_>,
        index: usize,
    ) -> Result<(), SqlError> {
        debug_assert!(self.input_mark.is_none() && self.ordering.is_none());
        let candidate = match self.rows {
            Rows::Sequential => {
                self.sequential
                    .as_ref()
                    .expect("sequential cursor")
                    .save_position(
                        state,
                        saved
                            .sequential
                            .as_mut()
                            .expect("sequential cursor positions"),
                        index,
                    )?;
                None
            }
            Rows::Candidates => Some(self.candidates.as_ref().expect("cursor candidates").cursor),
            Rows::None | Rows::Empty => None,
        };
        saved.positions[index] = CursorPosition {
            state: self.state,
            remaining: self.remaining,
            candidate,
        };
        Ok(())
    }

    pub(crate) fn restore_cursor_position(
        &mut self,
        state: &Arena,
        saved: &PathScanCheckpoints<'_>,
        index: usize,
    ) -> Result<(), SqlError> {
        debug_assert!(self.input_mark.is_none() && self.ordering.is_none());
        let position = saved.positions[index];
        match self.rows {
            Rows::Sequential => self
                .sequential
                .as_mut()
                .expect("sequential cursor")
                .restore_position(
                    state,
                    saved
                        .sequential
                        .as_ref()
                        .expect("sequential cursor positions"),
                    index,
                )?,
            Rows::Candidates => {
                self.candidates.as_mut().expect("cursor candidates").cursor =
                    position.candidate.expect("saved candidate position");
            }
            Rows::None | Rows::Empty => {}
        }
        self.state = position.state;
        self.remaining = position.remaining;
        Ok(())
    }

    pub(crate) fn bookmark<'p>(
        &self,
        state: &Arena,
        arena: &'p Arena,
        parameterized: bool,
    ) -> Result<PathBookmark<'p>, SqlError> {
        debug_assert!(self.input_mark.is_none() && self.ordering.is_none());
        let input = match (self.state, self.rows) {
            (State::Opening, _) | (_, Rows::None) => ReadPosition::Unopened,
            (_, Rows::Empty) => ReadPosition::Empty,
            (_, Rows::Sequential) => ReadPosition::Sequential(
                self.sequential
                    .as_ref()
                    .expect("sequential scan")
                    .bookmark(state, arena)?,
            ),
            (_, Rows::Candidates) => {
                let rows = self.candidates.as_ref().expect("scan candidates");
                let rowids = if parameterized {
                    Some(
                        &*arena
                            .alloc_slice_copy(&rows.rowids[..rows.len])
                            .map_err(|_| arena_full())?,
                    )
                } else {
                    None
                };
                ReadPosition::Candidates {
                    cursor: rows.cursor,
                    relation: rows.relation,
                    index: rows.index,
                    len: rows.len,
                    rowids,
                }
            }
        };
        Ok(PathBookmark {
            input,
            state: self.state,
            remaining: self.remaining,
        })
    }

    pub(crate) fn restore_bookmark(
        &mut self,
        state: &Arena,
        position: PathBookmark<'_>,
    ) -> Result<(), SqlError> {
        debug_assert!(self.input_mark.is_none() && self.ordering.is_none());
        self.rows = match position.input {
            ReadPosition::Unopened => Rows::None,
            ReadPosition::Empty => Rows::Empty,
            ReadPosition::Sequential(bookmark) => {
                self.sequential
                    .as_mut()
                    .expect("sequential scan")
                    .restore_bookmark(state, bookmark)?;
                Rows::Sequential
            }
            ReadPosition::Candidates {
                cursor,
                relation,
                index,
                len,
                rowids,
            } => {
                let rows = self.candidates.as_mut().expect("scan candidates");
                if let Some(rowids) = rowids {
                    rows.rowids[..len].copy_from_slice(rowids);
                } else {
                    debug_assert_eq!(rows.len, len);
                }
                rows.cursor = cursor;
                rows.relation = relation;
                rows.index = index;
                rows.len = len;
                Rows::Candidates
            }
        };
        self.state = position.state;
        self.remaining = position.remaining;
        Ok(())
    }

    pub(crate) fn has_input(&self) -> bool {
        self.input_mark.is_some()
    }

    /// Ends the running execution where it is, as a node above that stops
    /// reading it does.
    pub(crate) fn stop(&mut self) {
        self.loops = None;
        self.ordering = None;
        self.state = State::Done;
        self.input_mark = None;
    }

    /// The current row, as a one-table joined row.
    pub(crate) fn row(&self, arena: &'a Arena) -> JoinRow<'_, 'a, 'a> {
        JoinRow {
            scope: &self.scope,
            values: JoinRowValues::Flat {
                values: self.values,
                offsets: &[0],
                present: &[],
            },
            rowids: &self.rowid,
            visible: 1,
            arena,
        }
    }

    /// The current row's values.
    pub(crate) fn values(&self) -> &[Datum<'a>] {
        &self.values[..self.scope.stored_width(0)]
    }

    /// The row identity of the current row.
    pub(crate) fn rowid(&self) -> Option<u64> {
        self.rowid[0]
    }

    /// Moves to the next row of the execution that passes the scan's
    /// condition; `Ok(false)` at its end. `outer` holds the values of the
    /// outer relations the condition reads, the same for every call of one
    /// execution. A failed call, a storage wait among them, keeps the
    /// execution's position: the same call resumes it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn next(
        &mut self,
        storage: &Storage,
        mut scratch: CursorScratch<'_>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        hooks: &EvalHooks<'_, 'a>,
        outer: Option<&dyn ColumnLookup<'a>>,
    ) -> Result<bool, SqlError> {
        if self.state == State::Opening {
            self.open(storage, arena, params, hooks, outer)?;
        }
        self.order_candidates(storage, arena)?;
        loop {
            if self.state == State::Done {
                self.loops = None;
                return Ok(false);
            }
            if self.input_mark.is_none() {
                let mark = arena.mark();
                match self.read_row(storage, &mut scratch, arena) {
                    Ok(true) => self.input_mark = Some(mark),
                    other => {
                        // SAFETY: the failed or exhausted read returned no input.
                        unsafe { arena.rewind_to(mark) };
                        other?;
                        self.state = State::Done;
                        continue;
                    }
                }
            }
            let qualification = arena.mark();
            let passed = self.check(arena, params, hooks, outer);
            // SAFETY: the row predates the mark and the result owns only a flag.
            unsafe { arena.rewind_to(qualification) };
            let passed = passed?;
            let mark = self.input_mark.take().expect("read row stayed pending");
            if !passed {
                // SAFETY: the rejected row's values are overwritten by the
                // next row before anything reads them.
                unsafe { arena.rewind_to(mark) };
                continue;
            }
            // An ordered scan under a `LIMIT` ends with the limit's rows.
            match self.remaining {
                Some(1) => self.state = State::Done,
                Some(rows) => self.remaining = Some(rows - 1),
                None => {}
            }
            return Ok(true);
        }
    }

    /// Finds the execution's rows. A wait leaves the node opening, its
    /// loops started and nothing counted twice.
    pub(crate) fn open(
        &mut self,
        storage: &Storage,
        arena: &'a Arena,
        params: &[Datum<'a>],
        hooks: &EvalHooks<'_, 'a>,
        outer: Option<&dyn ColumnLookup<'a>>,
    ) -> Result<(), SqlError> {
        if self.loops.is_none() {
            if !one_time_filter_passes(self.condition, &self.scope, arena, params, hooks, outer)? {
                self.rows = Rows::Empty;
                self.state = State::Done;
                return Ok(());
            }
            self.loops = Some(ExecutionLoops(
                self.scan_node.start(),
                self.bitmap_node.start(),
                instrument::Loops::start(self.tree_nodes),
            ));
        }
        let mark = arena.mark();
        let found = {
            // Until the candidate identities are saved, a range probe starts
            // over on a wait. Retain its download history even in a stream.
            let rereads =
                if self.retain_open && self.path.kind != super::super::index_paths::ScanKind::Seq {
                    storage.block_rereads()
                } else {
                    None
                };
            let found = self.find_rows(storage, arena, params, hooks, outer);
            if found.is_ok()
                && let Some(rereads) = rereads
            {
                rereads.finished();
            }
            found
        };
        // SAFETY: the candidates are copied into the node's tail storage;
        // nothing else the search allocated is kept.
        unsafe { arena.rewind_to(mark) };
        let rows = found?;
        if let Rows::Sequential = rows {
            self.sequential
                .as_mut()
                .expect("a sequential execution opened its cursor")
                .rewind(arena)?;
        }
        self.rows = rows;
        self.remaining = self.path.stop_after.filter(|&rows| rows > 0);
        self.state = State::Reading;
        Ok(())
    }

    /// Where the execution's rows come from, as the general executor's scan
    /// of the path decides it. The scan is recorded in the table's
    /// statistics once nothing can wait any more.
    fn find_rows(
        &mut self,
        storage: &Storage,
        arena: &'a Arena,
        params: &[Datum<'a>],
        hooks: &EvalHooks<'_, 'a>,
        outer: Option<&dyn ColumnLookup<'a>>,
    ) -> Result<Rows, SqlError> {
        use super::super::index_paths::ScanKind;
        let (txid, slot) = (self.txid, self.slot);
        // The rows an index finds for the outer row's keys, a superset the
        // condition filters. `EXPLAIN ANALYZE` counts the path's own reads:
        // the rows an index finds for the path's own index conditions,
        // every row they reach among them.
        let access = if self.path.kind == ScanKind::Seq {
            None
        } else if instrument::active() && !self.lateral_index {
            match path_index_conditions(&self.path, arena)? {
                Some(conditions) => indexed_candidates(
                    storage,
                    &self.scope,
                    txid,
                    Some(conditions),
                    arena,
                    params,
                    hooks,
                    outer,
                    None,
                )?
                .map(IndexedCandidates::unordered),
                None => None,
            }
        } else {
            indexed_candidates(
                storage,
                &self.scope,
                txid,
                self.filter,
                arena,
                params,
                hooks,
                outer,
                self.lateral_index.then_some(self.path.index_name.as_str()),
            )?
            .map(IndexedCandidates::unordered)
        };
        // A sequential path, or a single row whose order nothing decides,
        // streams saved rows in physical order.
        if self.path.kind == ScanKind::Seq
            || access.is_none() && self.path.single_row && storage.spill_generation_count(slot) != 0
        {
            if self.sequential.is_none() {
                let mut cursor = RowCursor::closed();
                cursor.open(storage, slot, txid, arena)?;
                self.sequential = Some(cursor);
            }
            self.sequential
                .as_ref()
                .expect("opened sequential scan")
                .selected_relation()
                .record_scan(storage, txid, crate::sql::datetime::now_micros())?;
            return Ok(Rows::Sequential);
        }
        // The candidates the snapshot sees, by row identity: rows an index
        // condition reaches go in identity order, as its index entries keep
        // an updated row's first position.
        let count = match &access {
            Some(access) => access.rowids.len(),
            None => storage.visible_row_count(slot, txid)?,
        };
        let found = arena
            .alloc_slice_with(count, |_| 0u64)
            .map_err(|_| arena_full())?;
        let mut fill = 0usize;
        match &access {
            Some(access) => {
                for &rowid in access.rowids {
                    let Some(state) = storage.row_state(slot, rowid)? else {
                        continue;
                    };
                    if storage
                        .visible_row_home(slot, rowid, state, txid)?
                        .is_some()
                    {
                        found[fill] = rowid;
                        fill += 1;
                    }
                }
            }
            None => storage.for_each_row_state(slot, &mut |rowid, state| {
                if storage
                    .visible_row_home(slot, rowid, state, txid)?
                    .is_some()
                {
                    let cell = found.get_mut(fill).ok_or_else(|| {
                        sql_err!(sqlstate::INTERNAL_ERROR, "scan row count changed")
                    })?;
                    *cell = rowid;
                    fill += 1;
                }
                Ok(core::ops::ControlFlow::Continue(()))
            })?,
        }
        let found = &mut found[..fill];
        found.sort_unstable();
        let ordering = self
            .index_keys
            .as_ref()
            .filter(|_| fill > 0)
            .map(|_| IndexScanKeys::new(storage, fill))
            .transpose()?;
        let selected = storage.select_relation(slot);
        let rows = self.candidates.get_or_insert_with(|| CandidateRows {
            cursor: CandidateCursor::open(storage, slot, txid),
            relation: selected,
            rowids: &mut [],
            len: 0,
            index: None,
        });
        if fill > rows.rowids.len() {
            rows.rowids = arena
                .alloc_persistent_slice_with(fill.max(rows.rowids.len() * 2), |_| 0u64)
                .map_err(|_| arena_full())?;
        }
        // An unqualified ordered path visits the entire chosen index. The
        // candidate search only reports index statistics for range probes.
        let (statistics, index_entries) = match &access {
            Some(access) => (Some(access.statistics(storage)?), access.index_entries),
            None if self.condition.is_none() && self.index_keys.is_some() => (
                Some(storage.capture_index_statistics(txid, slot, self.path.index_oid)?),
                fill,
            ),
            None => (None, 0),
        };
        if access.as_ref().is_none_or(|access| access.scan_executed) {
            storage.record_relation_scan(
                txid,
                selected,
                statistics.as_ref(),
                index_entries,
                crate::sql::datetime::now_micros(),
            )?;
        }
        rows.rowids[..fill].copy_from_slice(found);
        rows.len = fill;
        rows.index = statistics.as_ref().map(|statistics| statistics.ticket());
        rows.cursor = CandidateCursor::open(storage, slot, txid);
        rows.relation = selected;
        self.ordering = ordering;
        Ok(Rows::Candidates)
    }

    /// Reads only the remaining keys after a wait. The candidate cursor
    /// keeps the snapshot and stays at the start while its order is built.
    fn order_candidates(&mut self, storage: &Storage, arena: &'a Arena) -> Result<(), SqlError> {
        let Some(ordering) = &mut self.ordering else {
            return Ok(());
        };
        let rows = self.candidates.as_mut().expect("ordering index candidates");
        let reader = self.index_keys.as_ref().expect("index keys");
        let definition = self
            .scope
            .defs
            .stored(0)
            .expect("a chosen path scans a table");
        while ordering.len() < rows.len {
            ordering.read(
                storage,
                self.txid,
                definition,
                self.schema,
                &self.path,
                reader,
                arena,
                |position| {
                    rows.cursor
                        .read_visible(storage, arena, rows.rowids[position])?
                        .ok_or_else(|| {
                            sql_err!(sqlstate::INTERNAL_ERROR, "scan candidate vanished")
                        })
                },
            )?;
        }
        let mark = arena.mark();
        let reordered = (|| {
            let order = ordering.permutation(storage, self.txid, &self.scope, &self.path, arena)?;
            let original = arena
                .alloc_slice_copy(&rows.rowids[..rows.len])
                .map_err(|_| arena_full())?;
            for (rowid, &from) in rows.rowids[..rows.len].iter_mut().zip(order) {
                *rowid = original[from];
            }
            Ok::<_, SqlError>(())
        })();
        // SAFETY: the scan keeps only the reordered identities.
        unsafe { arena.rewind_to(mark) };
        reordered?;
        self.ordering = None;
        Ok(())
    }

    /// Reads the execution's next row into the node's values; `Ok(false)`
    /// once none is left.
    fn read_row(
        &mut self,
        storage: &Storage,
        scratch: &mut CursorScratch<'_>,
        arena: &'a Arena,
    ) -> Result<bool, SqlError> {
        let txid = self.txid;
        let (rowid, representation) = match self.rows {
            Rows::Sequential => {
                let cursor = self
                    .sequential
                    .as_mut()
                    .expect("a sequential execution opened its cursor");
                let Some(row) = cursor.next(scratch.reborrow(), arena, arena, None)? else {
                    return Ok(false);
                };
                cursor.selected_relation().record_tuple(storage, txid)?;
                (row.rowid, row.into_representation(arena)?)
            }
            Rows::Candidates => {
                let rows = self
                    .candidates
                    .as_mut()
                    .expect("a candidate execution holds its candidates");
                let Some(row) = rows.cursor.next(
                    storage,
                    arena,
                    Candidates::Rowids(&rows.rowids[..rows.len]),
                )?
                else {
                    return Ok(false);
                };
                let statistics = rows
                    .index
                    .map(|ticket| storage.recapture_index_statistics(ticket))
                    .transpose()?;
                storage.record_relation_tuple_read(txid, rows.relation, statistics.as_ref())?;
                (
                    row.rowid,
                    crate::storage::SpilledRowRepresentation::Encoded(row.bytes),
                )
            }
            Rows::None | Rows::Empty => return Ok(false),
        };
        let n_columns = self.schema.len();
        match representation {
            crate::storage::SpilledRowRepresentation::Encoded(bytes) => {
                rowenc::decode(bytes, self.schema, &mut self.values[..n_columns])?;
            }
            crate::storage::SpilledRowRepresentation::Values(values) => {
                let len = values.values.len().min(n_columns);
                self.values[..len].copy_from_slice(&values.values[..len]);
            }
        }
        refresh_catalog_object_names(storage, txid, &mut self.values[..n_columns], arena)?;
        self.rowid = [Some(rowid)];
        Ok(true)
    }

    /// Whether the current row passes the scan's condition, counting it as
    /// the chosen path and the scan's `Filter` do.
    fn check(
        &self,
        arena: &'a Arena,
        params: &[Datum<'a>],
        hooks: &EvalHooks<'_, 'a>,
        outer: Option<&dyn ColumnLookup<'a>>,
    ) -> Result<bool, SqlError> {
        let row = self.row(arena);
        let chained = Chained { inner: &row, outer };
        if let Some(filter) = self.filter
            && !where_passes(filter, arena, params, &chained, hooks)?
        {
            if chosen_path_reaches(self.counts, false, arena, params, &chained, hooks)? {
                self.scan_node.filtered();
                self.removed.set(self.removed.get() + 1);
            }
            return Ok(false);
        }
        chosen_path_reaches(self.counts, true, arena, params, &chained, hooks)?;
        self.scan_node.row();
        Ok(true)
    }
}
