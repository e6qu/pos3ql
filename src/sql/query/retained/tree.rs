//! The retained plan tree: nodes that each produce one row at a time and
//! keep their position between rows, so a wait anywhere returns to the
//! driver with every node's state intact and the same call resumes.
//!
//! A plan holds one leaf and up to one sort or grouping. The fixed control
//! state lives in the reader, and variable-size input positions live in its
//! arena. Sorts and groupings keep their rows in `plan_build_bytes` leases.
//!
//! Every node implements the same steps: [`PlanTree::advance`] moves to the
//! next row (`Ok(false)` at the end), the current row is read through
//! [`PlanTree::with_row`], and [`PlanTree::release`] drops it once the
//! driver has finished with it. A filter, projection or limit at the top of
//! the chain is run by the statement driver itself, so a routine call there
//! hands off on its row; a filter under a sort or grouping runs as that
//! node reads its input.

use super::super::instrument::{self, Role};
use super::*;
use crate::sql::cursor::CheckpointStorage;

/// One table position, literal list, generator call or FROM-less row, and
/// its current row.
pub(super) struct ScanNode<'a> {
    pub(super) source: RetainedSource<'a>,
    pub(super) pending: Option<PendingRow<'a>>,
    /// The source columns the query reads; `None` decodes all of them.
    pub(super) decoded_columns: Option<&'a [bool; MAX_COLUMNS]>,
    /// Optional workspace shared by the branches of a pulled query.
    pub(super) input_rows: Option<&'a Arena>,
    pub(super) checkpoints: super::checkpoint::InputCheckpoints<'a>,
}

impl<'a> ScanNode<'a> {
    pub(super) fn new(
        source: RetainedSource<'a>,
        decoded_columns: Option<&'a [bool; MAX_COLUMNS]>,
    ) -> Self {
        Self {
            source,
            pending: None,
            decoded_columns,
            input_rows: None,
            checkpoints: super::checkpoint::InputCheckpoints::Unstarted,
        }
    }

    /// Reads the next row into `state_arena` unless one is pending.
    /// `Ok(false)` is the end of the source. A failed read keeps the source
    /// position and releases its scratch bytes.
    pub(super) fn read(
        &mut self,
        storage: &Storage,
        sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
        state_arena: &'a Arena,
        scratch: CursorScratch<'_>,
    ) -> Result<bool, SqlError> {
        if self.pending.is_some() {
            return Ok(true);
        }
        let input_rows = self.input_rows.unwrap_or(state_arena);
        let mark = input_rows.mark();
        let row = match (&mut self.source, self.input_rows) {
            (RetainedSource::Physical(cursor), Some(input_rows)) => cursor
                .next(scratch, state_arena, input_rows, self.decoded_columns)
                .map(|row| row.map(RetainedRow::Physical)),
            (source, _) => next_source_row(
                source,
                storage,
                sequences,
                state_arena,
                scratch,
                self.decoded_columns,
            ),
        };
        match row {
            Ok(Some(row)) => {
                self.pending = Some(PendingRow {
                    row,
                    mark,
                    counted: false,
                    saved: None,
                });
                Ok(true)
            }
            result => {
                // SAFETY: nothing borrows the bytes of a row not returned.
                unsafe { input_rows.rewind_to(mark) };
                result.map(|_| false)
            }
        }
    }

    /// Drops the current row and its bytes. The caller has dropped every
    /// evaluation value of the row.
    pub(super) fn release(&mut self, state_arena: &Arena) {
        if let Some(pending) = self.pending.take() {
            // SAFETY: rows nest in the arena; this is the latest one.
            unsafe {
                self.input_rows
                    .unwrap_or(state_arena)
                    .rewind_to(pending.mark)
            };
        }
    }

    /// The current row as a one-table joined row.
    pub(super) fn with_row<'work, R>(
        &'work self,
        scope: &'work QueryScope<'a>,
        work: &'work Arena,
        each: impl FnOnce(&scan::JoinRow<'_, 'work, '_>) -> Result<R, SqlError>,
    ) -> Result<R, SqlError> {
        let pending = self.pending.as_ref().expect("prepared statement row");
        let mut values = [Datum::Null; MAX_COLUMNS];
        pending.decode(scope, &mut values)?;
        let rowids = [match &pending.row {
            RetainedRow::Physical(row) => Some(row.rowid),
            RetainedRow::Saved { rowid, .. } => *rowid,
            RetainedRow::Current { rowid, .. } => Some(*rowid),
            RetainedRow::Singleton | RetainedRow::Literal(_) | RetainedRow::Null => None,
        }];
        each(&scan::JoinRow {
            scope,
            values: scan::JoinRowValues::Flat {
                values: &values,
                offsets: &[0],
                present: &[],
            },
            rowids: &rowids,
            visible: scope.n,
            arena: work,
        })
    }
}

/// A chosen index or bitmap path. The scan owns its qualification and
/// retains the current row until its consumer releases it.
pub(super) struct IndexScan<'a> {
    scan: crate::mem::arena::OwnedArenaSlice<'a, scan::PathScan<'a>>,
    params: &'a [Datum<'a>],
    input: Option<ArenaMark>,
    current: bool,
    checkpoints: Option<scan::PathScanCheckpoints<'a>>,
}

impl<'a> IndexScan<'a> {
    pub(super) fn new(
        mut scan: scan::PathScan<'a>,
        params: &[Datum<'a>],
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        scan.rescan();
        let mut scan = Some(scan);
        Ok(Self {
            scan: arena
                .alloc_owned_slice_with(1, |_| scan.take().expect("one index scan"))
                .map_err(|_| arena_full())?,
            params: arena.alloc_slice_copy(params).map_err(|_| arena_full())?,
            input: None,
            current: false,
            checkpoints: None,
        })
    }

    fn advance(&mut self, pull: &mut Pull<'_, 'a>) -> Result<bool, SqlError> {
        if self.current {
            return Ok(true);
        }
        let arena = pull.state_arena;
        self.input.get_or_insert_with(|| arena.mark());
        let catalog = super::super::storage_catalog(pull.storage, arena, pull.txid);
        let hooks = EvalHooks {
            catalog: Some(&catalog),
            ..crate::sql::eval::NO_HOOKS
        };
        check_timeout()?;
        self.current = self.scan[0].next(
            pull.storage,
            pull.scratch.reborrow(),
            arena,
            self.params,
            &hooks,
            None,
        )?;
        if !self.current {
            self.release(arena);
        }
        Ok(self.current)
    }

    fn release(&mut self, arena: &Arena) {
        if let Some(mark) = self.input.take() {
            // SAFETY: the caller dropped its input values. The scan
            // overwrites its row before it next consults them.
            unsafe { arena.rewind_to(mark) };
        }
        self.current = false;
    }

    fn save_checkpoint(
        &mut self,
        state: &Arena,
        CheckpointStorage { arena, slots }: CheckpointStorage<'a>,
        index: usize,
    ) -> Result<bool, SqlError> {
        debug_assert!(!self.current);
        if self.checkpoints.is_none() {
            let mark = arena.mark();
            match self.scan[0].checkpoint_storage(state, arena, slots) {
                Ok(checkpoints) => self.checkpoints = Some(checkpoints),
                Err(error) if error.sqlstate == sqlstate::PROGRAM_LIMIT_EXCEEDED => {
                    // SAFETY: the failed allocation returned no references.
                    unsafe { arena.rewind_to(mark) };
                    return Ok(false);
                }
                Err(error) => return Err(error),
            }
        }
        self.scan[0].save_cursor_position(
            state,
            self.checkpoints.as_mut().expect("cursor positions"),
            index,
        )?;
        Ok(true)
    }

    fn with_row<'work, R>(
        &'work self,
        scope: &'work QueryScope<'a>,
        work: &'work Arena,
        each: impl FnOnce(&scan::JoinRow<'_, 'work, '_>) -> Result<R, SqlError>,
    ) -> Result<R, SqlError> {
        debug_assert!(self.current);
        let scan = &self.scan[0];
        each(&scan::JoinRow {
            scope,
            values: scan::JoinRowValues::Flat {
                values: scan.values(),
                offsets: &[0],
                present: &[],
            },
            rowids: &[scan.rowid()],
            visible: 1,
            arena: work,
        })
    }
}

/// The source of a retained plan. Each reader holds one leaf inline.
#[expect(
    clippy::large_enum_variant,
    reason = "one inline leaf preserves the query arena budget"
)]
pub(super) enum LeafNode<'a> {
    Scan(ScanNode<'a>),
    IndexScan(IndexScan<'a>),
    /// Nested-loop and hash join levels, each over its own scan.
    Join(join::JoinState<'a>),
    /// The plan PostgreSQL's join search chose, run by its pull nodes.
    Modeled(super::super::join_exec::ModeledPull<'a>),
}

/// The optional operator that consumes filtered rows from the leaf.
#[expect(
    clippy::large_enum_variant,
    reason = "one inline operator keeps its control state outside the query arena"
)]
pub(super) enum UpperNode<'a> {
    Sort(sort::SortState<'a>),
    Group(grouping::GroupState<'a>),
}

/// How far a plan's leaf input has been read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReaderState {
    Unstarted,
    Reading,
    Complete,
    /// A constant-false filter: the input is never read.
    Eliminated,
}

/// The arguments every node's step reads.
pub(super) struct Pull<'c, 'a> {
    pub(super) scope: &'c QueryScope<'a>,
    pub(super) storage: &'c Storage,
    pub(super) txid: u32,
    pub(super) observed_at: i64,
    pub(super) state_arena: &'a Arena,
    /// The scan scratch: a reader's own buffers, or the storage's shared
    /// contexts held only during each call.
    pub(super) scratch: CursorScratch<'c>,
    pub(super) work: &'c Arena,
    pub(super) params: &'c [Datum<'c>],
    /// The statement's subquery results, run before its first row.
    pub(super) subqueries: Option<&'c crate::sql::eval::SubqueryValues<'c, 'c>>,
    /// The sequence functions of the `WITH` queries a source reads as it
    /// pulls their rows.
    pub(super) sequences: Option<&'c dyn crate::sql::eval::SequenceAccess>,
}

/// A retained query's input and the operators reading it in order.
pub(super) struct PlanTree<'a> {
    leaf: LeafNode<'a>,
    filter: Option<&'a Expr<'a>>,
    upper: Option<UpperNode<'a>>,
    items: &'a [SelectItem<'a>],
    bounds: RowBounds<'a>,
    initial: RowBounds<'a>,
    pub(super) state: ReaderState,
    checkpoint_bounds: Option<&'a mut [(u64, u64)]>,
    /// A scrollable cursor keeps its finished input open to read it again.
    pub(super) keep_finished: bool,
}

impl<'a> PlanTree<'a> {
    /// Binds the leaf, filter, optional sort or grouping, projection and limit.
    pub(super) fn new(
        leaf: LeafNode<'a>,
        filter: Option<&'a Expr<'a>>,
        upper: Option<UpperNode<'a>>,
        items: &'a [SelectItem<'a>],
        bounds: RowBounds<'a>,
        eliminated: bool,
    ) -> Self {
        let mut plan = Self {
            leaf,
            filter,
            upper,
            items,
            bounds,
            initial: bounds,
            state: if eliminated {
                ReaderState::Eliminated
            } else {
                ReaderState::Unstarted
            },
            keep_finished: false,
            checkpoint_bounds: None,
        };
        if let RowBounds::Active { skip, remaining } = bounds {
            plan.set_sort_bound(skip, remaining);
        }
        plan
    }

    pub(super) fn leaf(&self) -> &LeafNode<'a> {
        &self.leaf
    }

    pub(super) fn leaf_mut(&mut self) -> &mut LeafNode<'a> {
        &mut self.leaf
    }

    /// The single-source scan, when the leaf is not a join.
    pub(super) fn scan(&self) -> Option<&ScanNode<'a>> {
        match self.leaf() {
            LeafNode::Scan(scan) => Some(scan),
            _ => None,
        }
    }

    pub(super) fn scan_mut(&mut self) -> Option<&mut ScanNode<'a>> {
        match self.leaf_mut() {
            LeafNode::Scan(scan) => Some(scan),
            _ => None,
        }
    }

    pub(super) fn join(&self) -> Option<&join::JoinState<'a>> {
        match self.leaf() {
            LeafNode::Join(join) => Some(join),
            _ => None,
        }
    }

    pub(super) fn modeled(&self) -> Option<&super::super::join_exec::ModeledPull<'a>> {
        match self.leaf() {
            LeafNode::Modeled(modeled) => Some(modeled),
            _ => None,
        }
    }

    pub(super) fn sort(&self) -> Option<&sort::SortState<'a>> {
        match &self.upper {
            Some(UpperNode::Sort(sort)) => Some(sort),
            _ => None,
        }
    }

    pub(super) fn sort_mut(&mut self) -> Option<&mut sort::SortState<'a>> {
        match &mut self.upper {
            Some(UpperNode::Sort(sort)) => Some(sort),
            _ => None,
        }
    }

    pub(super) fn set_sort_bound(&mut self, skip: u64, remaining: u64) {
        if let Some(sort) = self.sort_mut() {
            sort.set_bound(skip, remaining);
        }
    }

    pub(super) fn group(&self) -> Option<&grouping::GroupState<'a>> {
        match &self.upper {
            Some(UpperNode::Group(group)) => Some(group),
            _ => None,
        }
    }

    pub(super) fn group_mut(&mut self) -> Option<&mut grouping::GroupState<'a>> {
        match &mut self.upper {
            Some(UpperNode::Group(group)) => Some(group),
            _ => None,
        }
    }

    pub(super) fn items(&self) -> &'a [SelectItem<'a>] {
        self.items
    }

    /// The filter the driver runs on each row: one not read by a sort or grouping.
    pub(super) fn driver_filter(&self) -> Option<&'a Expr<'a>> {
        self.filter.filter(|_| self.upper.is_none())
    }

    pub(super) fn bounds(&self) -> RowBounds<'a> {
        self.bounds
    }

    pub(super) fn bounds_mut(&mut self) -> &mut RowBounds<'a> {
        &mut self.bounds
    }

    /// Whether any operator holds a current row.
    pub(super) fn has_current(&self) -> bool {
        self.leaf.has_current()
            || match &self.upper {
                Some(UpperNode::Sort(sort)) => sort.has_current(),
                Some(UpperNode::Group(group)) => group.has_current(),
                None => false,
            }
    }

    /// Closes the leaf's source after its last row, unless a scrollable
    /// cursor reads it again.
    pub(super) fn finish_input(&mut self) {
        if !matches!(self.state, ReaderState::Eliminated) {
            self.state = ReaderState::Complete;
        }
        if !self.keep_finished {
            self.leaf.close();
        }
    }

    /// Moves to the next row. `Ok(false)` is the end. A wait keeps
    /// every operator's position; the same call resumes.
    pub(super) fn advance(&mut self, pull: &mut Pull<'_, 'a>) -> Result<bool, SqlError> {
        if let RowBounds::Active { remaining: 0, .. } = self.bounds() {
            self.finish_input();
            return Ok(false);
        }
        let Self {
            leaf,
            filter,
            upper,
            state,
            keep_finished,
            ..
        } = self;
        let filter = *filter;
        match upper {
            None => leaf.advance(state, *keep_finished, pull),
            // A row a wait interrupted before it was released is evaluated
            // again rather than skipped.
            Some(UpperNode::Sort(sort)) if sort.has_current() => Ok(true),
            Some(UpperNode::Group(group)) if group.has_current() => Ok(true),
            Some(UpperNode::Sort(sort)) => {
                let unique = instrument::node(Role::Unique);
                let _unique = unique.step();
                let sorted = instrument::node(Role::Sort);
                let _sort = sorted.step();
                loop {
                    while !sort.filled() {
                        if sort.batch_ended()
                            || !advance_filtered(leaf, filter, state, *keep_finished, pull)?
                        {
                            sort.finish_fill(pull.storage, pull.txid)?;
                            break;
                        }
                        let work = pull.work;
                        let mark = work.mark();
                        let pushed = leaf
                            .with_row(pull.scope, work, |row| {
                                sort.encode_input(
                                    pull.scope,
                                    pull.storage,
                                    pull.txid,
                                    row,
                                    work,
                                    pull.params,
                                    pull.subqueries,
                                    pull.sequences,
                                )
                            })
                            .and_then(|row| sort.push_encoded(pull.storage, pull.txid, row));
                        // SAFETY: the encoded row was copied into the sort's lease.
                        unsafe { work.rewind_to(mark) };
                        pushed?;
                        leaf.release(pull.state_arena);
                    }
                    if sort.advance(pull.storage, pull.txid, sorted)? {
                        unique.row();
                        return Ok(true);
                    }
                    if !sort.next_batch()? {
                        return Ok(false);
                    }
                }
            }
            Some(UpperNode::Group(group)) => {
                while group.filling() {
                    if !advance_filtered(leaf, filter, state, *keep_finished, pull)? {
                        group.finish_input(pull.storage, pull.txid, pull.work)?;
                        break;
                    }
                    let work = pull.work;
                    let mark = work.mark();
                    let accepted = leaf.with_row(pull.scope, work, |row| {
                        let catalog = StorageCatalog {
                            storage: pull.storage,
                            routine_workspace: work,
                            txid: pull.txid,
                            invocations: None,
                            statement_arena: None,
                        };
                        let hooks = EvalHooks {
                            catalog: Some(&catalog),
                            subs: pull.subqueries,
                            ..crate::sql::eval::NO_HOOKS
                        };
                        group.accept(
                            pull.scope,
                            pull.storage,
                            pull.txid,
                            row,
                            work,
                            pull.params,
                            &hooks,
                        )
                    });
                    // SAFETY: the row's keys, states or saved columns were
                    // copied into the grouping's leases.
                    unsafe { work.rewind_to(mark) };
                    if !accepted? {
                        group.finish_group_input(pull.storage, pull.txid, pull.work)?;
                        break;
                    }
                    leaf.release(pull.state_arena);
                }
                group.fold(
                    pull.scope,
                    pull.storage,
                    pull.txid,
                    pull.work,
                    pull.params,
                    pull.subqueries,
                )?;
                Ok(group.advance())
            }
        }
    }

    /// The current row as a joined row over the scope: a sort's saved input
    /// columns, or the leaf's row.
    pub(super) fn with_row<'work, R>(
        &'work self,
        scope: &'work QueryScope<'a>,
        work: &'work Arena,
        each: impl FnOnce(&scan::JoinRow<'_, 'work, '_>) -> Result<R, SqlError>,
    ) -> Result<R, SqlError> {
        match &self.upper {
            Some(UpperNode::Sort(sort)) if sort.has_current() => {
                sort.with_input_row(scope, work, each)
            }
            Some(UpperNode::Group(_)) => Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a grouped row has no input row"
            )),
            _ => self.leaf.with_row(scope, work, each),
        }
    }

    /// Drops the current row.
    pub(super) fn release(&mut self, state_arena: &Arena) {
        match &mut self.upper {
            Some(UpperNode::Sort(sort)) => sort.finish_row(),
            Some(UpperNode::Group(group)) => group.finish_row(),
            None => self.leaf.release(state_arena),
        }
    }

    /// Returns to the first row under the same snapshot. A sort can reread its rows.
    pub(super) fn rewind(&mut self, state_arena: &Arena) -> Result<(), SqlError> {
        match &mut self.upper {
            Some(UpperNode::Sort(sort)) => sort.rewind(),
            Some(UpperNode::Group(_)) => {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "a retained group reads backward from saved output"
                ));
            }
            None => {
                self.leaf.rewind(state_arena)?;
                self.state = ReaderState::Reading;
            }
        }
        self.bounds = self.initial;
        Ok(())
    }

    pub(super) fn save_checkpoint(
        &mut self,
        scope: &QueryScope<'a>,
        state: &Arena,
        positions: CheckpointStorage<'a>,
        index: usize,
    ) -> Result<bool, SqlError> {
        let RowBounds::Active { skip, remaining } = self.bounds() else {
            return Ok(false);
        };
        let saved = match self.leaf_mut() {
            LeafNode::Scan(scan) => {
                debug_assert!(scan.pending.is_none());
                scan.checkpoints
                    .save(&mut scan.source, state, positions, index)?
            }
            LeafNode::IndexScan(scan) => scan.save_checkpoint(state, positions, index)?,
            LeafNode::Join(join) => join.save_checkpoint(scope, state, positions, index)?,
            LeafNode::Modeled(join) => join.save_checkpoint(state, positions, index)?,
        };
        if !saved {
            return Ok(false);
        }
        if self.checkpoint_bounds.is_none() {
            self.checkpoint_bounds = positions
                .arena
                .alloc_slice_with(positions.slots, |_| (0, 0))
                .ok();
        }
        let Some(bounds) = self.checkpoint_bounds.as_mut() else {
            return Ok(false);
        };
        bounds[index] = (skip, remaining);
        Ok(true)
    }

    pub(super) fn restore_checkpoint(
        &mut self,
        arena: &Arena,
        index: usize,
    ) -> Result<(), SqlError> {
        match self.leaf_mut() {
            LeafNode::Scan(scan) => {
                debug_assert!(scan.pending.is_none());
                scan.checkpoints.restore(&mut scan.source, arena, index)?;
            }
            LeafNode::IndexScan(scan) => {
                debug_assert!(!scan.current);
                scan.scan[0].restore_cursor_position(
                    arena,
                    scan.checkpoints.as_ref().expect("saved index position"),
                    index,
                )?;
            }
            LeafNode::Join(join) => join.restore_checkpoint(arena, index)?,
            LeafNode::Modeled(join) => join.restore_checkpoint(arena, index)?,
        }
        let (skip, remaining) = self.checkpoint_bounds.as_ref().expect("saved bounds")[index];
        *self.bounds_mut() = RowBounds::Active { skip, remaining };
        self.state = ReaderState::Reading;
        Ok(())
    }

    /// Starts generator sources: their constant arguments are evaluated
    /// once, when the reader first runs.
    pub(super) fn start(
        &mut self,
        storage: &Storage,
        txid: u32,
        state_arena: &'a Arena,
        params: &[Datum<'a>],
    ) -> Result<(), SqlError> {
        match self.leaf_mut() {
            LeafNode::Scan(scan) => {
                start_generator_source(&mut scan.source, storage, txid, state_arena, params)
            }
            LeafNode::Join(join) => join.start_generators(storage, txid, state_arena, params),
            LeafNode::Modeled(_) | LeafNode::IndexScan(_) => Ok(()),
        }
    }

    /// Builds a join's hash tables before its first row.
    pub(super) fn build(&mut self, pull: &mut Pull<'_, 'a>) -> Result<(), SqlError> {
        if matches!(self.state, ReaderState::Eliminated) {
            return Ok(());
        }
        match self.leaf_mut() {
            LeafNode::Join(join) => join.build_hashes(pull),
            _ => Ok(()),
        }
    }
}

impl<'a> LeafNode<'a> {
    fn has_current(&self) -> bool {
        match self {
            Self::Scan(scan) => scan.pending.is_some(),
            Self::IndexScan(scan) => scan.current,
            Self::Join(join) => join.has_pending(),
            Self::Modeled(modeled) => modeled.has_pending(),
        }
    }

    fn close(&mut self) {
        match self {
            Self::Scan(scan) => scan.source.close(),
            Self::IndexScan(scan) => scan.scan[0].stop(),
            Self::Join(join) => join.close(),
            Self::Modeled(modeled) => modeled.close(),
        }
    }

    fn advance(
        &mut self,
        state: &mut ReaderState,
        keep_finished: bool,
        pull: &mut Pull<'_, 'a>,
    ) -> Result<bool, SqlError> {
        let scan = match &*self {
            Self::Scan(scan) => Some(scan),
            _ => None,
        };
        if !start_leaf(state, scan, pull)? {
            return Ok(false);
        }
        match self {
            Self::Scan(scan) => {
                let source = instrument::node(match &scan.source {
                    RetainedSource::Singleton { .. } => Role::Result,
                    _ => Role::Scan(0),
                });
                let _scan = source.step();
                check_timeout()?;
                if scan
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.saved.is_some())
                {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "cursor read its source while a saved input was pending"
                    ));
                }
                if let RetainedSource::Append {
                    branches,
                    next,
                    targets,
                    params,
                } = &mut scan.source
                {
                    if scan.pending.is_some() {
                        return Ok(true);
                    }
                    let work = pull.work;
                    let mark = work.mark();
                    let read = next_appended_row(branches, next, targets, params, pull, work)
                        .and_then(|row| {
                            // The query released its own row: this one starts
                            // where that one began.
                            let start = pull.state_arena.mark();
                            row.map(|bytes| {
                                pull.state_arena
                                    .alloc_slice_copy(bytes)
                                    .map(|bytes| (start, &*bytes))
                                    .map_err(|_| arena_full())
                            })
                            .transpose()
                        });
                    // SAFETY: the encoded row was copied into the state arena.
                    unsafe { work.rewind_to(mark) };
                    let Some((start, bytes)) = read? else {
                        *state = ReaderState::Complete;
                        return Ok(false);
                    };
                    scan.pending = Some(PendingRow {
                        row: RetainedRow::Literal(bytes),
                        mark: start,
                        counted: true,
                        saved: None,
                    });
                    source.row();
                    return Ok(true);
                }
                if !scan.read(
                    pull.storage,
                    pull.sequences,
                    pull.state_arena,
                    pull.scratch.reborrow(),
                )? {
                    *state = ReaderState::Complete;
                    if !keep_finished {
                        scan.source.close();
                    }
                    return Ok(false);
                }
                let pending = scan.pending.as_mut().expect("captured statement row");
                if !pending.counted {
                    if matches!(&pending.row, RetainedRow::Physical(_))
                        && let RetainedSource::Physical(cursor) = &scan.source
                    {
                        cursor
                            .selected_relation()
                            .record_tuple(pull.storage, pull.txid)?;
                    }
                    pending.counted = true;
                    source.row();
                }
                Ok(true)
            }
            Self::IndexScan(scan) => {
                let ready = scan.advance(pull)?;
                if !ready {
                    *state = ReaderState::Complete;
                }
                Ok(ready)
            }
            Self::Join(join) => {
                let node = instrument::node(Role::Join((pull.scope.n - 1) as u16));
                let _join = node.step();
                let ready = join.prepare_row(pull)?;
                if !ready {
                    *state = ReaderState::Complete;
                    if !keep_finished {
                        join.close();
                    }
                } else {
                    node.row();
                }
                Ok(ready)
            }
            Self::Modeled(modeled) => {
                let ready = modeled.prepare_row(
                    pull.storage,
                    pull.scope,
                    pull.state_arena,
                    pull.scratch.reborrow(),
                    pull.work,
                )?;
                if !ready {
                    *state = ReaderState::Complete;
                    if !keep_finished {
                        modeled.close();
                    }
                }
                Ok(ready)
            }
        }
    }

    fn with_row<'work, R>(
        &'work self,
        scope: &'work QueryScope<'a>,
        work: &'work Arena,
        each: impl FnOnce(&scan::JoinRow<'_, 'work, '_>) -> Result<R, SqlError>,
    ) -> Result<R, SqlError> {
        match self {
            Self::Scan(scan) => scan.with_row(scope, work, each),
            Self::IndexScan(scan) => scan.with_row(scope, work, each),
            Self::Join(join) => join.with_row(scope, work, scope.n, each),
            Self::Modeled(modeled) => modeled.with_row(scope, work, each),
        }
    }

    fn release(&mut self, state_arena: &Arena) {
        match self {
            Self::Scan(scan) => scan.release(state_arena),
            Self::IndexScan(scan) => scan.release(state_arena),
            Self::Join(join) => join.finish_row(state_arena),
            Self::Modeled(modeled) => modeled.finish_row(),
        }
    }

    fn rewind(&mut self, state_arena: &Arena) -> Result<(), SqlError> {
        match self {
            Self::IndexScan(scan) => {
                debug_assert!(!scan.current);
                scan.scan[0].rewind_cursor(state_arena)
            }
            // PostgreSQL counts the scan once. The repeated rows are counted as read.
            Self::Scan(scan) => scan.source.rewind(state_arena),
            Self::Join(join) => join.rewind(state_arena),
            Self::Modeled(modeled) => modeled.rewind(state_arena),
        }
    }
}

/// Starts reading the leaf; `false` once its input ended or was
/// eliminated.
fn start_leaf(
    state: &mut ReaderState,
    scan: Option<&ScanNode<'_>>,
    pull: &Pull<'_, '_>,
) -> Result<bool, SqlError> {
    match state {
        ReaderState::Complete | ReaderState::Eliminated => Ok(false),
        ReaderState::Unstarted => {
            if let Some(scan) = scan
                && let RetainedSource::Physical(cursor) = &scan.source
            {
                cursor.selected_relation().record_scan(
                    pull.storage,
                    pull.txid,
                    pull.observed_at,
                )?;
            }
            *state = ReaderState::Reading;
            Ok(true)
        }
        ReaderState::Reading => Ok(true),
    }
}

fn advance_filtered<'a>(
    leaf: &mut LeafNode<'a>,
    predicate: Option<&Expr<'a>>,
    state: &mut ReaderState,
    keep_finished: bool,
    pull: &mut Pull<'_, 'a>,
) -> Result<bool, SqlError> {
    let Some(predicate) = predicate else {
        return leaf.advance(state, keep_finished, pull);
    };
    while leaf.advance(state, keep_finished, pull)? {
        let work = pull.work;
        let mark = work.mark();
        let passes = leaf.with_row(pull.scope, work, |row| {
            let catalog = StorageCatalog {
                storage: pull.storage,
                routine_workspace: work,
                txid: pull.txid,
                invocations: None,
                statement_arena: None,
            };
            let hooks = EvalHooks {
                catalog: Some(&catalog),
                subs: pull.subqueries,
                sequences: pull.sequences,
                ..crate::sql::eval::NO_HOOKS
            };
            where_passes(predicate, work, pull.params, row, &hooks)
        });
        // SAFETY: the evaluation values were dropped with the row.
        unsafe { work.rewind_to(mark) };
        if passes? {
            return Ok(true);
        }
        instrument::ScanOutput::current(pull.scope.n).refiltered();
        leaf.release(pull.state_arena);
    }
    Ok(false)
}
