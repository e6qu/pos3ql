//! Startup-bounded relation identity for logical-subscription apply.
//!
//! A pgoutput relation identifier is connection-local.  This map binds it to
//! one verified local table definition before any tuple reaches row mutation.

use crate::mem::arena::Arena;
use crate::mem::budget::{Budget, BudgetError};
use crate::mem::buffer::FixedBuf;
use crate::mem::fixed_vec::FixedVec;
use crate::pg::pginput::{CopyData, Message, Relation, ReplicaIdentity};
use crate::pg::respond::Responder;
use crate::sql::ast::ExplainSerialize;
use crate::sql::eval::{SqlError, sqlstate};
use crate::sql::guc::GucState;
use crate::sql::txn::TxnState;
use crate::sql_err;
use crate::storage::{MAX_COLUMNS, SqlName, Storage};

/// Internal trigger execution never exposes query output to the publisher.
/// This fixed buffer only retains protocol framing required by the shared
/// executor while discarded output prevents remote rows from consuming it.
const TRIGGER_RESPONSE_BYTES: usize = 4096;

#[derive(Clone, Copy)]
pub struct RelationBinding {
    relation_id: u32,
    table_slot: usize,
    remote_to_local: [usize; MAX_COLUMNS],
    column_count: usize,
    key_remote_to_local: [usize; MAX_COLUMNS],
    key_count: usize,
}

impl RelationBinding {
    pub fn relation_id(&self) -> u32 {
        self.relation_id
    }

    pub fn table_slot(&self) -> usize {
        self.table_slot
    }

    pub fn remote_to_local(&self) -> &[usize] {
        &self.remote_to_local[..self.column_count]
    }

    pub fn identity_local_columns(&self, identity: ReplicaIdentity) -> &[usize] {
        match identity {
            ReplicaIdentity::Key => &self.key_remote_to_local[..self.key_count],
            ReplicaIdentity::Old => self.remote_to_local(),
        }
    }

    pub fn key_local_columns(&self) -> &[usize] {
        &self.key_remote_to_local[..self.key_count]
    }
}

struct RelationEntry {
    binding: RelationBinding,
    schema: SqlName,
    name: SqlName,
    columns: [SqlName; MAX_COLUMNS],
}

/// Fixed, connection-local publisher descriptors for one apply worker. Exact
/// names permit rebuilding local positions after DDL without another R frame.
pub struct RelationMap {
    bindings: FixedVec<RelationEntry>,
}

impl RelationMap {
    pub const fn budget_bytes(capacity: usize) -> usize {
        capacity.saturating_mul(core::mem::size_of::<RelationEntry>())
    }

    pub fn new(budget: &mut Budget, capacity: usize) -> Result<Self, BudgetError> {
        Ok(Self {
            bindings: FixedVec::new(budget, "subscription_relations", capacity)?,
        })
    }

    /// Validates the remote relation against the subscribed local table and
    /// records its current connection-local identifier.  A changed relation
    /// message replaces its prior mapping atomically; incompatible schemas
    /// fail before any data message can be applied.
    pub fn register(
        &mut self,
        storage: &Storage,
        txid: u32,
        relation: Relation<'_>,
    ) -> Result<(), SqlError> {
        let table_slot =
            storage.resolve_subscription_target(relation.namespace, relation.name, txid)?;
        let definition = storage.table_def(table_slot, txid);
        if relation.columns().len() > definition.n_columns {
            return Err(sql_err!(
                sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "subscription relation \"{}.{}\" has {} columns, local table has {}",
                relation.namespace,
                relation.name,
                relation.columns().len(),
                definition.n_columns
            ));
        }
        let mut remote_to_local = [usize::MAX; MAX_COLUMNS];
        let mut published = [SqlName::EMPTY; MAX_COLUMNS];
        let mut key_remote_to_local = [usize::MAX; MAX_COLUMNS];
        let mut key_count = 0;
        for (remote, column) in relation.columns().enumerate() {
            let local = definition.column_index(column.name).ok_or_else(|| {
                sql_err!(
                    sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "subscription relation \"{}.{}\" has no local column \"{}\"",
                    relation.namespace,
                    relation.name,
                    column.name
                )
            })?;
            if remote_to_local[..remote].contains(&local) {
                return Err(sql_err!(
                    sqlstate::PROTOCOL_VIOLATION,
                    "subscription relation \"{}.{}\" repeats column \"{}\"",
                    relation.namespace,
                    relation.name,
                    column.name
                ));
            }
            if definition.columns()[local].default.is_generated() {
                return Err(sql_err!(
                    sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "logical replication target column \"{}\" is generated",
                    column.name
                ));
            }
            published[remote] = definition.columns()[local].name;
            remote_to_local[remote] = local;
            if column.key {
                key_remote_to_local[key_count] = local;
                key_count += 1;
            }
        }
        let binding = RelationBinding {
            relation_id: relation.id,
            table_slot,
            remote_to_local,
            column_count: relation.columns().len(),
            key_remote_to_local,
            key_count,
        };
        let entry = RelationEntry {
            binding,
            schema: definition.schema,
            name: definition.name,
            columns: published,
        };
        if let Some(existing) = self
            .bindings
            .iter_mut()
            .find(|existing| existing.binding.relation_id == relation.id)
        {
            *existing = entry;
            return Ok(());
        }
        self.bindings.push(entry).map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "subscription relation cache exceeds {} entries",
                self.bindings.capacity()
            )
        })
    }

    pub fn binding(
        &mut self,
        storage: &Storage,
        txid: u32,
        relation_id: u32,
    ) -> Result<RelationBinding, SqlError> {
        let entry = self
            .bindings
            .iter_mut()
            .find(|entry| entry.binding.relation_id == relation_id)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::PROTOCOL_VIOLATION,
                    "subscription data references unknown relation {}",
                    relation_id
                )
            })?;
        let table = storage.resolve_subscription_target(
            entry.schema.as_str(),
            entry.name.as_str(),
            txid,
        )?;
        storage.lock_table(
            txid,
            table,
            crate::sql::ast::TableLockMode::RowExclusive,
            false,
        )?;
        let definition = storage.table_def(table, txid);
        let binding = entry.binding;
        if binding.table_slot == table
            && binding
                .remote_to_local()
                .iter()
                .enumerate()
                .all(|(remote, &local)| {
                    definition.columns().get(local).is_some_and(|column| {
                        column.name == entry.columns[remote] && !column.default.is_generated()
                    })
                })
        {
            return Ok(binding);
        }
        let mut replacement = binding;
        replacement.table_slot = table;
        for remote in 0..binding.column_count {
            let name = entry.columns[remote];
            let local = definition.column_index(name.as_str()).ok_or_else(|| {
                sql_err!(
                    sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "logical replication target relation \"{}.{}\" is missing column \"{}\"",
                    entry.schema.as_str(),
                    entry.name.as_str(),
                    name.as_str()
                )
            })?;
            if definition.columns()[local].default.is_generated() {
                return Err(sql_err!(
                    sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "logical replication target column \"{}\" is generated",
                    name.as_str()
                ));
            }
            replacement.remote_to_local[remote] = local;
        }
        for (key, &old_local) in binding.key_local_columns().iter().enumerate() {
            let remote = binding
                .remote_to_local()
                .iter()
                .position(|&column| column == old_local)
                .expect("registered identity key belongs to the published columns");
            replacement.key_remote_to_local[key] = replacement.remote_to_local[remote];
        }
        entry.binding = replacement;
        Ok(replacement)
    }

    pub fn clear(&mut self) {
        self.bindings.clear();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoteTransaction {
    Idle,
    Applying { final_lsn: u64 },
    Skipping { final_lsn: u64, configured: bool },
    Streaming { xid: u32, segment_open: bool },
}

/// Result of applying one receive frame.  The replication transport may emit
/// a status update only for this proof, which is produced after the local
/// commit and durable subscription frontier succeed together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyResult {
    None,
    AwaitingDurability,
    Acknowledge {
        flushed_lsn: u64,
        reply_requested: bool,
    },
}

/// Startup-bounded, single-subscription pgoutput apply state.  It owns the
/// local transaction, relation cache, and scratch arena so a remote commit is
/// either entirely applied and durable or entirely rolled back.
pub struct SubscriptionApply {
    stream: crate::storage::SubscriptionStream,
    txn: TxnState,
    guc: GucState,
    relations: RelationMap,
    arena: Arena,
    /// SQL cursors that triggers fired by applied changes open.
    cursors: crate::sql::cursor::CursorPool,
    /// The prepared statements and routine input plans the trigger bodies of
    /// applied changes run with on the statement executor.
    sqlprep: crate::sql::prep::SqlPreparedPool,
    trigger_response: FixedBuf,
    copy_transition_scratch: crate::sql::exec::CopyTransitionRows,
    remote: RemoteTransaction,
    confirmed_lsn: u64,
    pending_commit: Option<(u64, bool)>,
    behavior: crate::storage::SubscriptionBehavior,
}

impl SubscriptionApply {
    pub const fn budget_bytes(config: &crate::config::Config) -> usize {
        RelationMap::budget_bytes(config.subscription_relation_capacity)
            .saturating_add(TxnState::budget_bytes_with_config(config))
            .saturating_add(GucState::extra_savepoint_budget_bytes(
                config.max_savepoints_per_transaction,
            ))
            .saturating_add(config.subscription_arena_bytes)
            .saturating_add(crate::sql::cursor::CursorPool::budget_bytes(config))
            .saturating_add(crate::sql::prep::SqlPreparedPool::budget_bytes(config))
            .saturating_add(TRIGGER_RESPONSE_BYTES)
            .saturating_add(crate::sql::exec::CopyTransitionRows::budget_bytes(config))
            .saturating_add(crate::sql::guc::SeqSession::extra_budget_bytes(
                config.max_sequences,
            ))
    }

    pub(crate) fn attach_trigger_event_spill(
        &mut self,
        spill: crate::sql::trigger_events::SharedTriggerEventSpill,
    ) {
        self.txn.attach_trigger_event_spill(spill);
    }

    pub(crate) fn new(
        budget: &mut Budget,
        stream: crate::storage::SubscriptionStream,
        config: &crate::config::Config,
        confirmed_lsn: u64,
        behavior: crate::storage::SubscriptionBehavior,
    ) -> Result<Self, BudgetError> {
        let guc = GucState::new_with_capacities(
            budget,
            config.max_sequences,
            config.max_savepoints_per_transaction,
            config.transaction_mode,
        )?;
        guc.set_config("search_path", Some(""), false)
            .expect("empty worker search path is valid");
        // PostgreSQL's apply worker runs as a replica: only triggers and rules
        // enabled REPLICA or ALWAYS fire, so foreign key checks and actions
        // (ORIGIN triggers) leave rows exactly as the publisher sent them.
        guc.set_config("session_replication_role", Some("replica"), false)
            .expect("replica is a valid replication role");
        let mut txn = TxnState::new_with_config(budget, config)?;
        let sqlprep = crate::sql::prep::SqlPreparedPool::new(config, budget)?;
        txn.bind_plan_invalidations(&sqlprep.plan_invalidations)
            .expect("new subscription transaction can bind its worker's plan owner");
        Ok(Self {
            stream,
            txn,
            guc,
            relations: RelationMap::new(budget, config.subscription_relation_capacity)?,
            arena: Arena::new(
                budget,
                "subscription_apply_arena",
                config.subscription_arena_bytes,
            )?,
            cursors: crate::sql::cursor::CursorPool::new(config, budget)?,
            sqlprep,
            trigger_response: FixedBuf::new(
                budget,
                "subscription_trigger_response",
                TRIGGER_RESPONSE_BYTES,
            )?,
            copy_transition_scratch: crate::sql::exec::CopyTransitionRows::new(
                budget,
                config.txn_rows,
                config.copy_transition_bytes,
                config.foreign_send_bytes,
            )?,
            remote: RemoteTransaction::Idle,
            confirmed_lsn,
            pending_commit: None,
            behavior,
        })
    }

    fn with_context<R>(
        &mut self,
        engine: &mut crate::sql::Engine,
        operation: impl FnOnce(&mut Self, &mut crate::sql::Engine) -> Result<R, SqlError>,
    ) -> Result<R, SqlError> {
        let _published = crate::sql::eval::funcs::system::retain_session_evaluation();
        engine.select_database(self.stream.database_oid())?;
        if !self.txn.is_active() {
            let owner = engine.subscription_session_user(self.stream, self.txn.txid)?;
            self.guc.bind_session_user(owner);
        }
        // The worker's GUC and transaction fields stay in place throughout
        // this private callback, including bootstrap and failure cleanup.
        let _evaluation = crate::sql::guc::enter_eval_scope(&self.guc, &mut self.txn);
        let prior_path = engine.enter_subscription_session(self.stream, &self.guc, &self.txn)?;
        let owner = crate::store::ReadOwner(
            (2u128 << 96)
                | ((self.stream.database_oid().get() as u32 as u128) << 64)
                | self.stream.slot() as u128,
        );
        let prior_owner = engine.replace_read_owner(Some(owner));
        let result = operation(self, engine);
        if result.is_err() || !self.txn.is_active() || self.txn.staged_commit().is_some() {
            engine.cancel_read_owner(owner);
        }
        let _ = engine.replace_read_owner(prior_owner);
        engine.restore_subscription_path(prior_path);
        result
    }

    pub fn confirmed_lsn(&self) -> u64 {
        self.confirmed_lsn
    }

    fn commit(&mut self, engine: &mut crate::sql::Engine) -> Result<(), SqlError> {
        self.arena.reset();
        self.trigger_response.clear();
        let mut responder = Responder::new(&mut self.trigger_response);
        engine.commit_txn_with_triggers(
            &mut self.txn,
            &self.guc,
            crate::sql::txn::CommitTarget::Ordinary,
            crate::sql::CursorCommitContext {
                cursors: &mut self.cursors,
                plans: &mut self.sqlprep,
                arena: &self.arena,
            },
            &self.arena,
            &mut responder,
        )
    }

    pub(crate) fn awaiting_durability(&self) -> bool {
        self.pending_commit.is_some()
    }

    fn finish_remote_commit(&mut self, end_lsn: u64, clear_skip: bool) -> ApplyResult {
        if clear_skip {
            self.behavior.skip_lsn = None;
        }
        self.confirmed_lsn = end_lsn;
        self.remote = RemoteTransaction::Idle;
        self.pending_commit = None;
        self.arena.reset();
        ApplyResult::Acknowledge {
            flushed_lsn: end_lsn,
            reply_requested: false,
        }
    }

    fn commit_remote(
        &mut self,
        engine: &mut crate::sql::Engine,
        end_lsn: u64,
        clear_skip: bool,
    ) -> Result<ApplyResult, SqlError> {
        match self.commit(engine) {
            Ok(()) => Ok(self.finish_remote_commit(end_lsn, clear_skip)),
            Err(error)
                if error.sqlstate == sqlstate::INTERNAL_IO_WAIT
                    && self.txn.staged_commit().is_some() =>
            {
                self.pending_commit = Some((end_lsn, clear_skip));
                Ok(ApplyResult::AwaitingDurability)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn poll_commit(
        &mut self,
        engine: &mut crate::sql::Engine,
    ) -> Result<ApplyResult, SqlError> {
        let Some((end_lsn, clear_skip)) = self.pending_commit else {
            return Ok(ApplyResult::None);
        };
        self.with_context(engine, |worker, engine| {
            match engine.finish_pending_transaction(&mut worker.txn, &worker.guc) {
                Ok(()) => Ok(worker.finish_remote_commit(end_lsn, clear_skip)),
                Err(error) if error.sqlstate == sqlstate::INTERNAL_IO_WAIT => {
                    Ok(ApplyResult::AwaitingDurability)
                }
                Err(error) => Err(error),
            }
        })
    }

    pub(crate) fn establish_frontier(
        &mut self,
        engine: &mut crate::sql::Engine,
        confirmed_lsn: u64,
    ) -> Result<(), SqlError> {
        self.with_context(engine, |worker, engine| {
            engine.begin_subscription_apply(
                worker.stream.database_oid(),
                &mut worker.txn,
                &worker.guc,
            )?;
            let result = engine
                .stage_subscription_advance(&mut worker.txn, worker.stream, confirmed_lsn)
                .and_then(|advanced| {
                    if !advanced {
                        return Err(Self::protocol_error(
                            "subscription bootstrap frontier did not advance",
                        ));
                    }
                    match worker.commit(engine) {
                        Err(error)
                            if error.sqlstate == sqlstate::INTERNAL_IO_WAIT
                                && worker.txn.staged_commit().is_some() => {}
                        result => result?,
                    }
                    if worker.txn.staged_commit().is_some() {
                        worker.pending_commit = Some((confirmed_lsn, false));
                    }
                    engine.commit_wal()?;
                    engine.finish_pending_transaction(&mut worker.txn, &worker.guc)?;
                    worker.pending_commit = None;
                    Ok(())
                });
            if result.is_err() && worker.txn.is_active() && worker.txn.staged_commit().is_none() {
                engine.rollback_txn(&mut worker.txn, &worker.guc);
                worker.cursors.on_rollback();
            }
            if result.is_ok() {
                worker.confirmed_lsn = confirmed_lsn;
            }
            result
        })
    }

    pub(crate) fn begin_bootstrap(
        &mut self,
        engine: &mut crate::sql::Engine,
    ) -> Result<(), SqlError> {
        self.with_context(engine, |worker, engine| {
            engine.begin_subscription_apply(
                worker.stream.database_oid(),
                &mut worker.txn,
                &worker.guc,
            )?;
            worker.txn.mode = crate::sql::txn::TxnMode::Explicit;
            engine.begin_subscription_relation_refresh(&mut worker.txn, worker.stream)
        })
    }

    pub(crate) fn register_bootstrap_relation(
        &mut self,
        engine: &mut crate::sql::Engine,
        schema: crate::storage::SqlName,
        table: crate::storage::SqlName,
    ) -> Result<(), SqlError> {
        self.with_context(engine, |worker, engine| {
            engine.stage_subscription_relation(
                &mut worker.txn,
                worker.stream,
                schema.as_str(),
                table.as_str(),
            )
        })
    }

    pub(crate) fn start_copy_table(
        &mut self,
        engine: &mut crate::sql::Engine,
        schema: crate::storage::SqlName,
        table: crate::storage::SqlName,
        columns: &[crate::storage::SqlName],
    ) -> Result<crate::sql::exec::CopySetup, SqlError> {
        self.with_context(engine, |worker, engine| {
            worker.txn.begin_statement_clock();
            let setup = engine.subscription_copy_setup(schema, table, columns, worker.txn.txid)?;
            worker.arena.reset();
            worker.copy_transition_scratch.clear();
            worker.trigger_response.clear();
            let mut responder = Responder::new(&mut worker.trigger_response);
            // The table's copy owns the plans its trigger calls prepare
            // until it finishes.
            let owner = worker.sqlprep.transient_owner(0)?;
            crate::sql::type_input_plans::with_owner(owner, || {
                engine.copy_start(
                    &setup,
                    &mut worker.txn,
                    &worker.guc,
                    &mut worker.cursors,
                    &mut worker.sqlprep,
                    &worker.arena,
                    &mut responder,
                )
            })?;
            Ok(setup)
        })
    }

    pub(crate) fn copy_line(
        &mut self,
        engine: &mut crate::sql::Engine,
        setup: &crate::sql::exec::CopySetup,
        line: &[u8],
        line_number: u64,
    ) -> Result<(), SqlError> {
        self.with_context(engine, |worker, engine| {
            // Each row has its own replay log. The COPY batch and transition
            // rows keep their data in separately owned storage.
            worker.arena.reset();
            worker.trigger_response.clear();
            let mut responder = Responder::new(&mut worker.trigger_response);
            let frame = crate::sql::error_context::CopyFrame::new(line_number, false);
            engine
                .copy_row_line(
                    setup,
                    line,
                    &frame,
                    crate::sql::CopyRowContext::new(
                        &mut worker.txn,
                        &worker.guc,
                        &mut worker.cursors,
                        &mut worker.sqlprep,
                        &worker.arena,
                        &mut responder,
                        &mut worker.copy_transition_scratch,
                        crate::sql::StreamedAttempt::First,
                    ),
                )
                .map(|_| ())
        })
    }

    pub(crate) fn copy_binary_row(
        &mut self,
        engine: &mut crate::sql::Engine,
        setup: &crate::sql::exec::CopySetup,
        row: &[u8],
        line_number: u64,
    ) -> Result<(), SqlError> {
        self.with_context(engine, |worker, engine| {
            worker.arena.reset();
            worker.trigger_response.clear();
            let mut responder = Responder::new(&mut worker.trigger_response);
            let frame = crate::sql::error_context::CopyFrame::new(line_number, true);
            engine
                .copy_row_binary(
                    setup,
                    row,
                    &frame,
                    crate::sql::CopyRowContext::new(
                        &mut worker.txn,
                        &worker.guc,
                        &mut worker.cursors,
                        &mut worker.sqlprep,
                        &worker.arena,
                        &mut responder,
                        &mut worker.copy_transition_scratch,
                        crate::sql::StreamedAttempt::First,
                    ),
                )
                .map(|_| ())
        })
    }

    pub(crate) fn finish_copy_table(
        &mut self,
        engine: &mut crate::sql::Engine,
        setup: &crate::sql::exec::CopySetup,
    ) -> Result<(), SqlError> {
        self.with_context(engine, |worker, engine| {
            worker.trigger_response.clear();
            let mut responder = Responder::new(&mut worker.trigger_response);
            let result = engine.subscription_copy_finish(
                setup,
                &mut worker.txn,
                &worker.guc,
                &mut worker.cursors,
                &mut worker.sqlprep,
                &mut responder,
                crate::sql::SubscriptionCopyWorkspace::new(
                    &mut worker.arena,
                    &mut worker.copy_transition_scratch,
                ),
            );
            worker.copy_transition_scratch.clear();
            worker.sqlprep.clear_request_type_inputs();
            result
        })
    }

    pub(crate) fn finish_bootstrap(
        &mut self,
        engine: &mut crate::sql::Engine,
        confirmed_lsn: u64,
    ) -> Result<(), SqlError> {
        self.with_context(engine, |worker, engine| {
            let advanced =
                engine.stage_subscription_advance(&mut worker.txn, worker.stream, confirmed_lsn)?;
            if !advanced {
                return Err(Self::protocol_error(
                    "subscription bootstrap frontier did not advance",
                ));
            }
            match worker.commit(engine) {
                Err(error)
                    if error.sqlstate == sqlstate::INTERNAL_IO_WAIT
                        && worker.txn.staged_commit().is_some() => {}
                result => result?,
            }
            if worker.txn.staged_commit().is_some() {
                worker.pending_commit = Some((confirmed_lsn, false));
            }
            engine.commit_wal()?;
            engine.finish_pending_transaction(&mut worker.txn, &worker.guc)?;
            worker.pending_commit = None;
            worker.confirmed_lsn = confirmed_lsn;
            Ok(())
        })
    }

    /// Rebinds a preallocated worker after its former transport has stopped.
    /// The worker must be idle, so no transaction, row lock, relation mapping,
    /// or arena reference can cross a subscription identity change.
    pub(crate) fn bind(
        &mut self,
        stream: crate::storage::SubscriptionStream,
        confirmed_lsn: u64,
        behavior: crate::storage::SubscriptionBehavior,
    ) -> Result<(), SqlError> {
        if self.remote != RemoteTransaction::Idle || self.txn.is_active() {
            return Err(Self::protocol_error(
                "subscription worker cannot change binding during a remote transaction",
            ));
        }
        self.stream = stream;
        self.confirmed_lsn = confirmed_lsn;
        self.behavior = behavior;
        self.relations.clear();
        self.arena.reset();
        self.trigger_response.clear();
        self.copy_transition_scratch.clear();
        Ok(())
    }

    pub fn unbind(&mut self) {
        debug_assert_eq!(self.remote, RemoteTransaction::Idle);
        debug_assert!(!self.txn.is_active());
        self.stream = crate::storage::SubscriptionStream::EMPTY;
        self.confirmed_lsn = 0;
        self.relations.clear();
        self.arena.reset();
        self.trigger_response.clear();
        self.copy_transition_scratch.clear();
    }

    /// Stops a worker at a transport boundary.  Losing a publisher connection
    /// must roll back its incomplete remote transaction before the fixed slot
    /// can be rebound and replayed from the durable acknowledgement frontier.
    pub fn stop(&mut self, engine: &mut crate::sql::Engine) {
        self.abort(engine);
    }

    fn protocol_error(message: &'static str) -> SqlError {
        sql_err!(sqlstate::PROTOCOL_VIOLATION, "{message}")
    }

    fn abort(&mut self, engine: &mut crate::sql::Engine) {
        let owner = crate::store::ReadOwner(
            (2u128 << 96)
                | ((self.stream.database_oid().get() as u32 as u128) << 64)
                | self.stream.slot() as u128,
        );
        engine.cancel_read_owner(owner);
        engine.forget_statement_reads(owner);
        if self.txn.staged_commit().is_some() {
            // The commit boundary is irreversible. Its startup queue owner
            // survives a disconnected publisher until publication resolves.
            return;
        }
        if self.txn.is_active() {
            engine.rollback_txn(&mut self.txn, &self.guc);
        }
        self.cursors.on_rollback();
        self.sqlprep.clear_request_type_inputs();
        self.remote = RemoteTransaction::Idle;
        self.arena.reset();
        self.copy_transition_scratch.clear();
    }

    fn require_message_xid(&self, xid: Option<u32>) -> Result<(), SqlError> {
        match (self.remote, xid) {
            (
                RemoteTransaction::Streaming {
                    segment_open: true, ..
                },
                Some(_),
            ) => Ok(()),
            (RemoteTransaction::Applying { .. } | RemoteTransaction::Skipping { .. }, None) => {
                Ok(())
            }
            _ => Err(Self::protocol_error(
                "subscription message transaction identity does not match the active transaction",
            )),
        }
    }

    fn begin_message_subtransaction(
        &mut self,
        engine: &mut crate::sql::Engine,
        xid: Option<u32>,
    ) -> Result<(), SqlError> {
        self.require_message_xid(xid)?;
        if let (
            RemoteTransaction::Streaming {
                xid: top,
                segment_open: true,
            },
            Some(message),
        ) = (self.remote, xid)
            && message != top
        {
            engine.begin_subscription_subtransaction(&mut self.txn, &self.guc, message)?;
        }
        Ok(())
    }

    fn apply_message(
        &mut self,
        engine: &mut crate::sql::Engine,
        frame_end_lsn: u64,
        message: Message<'_>,
    ) -> Result<ApplyResult, SqlError> {
        match message {
            Message::Begin { final_lsn, .. } => {
                if self.remote != RemoteTransaction::Idle {
                    return Err(Self::protocol_error(
                        "subscription received BEGIN before the prior transaction committed",
                    ));
                }
                if final_lsn <= self.confirmed_lsn {
                    self.remote = RemoteTransaction::Skipping {
                        final_lsn,
                        configured: false,
                    };
                } else if self.behavior.skip_lsn == Some(final_lsn) {
                    engine.begin_subscription_apply(
                        self.stream.database_oid(),
                        &mut self.txn,
                        &self.guc,
                    )?;
                    self.remote = RemoteTransaction::Skipping {
                        final_lsn,
                        configured: true,
                    };
                } else {
                    engine.begin_subscription_apply(
                        self.stream.database_oid(),
                        &mut self.txn,
                        &self.guc,
                    )?;
                    self.remote = RemoteTransaction::Applying { final_lsn };
                }
                Ok(ApplyResult::None)
            }
            Message::Commit {
                commit_lsn,
                end_lsn,
            } => match self.remote {
                // XLogData's walEnd is the publisher's current WAL frontier,
                // which may be ahead of this transaction's commit end.
                RemoteTransaction::Applying { final_lsn }
                    if commit_lsn == final_lsn && end_lsn <= frame_end_lsn =>
                {
                    if !engine.stage_subscription_advance(&mut self.txn, self.stream, end_lsn)? {
                        return Err(Self::protocol_error(
                            "subscription received a non-monotonic commit after apply began",
                        ));
                    }
                    self.commit_remote(engine, end_lsn, false)
                }
                RemoteTransaction::Skipping {
                    final_lsn,
                    configured: false,
                } if commit_lsn == final_lsn && end_lsn <= self.confirmed_lsn => {
                    self.remote = RemoteTransaction::Idle;
                    self.arena.reset();
                    Ok(ApplyResult::Acknowledge {
                        flushed_lsn: self.confirmed_lsn,
                        reply_requested: false,
                    })
                }
                RemoteTransaction::Skipping {
                    final_lsn,
                    configured: true,
                } if commit_lsn == final_lsn && end_lsn <= frame_end_lsn => {
                    engine.stage_subscription_skip(
                        &mut self.txn,
                        self.stream,
                        final_lsn,
                        end_lsn,
                    )?;
                    self.commit_remote(engine, end_lsn, true)
                }
                _ => Err(sql_err!(
                    sqlstate::PROTOCOL_VIOLATION,
                    "subscription COMMIT is not valid for the active apply transaction (commit end {}, frame end {})",
                    end_lsn,
                    frame_end_lsn
                )),
            },
            Message::Origin { name, .. } => {
                if self.behavior.origin != crate::storage::SubscriptionOrigin::Any {
                    return Err(Self::protocol_error(
                        "subscription received an origin despite origin = none",
                    ));
                }
                if name.is_empty()
                    || !matches!(
                        self.remote,
                        RemoteTransaction::Applying { .. }
                            | RemoteTransaction::Skipping { .. }
                            | RemoteTransaction::Streaming {
                                segment_open: true,
                                ..
                            }
                    )
                {
                    return Err(Self::protocol_error(
                        "subscription ORIGIN is outside an active transaction",
                    ));
                }
                Ok(ApplyResult::None)
            }
            Message::Relation { xid, relation } => {
                if xid.is_some() {
                    self.require_message_xid(xid)?;
                }
                engine.register_subscription_relation(&mut self.relations, &self.txn, relation)?;
                Ok(ApplyResult::None)
            }
            Message::Insert {
                xid,
                relation_id,
                new,
            } => {
                self.begin_message_subtransaction(engine, xid)?;
                if matches!(self.remote, RemoteTransaction::Skipping { .. }) {
                    return Ok(ApplyResult::None);
                }
                if !matches!(
                    self.remote,
                    RemoteTransaction::Applying { .. }
                        | RemoteTransaction::Streaming {
                            segment_open: true,
                            ..
                        }
                ) {
                    return Err(Self::protocol_error(
                        "subscription INSERT is outside BEGIN/COMMIT",
                    ));
                }
                self.trigger_response.clear();
                let mut responder = Responder::new(&mut self.trigger_response);
                responder.begin_discard_query_output(ExplainSerialize::None);
                let result = {
                    let session = crate::sql::SubscriptionSession::new(
                        &self.guc,
                        &mut self.sqlprep,
                        &mut self.cursors,
                        &mut responder,
                    );
                    let binding = engine.resolve_subscription_relation(
                        &mut self.relations,
                        &self.txn,
                        relation_id,
                    )?;
                    engine.apply_subscription_insert(
                        &mut self.txn,
                        self.stream,
                        binding,
                        new,
                        &self.arena,
                        session,
                    )
                };
                let _ = responder.finish_discard_query_output();
                result?;
                Ok(ApplyResult::None)
            }
            Message::Update {
                xid,
                relation_id,
                identity,
                new,
            } => {
                self.begin_message_subtransaction(engine, xid)?;
                if matches!(self.remote, RemoteTransaction::Skipping { .. }) {
                    return Ok(ApplyResult::None);
                }
                if !matches!(
                    self.remote,
                    RemoteTransaction::Applying { .. }
                        | RemoteTransaction::Streaming {
                            segment_open: true,
                            ..
                        }
                ) {
                    return Err(Self::protocol_error(
                        "subscription UPDATE is outside BEGIN/COMMIT",
                    ));
                }
                self.trigger_response.clear();
                let mut responder = Responder::new(&mut self.trigger_response);
                responder.begin_discard_query_output(ExplainSerialize::None);
                let result = {
                    let session = crate::sql::SubscriptionSession::new(
                        &self.guc,
                        &mut self.sqlprep,
                        &mut self.cursors,
                        &mut responder,
                    );
                    let binding = engine.resolve_subscription_relation(
                        &mut self.relations,
                        &self.txn,
                        relation_id,
                    )?;
                    engine.apply_subscription_update(
                        &mut self.txn,
                        self.stream,
                        binding,
                        crate::sql::exec::ReplicationUpdate { identity, new },
                        &self.arena,
                        session,
                    )
                };
                let _ = responder.finish_discard_query_output();
                result?;
                Ok(ApplyResult::None)
            }
            Message::Delete {
                xid,
                relation_id,
                old,
            } => {
                self.begin_message_subtransaction(engine, xid)?;
                if matches!(self.remote, RemoteTransaction::Skipping { .. }) {
                    return Ok(ApplyResult::None);
                }
                if !matches!(
                    self.remote,
                    RemoteTransaction::Applying { .. }
                        | RemoteTransaction::Streaming {
                            segment_open: true,
                            ..
                        }
                ) {
                    return Err(Self::protocol_error(
                        "subscription DELETE is outside BEGIN/COMMIT",
                    ));
                }
                self.trigger_response.clear();
                let mut responder = Responder::new(&mut self.trigger_response);
                responder.begin_discard_query_output(ExplainSerialize::None);
                let result = {
                    let session = crate::sql::SubscriptionSession::new(
                        &self.guc,
                        &mut self.sqlprep,
                        &mut self.cursors,
                        &mut responder,
                    );
                    let binding = engine.resolve_subscription_relation(
                        &mut self.relations,
                        &self.txn,
                        relation_id,
                    )?;
                    engine.apply_subscription_delete(
                        &mut self.txn,
                        self.stream,
                        binding,
                        old,
                        &self.arena,
                        session,
                    )
                };
                let _ = responder.finish_discard_query_output();
                result?;
                Ok(ApplyResult::None)
            }
            // Relation carries the complete OID/type-modifier contract used by
            // row application.  A Type frame contains no relation membership
            // or row state, so its successful typed decode has no local state
            // transition to make.
            Message::Type { xid, .. } => {
                if xid.is_some() {
                    self.require_message_xid(xid)?;
                }
                Ok(ApplyResult::None)
            }
            Message::Truncate { xid, truncate } => {
                self.begin_message_subtransaction(engine, xid)?;
                if matches!(self.remote, RemoteTransaction::Skipping { .. }) {
                    return Ok(ApplyResult::None);
                }
                if !matches!(
                    self.remote,
                    RemoteTransaction::Applying { .. }
                        | RemoteTransaction::Streaming {
                            segment_open: true,
                            ..
                        }
                ) {
                    return Err(Self::protocol_error(
                        "subscription TRUNCATE is outside BEGIN/COMMIT",
                    ));
                }
                let tables = self
                    .arena
                    .alloc_slice_with(truncate.relation_ids().len(), |_| 0usize)
                    .map_err(|_| {
                        sql_err!(
                            sqlstate::PROGRAM_LIMIT_EXCEEDED,
                            "subscription TRUNCATE arena exhausted"
                        )
                    })?;
                for (index, relation_id) in truncate.relation_ids().enumerate() {
                    tables[index] = engine
                        .resolve_subscription_relation(&mut self.relations, &self.txn, relation_id)?
                        .table_slot();
                }
                engine.apply_subscription_truncate(
                    &mut self.txn,
                    self.stream,
                    &tables[..truncate.relation_ids().len()],
                    truncate.cascade,
                    truncate.restart_identity,
                    &self.arena,
                )?;
                Ok(ApplyResult::None)
            }
            Message::LogicalMessage {
                xid, transactional, ..
            } => {
                if xid.is_some() {
                    self.require_message_xid(xid)?;
                }
                if transactional
                    && !matches!(
                        self.remote,
                        RemoteTransaction::Applying { .. }
                            | RemoteTransaction::Skipping { .. }
                            | RemoteTransaction::Streaming {
                                segment_open: true,
                                ..
                            }
                    )
                {
                    return Err(Self::protocol_error(
                        "subscription transactional MESSAGE is outside BEGIN/COMMIT",
                    ));
                }
                Ok(ApplyResult::None)
            }
            Message::StreamStart { xid, first_segment } => {
                match self.remote {
                    RemoteTransaction::Idle if first_segment => {
                        engine.begin_subscription_apply(
                            self.stream.database_oid(),
                            &mut self.txn,
                            &self.guc,
                        )?;
                        self.remote = RemoteTransaction::Streaming {
                            xid,
                            segment_open: true,
                        };
                    }
                    RemoteTransaction::Streaming {
                        xid: active,
                        segment_open: false,
                    } if active == xid && !first_segment => {
                        self.remote = RemoteTransaction::Streaming {
                            xid,
                            segment_open: true,
                        };
                    }
                    _ => {
                        return Err(Self::protocol_error(
                            "subscription STREAM START is not valid for the active transaction",
                        ));
                    }
                }
                Ok(ApplyResult::None)
            }
            Message::StreamStop => {
                let RemoteTransaction::Streaming {
                    xid,
                    segment_open: true,
                } = self.remote
                else {
                    return Err(Self::protocol_error(
                        "subscription STREAM STOP has no open segment",
                    ));
                };
                self.remote = RemoteTransaction::Streaming {
                    xid,
                    segment_open: false,
                };
                Ok(ApplyResult::None)
            }
            Message::StreamCommit {
                xid,
                commit_lsn,
                end_lsn,
            } => {
                let RemoteTransaction::Streaming {
                    xid: active,
                    segment_open: false,
                } = self.remote
                else {
                    return Err(Self::protocol_error(
                        "subscription STREAM COMMIT has no stopped transaction",
                    ));
                };
                if active != xid || commit_lsn > end_lsn || end_lsn > frame_end_lsn {
                    return Err(Self::protocol_error(
                        "subscription STREAM COMMIT has an invalid transaction identity or LSN",
                    ));
                }
                if !engine.stage_subscription_advance(&mut self.txn, self.stream, end_lsn)? {
                    return Err(Self::protocol_error(
                        "subscription received a non-monotonic streamed commit",
                    ));
                }
                self.commit_remote(engine, end_lsn, false)
            }
            Message::StreamAbort { xid, subxid, .. } => {
                let RemoteTransaction::Streaming { xid: active, .. } = self.remote else {
                    return Err(Self::protocol_error(
                        "subscription STREAM ABORT has no active streamed transaction",
                    ));
                };
                if active != xid {
                    return Err(Self::protocol_error(
                        "subscription STREAM ABORT targets another transaction",
                    ));
                }
                if subxid == xid {
                    self.abort(engine);
                } else if !engine.rollback_subscription_subtransaction(
                    &mut self.txn,
                    &self.guc,
                    subxid,
                )? {
                    return Err(Self::protocol_error(
                        "subscription STREAM ABORT targets an unknown subtransaction",
                    ));
                }
                Ok(ApplyResult::None)
            }
        }
    }

    /// Consumes one fully decoded receive frame.  A failed frame aborts the
    /// active local transaction before it escapes, so reconnect/replay starts
    /// at the last acknowledged durable position.
    pub fn receive(
        &mut self,
        engine: &mut crate::sql::Engine,
        frame: CopyData<'_>,
    ) -> Result<ApplyResult, SqlError> {
        if self.awaiting_durability() {
            return Err(Self::protocol_error(
                "subscription read before pending commit completed",
            ));
        }
        self.with_context(engine, |worker, engine| {
            let result = match frame {
                CopyData::XLogData {
                    end_lsn, message, ..
                } => {
                    // A failed change aborts the transaction for replay from
                    // its durable frontier. No change's scratch spans frames.
                    worker.arena.reset();
                    worker.apply_message(engine, end_lsn, message)
                }
                CopyData::PrimaryKeepalive {
                    end_lsn: _,
                    reply_requested,
                } => Ok(ApplyResult::Acknowledge {
                    flushed_lsn: worker.confirmed_lsn,
                    reply_requested,
                }),
            };
            if result.is_err() {
                worker.abort(engine);
            }
            result
        })
    }
}
