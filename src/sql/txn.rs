//! Per-connection transaction state.
//!
//! Semantics: PostgreSQL MVCC snapshots plus bounded transaction locking. A
//! statement outside an explicit
//! block runs in an implicit transaction spanning its whole simple-query
//! message (so an error rolls the entire message back, as PostgreSQL
//! does). Writers see their own changes; everyone else sees the last
//! committed image; conflicting row locks park the connection without
//! blocking the single-threaded reactor.

use crate::mem::budget::{Budget, BudgetError};
use crate::mem::buffer::FixedBuf;
use crate::mem::fixed_vec::FixedVec;
use crate::sql::eval::sqlstate;
use crate::sql_err;
use crate::storage::{ColumnSet, Storage};
use crate::util::StackStr;

use super::ast::TransactionIsolation;
use super::eval::SqlError;

/// The immutable pending append returned by `write_pending`.
pub type PriorPending = crate::storage::PendingWriteUndo;

/// A named savepoint: the transaction's undo marks when it was established.
#[derive(Clone)]
pub struct Savepoint {
    pub name: StackStr<63>,
    pub read_only: bool,
    pub read_only_source: bool,
    pub touched_mark: usize,
    pub truncate_mark: usize,
    pub ddl_mark: usize,
    pub statistics_mark: usize,
    pub wal_mark: usize,
    /// Shared table/row lock acquisition clock at savepoint creation.
    pub lock_mark: u64,
    pub(crate) cursor_mark: Option<super::cursor::CursorCreationMark>,
    /// Pending-notification and pending-listen-op lengths (and the notification
    /// payload-buffer offset) at savepoint time, so ROLLBACK TO discards the
    /// notifications/registrations a rolled-back subtransaction produced, as
    /// PostgreSQL does.
    pub notify_mark: usize,
    pub notify_payload_mark: usize,
    pub listen_mark: usize,
    pub subscription_advance_mark: usize,
    pub constraint_mode_mark: usize,
    pub constraint_rename_mark: usize,
    pub trigger_event_mark: crate::sql::trigger_events::TriggerEventMark,
    pub pending_row_event_mark: u64,
    pub statement_table_mark: u64,
    /// The `failed` flag at savepoint time, restored on ROLLBACK TO.
    pub failed: bool,
}

/// Undo positions captured at a statement boundary. Unlike a SQL savepoint it
/// has no name and does not consume the savepoint pool.
#[derive(Clone, Copy)]
pub(crate) struct StatementMark {
    txid: u32,
    pub touched: usize,
    pub truncates: usize,
    pub ddl: usize,
    pub statistics: usize,
    pub wal: usize,
    pub lock: u64,
    pub notifications: usize,
    pub notification_payload: usize,
    pub listen_ops: usize,
    pub subscription_advances: usize,
    pub constraint_modes: usize,
    pub constraint_renames: usize,
    pub trigger_events: crate::sql::trigger_events::TriggerEventMark,
    pub pending_row_events: u64,
    pub statement_tables: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TransactionEffectMark([u64; 13]);

#[derive(Clone, Copy)]
pub(super) struct WriteCompletionBoundary {
    pub(super) mark: StatementMark,
    pub(super) command: u32,
    pub(super) depth: u16,
    /// The owner keeps its frame across a wait. A function called from a
    /// statement that restarts on a wait still takes its writes' AFTER work,
    /// so those triggers run on the engine, but nothing in it is retained.
    pub(super) retained: bool,
    /// The write is a top-level statement: its completion also runs the
    /// transaction's immediate constraint checks, so a wait in them keeps
    /// the finished AFTER events instead of running the statement again.
    pub(super) statement_end: bool,
    /// The write is one step of a rule-rewritten statement: its suspended
    /// completion finishes the step, and the statement runs another attempt
    /// for the steps after it.
    pub(super) step: bool,
}

impl TxnState {
    /// A frame that keeps its execution across a wait owns this command.
    pub(super) fn retains_write_frame(&self) -> bool {
        self.write_completion_boundary
            .is_some_and(|boundary| boundary.retained)
    }
}

pub(crate) fn establish_savepoint(
    storage: &Storage,
    txn: &mut TxnState,
    guc: &super::guc::GucState,
    name: &str,
    wal_mark: usize,
    cursor_mark: Option<super::cursor::CursorCreationMark>,
) -> Result<usize, SqlError> {
    txn.savepoint(name, wal_mark, storage.lock_mark(), cursor_mark)?;
    let index = txn.savepoint_index(name).expect("new savepoint is present");
    storage.set_cumulative_transaction_nest_level(txn.txid, index + 2);
    guc.savepoint();
    txn.publish_foreign_statement_context(storage)?;
    Ok(index)
}

pub(crate) fn release_savepoint(
    storage: &Storage,
    txn: &mut TxnState,
    guc: &super::guc::GucState,
    index: usize,
) -> Result<(), SqlError> {
    let savepoint = txn.savepoint_at(index);
    super::foreign::release_savepoint(storage, txn.txid, savepoint.name.as_str())?;
    storage.finish_cumulative_subtransactions(txn.txid, index + 2, true);
    storage.set_cumulative_transaction_nest_level(txn.txid, index + 1);
    txn.release_savepoints_from(index);
    guc.release_savepoints_from(index);
    txn.publish_foreign_statement_context(storage)?;
    Ok(())
}

pub const DEFAULT_MAX_SAVEPOINTS: usize = 16;
pub const DEFAULT_MAX_LARGE_OBJECT_DESCRIPTORS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LargeObjectDescriptorMode {
    pub readable: bool,
    pub writable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LargeObjectDescriptor {
    pub oid: crate::storage::LargeObjectOid,
    pub position: i64,
    pub mode: LargeObjectDescriptorMode,
    opened_savepoint_depth: usize,
    active: bool,
}

impl LargeObjectDescriptor {
    const EMPTY: Self = Self {
        oid: crate::storage::LargeObjectOid::parse(1).expect("one is a valid OID"),
        position: 0,
        mode: LargeObjectDescriptorMode {
            readable: false,
            writable: false,
        },
        opened_savepoint_depth: 0,
        active: false,
    };
}
// Trigger routines recurse through the bounded statement executor. Keep the
// SQL limit below the smallest supported thread stack's native-frame limit.
pub const MAX_TRIGGER_NESTING: u16 = 16;
pub const MAX_RULE_NESTING: usize = 16;
const DEFAULT_MAX_TRUNCATE_TABLES: usize = 16;

/// One SQL TRUNCATE command, retained until commit so durable logical
/// decoding preserves its statement-level semantics instead of inferring them
/// from the row deletes used by the heap.
#[derive(Clone)]
pub(crate) struct TruncateEvent {
    scope: crate::storage::RuntimeInputScope,
    pub command_id: u32,
    targets: crate::mem::lease_pool::SharedSlice<crate::storage::TruncateTarget>,
    pub cascade: bool,
    pub restart_identity: bool,
}

impl TruncateEvent {
    pub(crate) fn target_count(&self) -> usize {
        self.targets.len()
    }

    pub(crate) fn target_slot(&self, index: usize) -> usize {
        usize::from(self.targets[index].slot)
    }

    fn plan_event(&self, created_at: u64) -> super::plan_invalidations::PlanInvalidationEvent {
        super::plan_invalidations::PlanInvalidationEvent {
            scope: self.scope,
            change: super::plan_invalidations::CatalogPlanChange {
                global: false,
                roles: false,
            },
            selected: Some(crate::storage::SelectedPlanTarget::Relation { created_at }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnMode {
    /// No transaction in progress.
    Idle,
    /// Started automatically for a statement/message.
    Implicit,
    /// An extended Execute completed; later commands share the block until Sync.
    ImplicitBlock,
    /// BEGIN was issued.
    Explicit,
}

#[derive(Clone, Copy, Default)]
struct TransactionSources {
    isolation: bool,
    read_only: bool,
    deferrable: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct TransactionConfiguration {
    isolation: TransactionIsolation,
    read_only: bool,
    deferrable: bool,
    sources: TransactionSources,
}

#[must_use]
pub(crate) struct TriggerSqlScope<'txn> {
    transaction: &'txn mut TxnState,
    parent_command: u32,
    parent_depth: u16,
    _snapshot: crate::storage::ReadSnapshotScope,
}

/// One unfinished nested command, independent of its worker and stack frame.
pub(crate) struct SuspendedTriggerSql {
    transaction: u32,
    identity: super::ExecutionIdentity,
    parent_command: u32,
    parent_depth: u16,
    command: u32,
    depth: u16,
    snapshot: crate::storage::SavedReadSnapshot,
}

impl TriggerSqlScope<'_> {
    pub(crate) fn suspend(self) -> SuspendedTriggerSql {
        SuspendedTriggerSql {
            transaction: self.transaction.txid,
            identity: super::execution_identity(),
            parent_command: self.parent_command,
            parent_depth: self.parent_depth,
            command: self.transaction.command_id,
            depth: self.transaction.trigger_depth,
            snapshot: self._snapshot.capture_current(),
        }
    }
}

impl SuspendedTriggerSql {
    #[expect(
        clippy::result_large_err,
        reason = "failed attachment returns the original command owner without allocating"
    )]
    pub(crate) fn resume(
        self,
        transaction: &mut TxnState,
    ) -> Result<TriggerSqlScope<'_>, (Self, SqlError)> {
        if transaction.failed
            || transaction.mode == TxnMode::Idle
            || transaction.txid != self.transaction
            || super::execution_identity() != self.identity
            || transaction.command_id != self.parent_command
            || transaction.trigger_depth != self.parent_depth
            || transaction.command_counter < self.command
        {
            return Err((
                self,
                sql_err!(
                    sqlstate::SERIALIZATION_FAILURE,
                    "suspended nested SQL belongs to a different command"
                ),
            ));
        }
        transaction.command_id = self.command;
        transaction.trigger_depth = self.depth;
        Ok(TriggerSqlScope {
            transaction,
            parent_command: self.parent_command,
            parent_depth: self.parent_depth,
            _snapshot: self.snapshot.resume(),
        })
    }
}

impl core::ops::Deref for TriggerSqlScope<'_> {
    type Target = TxnState;
    fn deref(&self) -> &TxnState {
        self.transaction
    }
}

impl core::ops::DerefMut for TriggerSqlScope<'_> {
    fn deref_mut(&mut self) -> &mut TxnState {
        self.transaction
    }
}

impl Drop for TriggerSqlScope<'_> {
    fn drop(&mut self) {
        self.transaction.command_id = self.parent_command;
        self.transaction.trigger_depth = self.parent_depth;
    }
}

// Utility commands retain their invocation context even without a row snapshot.
pub(super) struct SuspendedStatement {
    pub(super) lease: Option<crate::storage::StatementSnapshotLease>,
    command: u32,
    clock: super::datetime::StatementClock,
    deadline: i64,
    context: super::exec::PlpgsqlTransactionContext,
}

pub(crate) fn validate_isolation_mode(
    mode: crate::config::TransactionMode,
    isolation: super::ast::TransactionIsolation,
) -> Result<(), super::eval::SqlError> {
    if mode == crate::config::TransactionMode::Locking
        && matches!(
            isolation,
            super::ast::TransactionIsolation::RepeatableRead
                | super::ast::TransactionIsolation::Serializable
        )
    {
        return Err(crate::sql_err!(
            super::eval::sqlstate::FEATURE_NOT_SUPPORTED,
            "transaction_mode = locking supports READ COMMITTED and READ UNCOMMITTED only"
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommitTarget {
    Ordinary,
    Utility(super::UtilityCommand),
    ConcurrentIndex {
        command: u64,
        phase: super::concurrent_index::CommitPhase,
    },
    Prepare {
        slot: usize,
        gid: super::ast::PreparedTransactionId,
    },
    CommitPrepared {
        slot: usize,
        gid: super::ast::PreparedTransactionId,
    },
    RollbackPrepared {
        slot: usize,
        gid: super::ast::PreparedTransactionId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommitBarrier {
    NoJournal,
    Journal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StagedCommit {
    pub lsn: u64,
    pub barrier: CommitBarrier,
    pub queue: Option<super::commit::Ticket>,
    pub target: CommitTarget,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitPreparationStep {
    Deferred,
    HoldCursors,
    DeferredAfterCursors,
}

/// A check may use a newer snapshot for validation than for its command rows.
pub(super) struct CommitConstraintSnapshot {
    pub(super) command: crate::storage::StatementSnapshotLease,
    pub(super) validation: crate::storage::ValidationRead,
}

/// A pending check keeps its snapshots. A pending trigger keeps its replay
/// position. Completed events keep their queue receipts.
#[derive(Default)]
pub(super) struct CommitConstraintProgress {
    pub(super) next: u64,
    pub(super) snapshot: Option<CommitConstraintSnapshot>,
    pub(super) replay: Option<super::sequence::StatementReplayStart>,
}

struct CommitPreparation {
    clock: super::datetime::StatementClock,
    deadline: i64,
    read_owner: Option<crate::store::ReadOwner>,
    step: CommitPreparationStep,
    constraints: Option<CommitConstraintProgress>,
}

#[derive(Clone, Copy)]
struct CommitAdmission {
    target: CommitTarget,
    clock: super::datetime::StatementClock,
    deadline: i64,
    prepared_locks_staged: bool,
    prepared_resolution_staged: bool,
    wal_prefix: usize,
}

#[derive(Clone, Copy)]
pub(super) struct CommitControl {
    mode: TxnMode,
    txid: u32,
    isolation: TransactionIsolation,
    read_only: bool,
    deferrable: bool,
    replication_apply: bool,
    snapshot_lsn: Option<u64>,
    snapshot_taken: bool,
    transaction_start: Option<i64>,
    command_id: u32,
    command_counter: u32,
}

pub(super) struct CacheCapacityWait {
    pub(super) failure_epoch: Option<u64>,
    pub(super) clock: super::datetime::StatementClock,
    pub(super) deadline: i64,
    pub(super) context: super::exec::PlpgsqlTransactionContext,
}

pub struct TxnState {
    plan_invalidations: Option<std::sync::Arc<super::plan_invalidations::LocalPlanInvalidations>>,
    staged_commit: Option<StagedCommit>,
    commit_admission: Option<CommitAdmission>,
    commit_preparation: Option<CommitPreparation>,
    pub(super) catalog_history: Option<crate::storage::CatalogHistoryBatch>,
    pub mode: TxnMode,
    /// An error occurred inside an explicit block: everything until
    /// COMMIT/ROLLBACK fails with 25P02.
    pub failed: bool,
    // One SQL command can commit several transactions. A caught cancellation
    // stays consumed until the command ends, including across those commits.
    statement_timeout_consumed: bool,
    /// The CommandComplete of a simple Query's statement (by its position in
    /// the message) that waits for that statement's transaction boundary.
    /// It survives a wait for the commit, so it outlives the transaction.
    pub(crate) held_command_complete: Option<(
        usize,
        crate::util::StackStr<{ crate::pg::respond::COMMAND_TAG_MAX }>,
    )>,
    pub txid: u32,
    /// The isolation level promised to this transaction. READ COMMITTED takes
    /// a fresh durable-LSN snapshot per statement; REPEATABLE READ pins the
    /// first data statement's snapshot until commit or rollback.
    pub isolation: TransactionIsolation,
    pub read_only: bool,
    pub deferrable: bool,
    sources: TransactionSources,
    /// True only while pgoutput applies one remote transaction: subscription
    /// bookkeeping and target checks require it. Trigger, rule and foreign key
    /// selection follow the worker's `session_replication_role` instead.
    pub replication_apply: bool,
    /// An exclusive step worked in this transaction, so it may hold effects;
    /// every later step of it runs exclusively too (see `sql::step_gate`).
    exclusive_work: bool,
    extension_script: bool,
    snapshot_lsn: Option<u64>,
    snapshot_taken: bool,
    transaction_start: Option<i64>,
    suspended_statement: Option<SuspendedStatement>,
    pub(super) write_completion_boundary: Option<WriteCompletionBoundary>,
    /// The statement (trigger depth, command) whose data-modifying `WITH`
    /// sub-statement is running: its foreign key checks wait for the whole
    /// statement's end, as PostgreSQL fires them after the main statement.
    pub(crate) with_sub_statement: Option<(u16, u32)>,
    pub(super) pending_write_completion: Option<super::exec::SuspendedWriteCompletion>,
    /// The top-level `CALL` or `DO` body waiting at a saved statement. It
    /// outlives transactions the body commits; ending the statement releases it.
    pub(super) pending_procedure: Option<super::exec::SuspendedProcedure>,
    /// The top-level write waiting inside its rows; its next run continues
    /// at the unfinished row. Ending or canceling the statement releases it.
    retained_write: Option<super::exec::RetainedWrite>,
    /// The snapshot of the foreign key check that made the running statement
    /// wait for a parent row's lock; that check runs again under it.
    awaited_parent_read: Option<(ParentCheck, crate::storage::ValidationRead)>,
    /// Saved procedure bodies currently running, and whether a wait inside
    /// one reached a position no saved frame can own, so the whole statement
    /// must instead roll back and run again.
    pub(super) running_procedures: u16,
    pub(super) procedure_restart: bool,
    pub(super) cache_capacity_wait: Option<CacheCapacityWait>,
    pub(super) checkpoint_request: Option<crate::checkpoint::CheckpointRequest>,
    /// The checkpoint the suspended statement, which found the memtable
    /// full, waits for; the statement runs again once it publishes. It
    /// survives the rollback of an implicit transaction the statement ran in.
    memtable_wait: core::cell::Cell<Option<crate::checkpoint::CheckpointRequest>>,
    /// Current statement identity. Snapshot K sees own writes with identifiers
    /// below K. Nested SQL temporarily uses a separately issued identity.
    command_id: u32,
    /// The greatest issued identity, including nested commands whose caller
    /// context has already been restored. Identities are never reused.
    command_counter: u32,
    /// Nested trigger-side SQL is bounded independently of row and arena
    /// capacity so a self-referential trigger cannot consume the call stack.
    trigger_depth: u16,
    rule_depth: u8,
    /// A concurrent partition detach published its first durable phase. The
    /// protocol executor commits that phase before it parks for finalization.
    concurrent_partition_detach_pending: bool,
    pub(super) concurrent_index: Option<super::concurrent_index::Command>,
    pub(super) immediate_index_utility: Option<super::UtilityCommand>,
    /// Every row write, in order: (table slot, rowid, pending image before the
    /// write). Recorded per write (not per row) so `ROLLBACK TO SAVEPOINT` can
    /// reverse-replay to any earlier point.
    touched: FixedVec<(u32, u64, PriorPending)>,
    truncates: FixedVec<TruncateEvent>,
    truncate_wal_tables: FixedBuf,
    /// DDL performed in this transaction, for rollback.
    ddl: FixedVec<DdlUndo>,
    ddl_origins: FixedVec<u32>,
    ddl_plan_events: FixedVec<super::plan_invalidations::PlanInvalidationEvent>,
    ddl_origin: u32,
    next_ddl_origin: u32,
    /// Transaction-private ANALYZE versions, kept outside `DdlUndo`. The
    /// images themselves live in Storage's startup-sized slab; undo needs only
    /// the table whose latest version is popped.
    statistics_undo: FixedVec<StatisticsUndo>,
    /// Active savepoints, innermost last.
    savepoints: FixedVec<Savepoint>,
    /// NOTIFY raised in this transaction, delivered at commit (discarded on
    /// rollback), each stamped with the raising connection's PID. Payload bytes
    /// live in `notify_payloads`, referenced by offset/length so the entry pool
    /// stays compact.
    pending_notifies: FixedVec<crate::sql::notify::BufferedNotify>,
    /// Backing bytes for `pending_notifies` payloads.
    notify_payloads: FixedBuf,
    /// LISTEN/UNLISTEN performed in this transaction, applied to the shared
    /// registry at commit (discarded on rollback).
    pending_listen_ops: FixedVec<crate::sql::notify::ListenOp>,
    /// Publisher positions staged with the local transaction that applied
    /// them.  They are journaled immediately before the transaction marker.
    subscription_advances: FixedVec<crate::storage::SubscriptionAdvance>,
    constraint_modes: FixedVec<ConstraintModeChange>,
    constraint_renames: FixedVec<ConstraintLifecycle>,
    trigger_events: crate::sql::trigger_events::TriggerEventQueue,
    pending_row_events: PendingRowEvents,
    /// Where the event log ended when recent commands began, so a statement's
    /// end scans only the events queued since. A command not listed scans
    /// from the start.
    command_event_starts: [(u32, u64); COMMAND_EVENT_STARTS],
    after_event_owner: Option<AfterEventOwner>,
    statement_tables: [StatementTableEvents; STATEMENT_TABLE_EVENTS],
    statement_table_count: usize,
    statement_table_serial: u64,
    /// The last queued transition row, so a statement that queued none
    /// does not look for them.
    last_transition_row: Option<u64>,
    large_object_descriptors: FixedVec<LargeObjectDescriptor>,
}

/// How to undo one DDL statement.
#[derive(Debug, Clone)]
#[allow(
    clippy::large_enum_variant,
    reason = "CommentSet carries its payload inline (no heap after startup); the undo list is a small fixed pool"
)]
pub(crate) enum DdlUndo {
    TemporaryNamespaceCreated(crate::storage::TemporaryNamespaceIdentity),
    /// CREATE TABLE at this slot — undo by dropping it.
    Created(u32),
    /// DROP TABLE at this slot (rows retained until commit) — undo by
    /// reviving it (and its indexes).
    Dropped(crate::storage::CatalogDdlUndo),
    /// ALTER TABLE appended one pending table-definition version. Row-image
    /// undo is carried by the ordinary touched-row log.
    TableAltered(crate::storage::TableDefinitionChange),
    ViewChanged(crate::storage::ViewPublication),
    ViewDropped(crate::storage::CatalogDdlUndo),
    MatviewPopulationChanged(crate::storage::MatviewPopulationUndo),
    MatviewQueryChanged(crate::storage::MatviewQueryUndo),
    RuleChanged {
        publication: crate::storage::RulePublication,
        prior_table_rule_txid: Option<u32>,
    },
    RuleAltered(crate::storage::RuleAlterUndo),
    RuleDropped(crate::storage::CatalogDdlUndo),
    RoutineChanged(crate::storage::RoutineChange),
    CastCreated(u32),
    CastDropped(u32),
    OperatorCreated(u32),
    OperatorAltered {
        slot: u32,
        prior: Option<crate::storage::PendingOperatorDefinition>,
    },
    OperatorDropped(u32),
    OperatorFamilyCreated(u32),
    OperatorFamilyAltered {
        slot: u32,
        prior: Option<crate::storage::PendingOperatorFamilyDefinition>,
    },
    OperatorFamilyDropped(u32),
    OperatorClassCreated(u32),
    OperatorClassAltered {
        slot: u32,
        prior: Option<crate::storage::PendingOperatorClassDefinition>,
    },
    OperatorClassDropped(u32),
    CollationCreated(u32),
    CollationAltered {
        slot: u32,
        prior: Option<crate::storage::PendingCollationDefinition>,
    },
    CollationDropped(u32),
    ConversionCreated(u32),
    ConversionAltered {
        slot: u32,
        prior: Option<crate::storage::PendingConversionDefinition>,
    },
    ConversionDropped(u32),
    TextSearchCreated(u32),
    TextSearchAltered {
        slot: u32,
        prior: Option<crate::storage::PendingTextSearchDefinition>,
    },
    TextSearchDropped(u32),
    EventTriggerCreated(u32),
    EventTriggerAltered {
        slot: u32,
        prior: Option<crate::storage::PendingEventTriggerDefinition>,
    },
    EventTriggerDropped(u32),
    TriggerCreated(u32),
    TriggerDropped(u32),
    TriggerAltered {
        slot: u32,
        prior: Option<crate::storage::PendingTriggerDefinition>,
    },
    PartitionTriggerAltered {
        slot: u32,
        prior: crate::storage::PartitionTriggerState,
    },
    PolicyCreated(u32),
    PolicyDropped(u32),
    PolicyAltered {
        slot: u32,
        prior: Option<crate::storage::PendingPolicyDefinition>,
    },
    StatisticsCreated(u32),
    StatisticsDropped(u32),
    StatisticsAltered {
        slot: u32,
        prior: Option<crate::storage::PendingExtendedStatisticsDefinition>,
    },
    StatisticsKeysAltered {
        slot: u32,
        prior: Option<crate::storage::PendingExtendedStatisticsKeys>,
    },
    /// CREATE PUBLICATION at this slot.
    PublicationCreated(u32),
    /// DROP PUBLICATION at this slot.
    PublicationDropped(u32),
    /// ALTER PUBLICATION staged a definition visible only to this transaction.
    PublicationAltered {
        slot: u32,
        prior: crate::storage::PublicationAlteration,
    },
    PublicationOwnerChanged {
        slot: u32,
        prior: Option<crate::storage::PendingOwnership>,
    },
    PublicationRenamed {
        slot: u32,
        prior: Option<crate::storage::PendingPublicationName>,
    },
    ForeignDataWrapperCreated(u32),
    ForeignDataWrapperAltered {
        slot: u32,
        prior: Option<
            crate::storage::foreign::PendingForeignDefinition<
                crate::storage::foreign::ForeignDataWrapperDefinition,
            >,
        >,
    },
    ForeignDataWrapperDropped(u32),
    ForeignServerCreated(u32),
    ForeignServerAltered {
        slot: u32,
        prior: Option<
            crate::storage::foreign::PendingForeignDefinition<
                crate::storage::foreign::ForeignServerDefinition,
            >,
        >,
    },
    ForeignServerDropped(u32),
    UserMappingCreated(u32),
    UserMappingAltered {
        slot: u32,
        prior: Option<
            crate::storage::foreign::PendingForeignDefinition<
                crate::storage::foreign::UserMappingDefinition,
            >,
        >,
    },
    UserMappingDropped(u32),
    ForeignTableCreated(u32),
    ForeignTableAltered {
        slot: u32,
        prior: Option<
            crate::storage::foreign::PendingForeignDefinition<
                crate::storage::foreign::ForeignTableDefinition,
            >,
        >,
    },
    ForeignTableDropped(u32),
    ForeignOwnerChanged {
        class: crate::storage::foreign::ForeignObjectClass,
        slot: u32,
        prior: Option<crate::storage::PendingOwnership>,
    },
    SubscriptionCreated(u32),
    SubscriptionDropped(u32),
    SubscriptionEnabled {
        slot: u32,
        prior: Option<crate::storage::PendingSubscriptionEnabled>,
    },
    SubscriptionBootstrapChanged {
        slot: u32,
        prior: Option<crate::storage::PendingSubscriptionBootstrap>,
    },
    SubscriptionRelationsChanged,
    SubscriptionDefinitionChanged {
        slot: u32,
        prior: Option<crate::storage::PendingSubscriptionDefinition>,
    },
    SubscriptionOwnerChanged {
        slot: u32,
        prior: Option<crate::storage::PendingOwnership>,
    },
    SubscriptionRenamed {
        slot: u32,
        prior: Option<crate::storage::PendingSubscriptionName>,
    },
    /// CREATE MATERIALIZED VIEW at this slot — undo by dropping it.
    MatviewChanged(crate::storage::MatviewDdlUndo),
    /// DROP MATERIALIZED VIEW at this slot — undo by reviving it.
    /// Sequence definitions and transactional restarts retain their selected source.
    SequenceChanged(crate::storage::SequenceChange),
    LargeObjectCreated(u32),
    LargeObjectDropped(u32),
    /// CREATE DOMAIN retains its source identity and transaction owner.
    DomainCreated(crate::storage::TypeDdlUndo),
    /// DROP DOMAIN retains its source identity and transaction owner.
    DomainDropped(crate::storage::TypeDdlUndo),
    DomainAltered(crate::storage::DomainAlterUndo),
    /// CREATE TYPE (enum) retains its source identity and transaction owner.
    EnumCreated(crate::storage::TypeDdlUndo),
    /// CREATE TYPE (...): named composites are distinct from anonymous records.
    CompositeCreated(crate::storage::TypeDdlUndo),
    /// ALTER TYPE on a named composite staged a private physical layout.
    CompositeAltered(crate::storage::CompositeAlterUndo),
    /// DROP TYPE retains its source identity and transaction owner.
    CompositeDropped(crate::storage::TypeDdlUndo),
    /// DROP TYPE (enum) retains its source identity and transaction owner.
    EnumDropped(crate::storage::TypeDdlUndo),
    /// ALTER TYPE staged a definition visible only to its transaction.
    EnumAltered(crate::storage::EnumAlterUndo),
    /// CREATE INDEX at this slot — undo by dropping it.
    IndexCreated(u32),
    /// DROP INDEX at this slot — undo by reviving it.
    IndexDropped(u32),
    IndexRenamed {
        slot: u32,
        prior: Option<crate::storage::PendingIndexName>,
    },
    IndexAltered {
        slot: u32,
        prior: Option<crate::storage::PendingIndexDefinition>,
    },
    TablespaceCreated(u32),
    TablespaceAltered {
        slot: u32,
        prior_definition: Option<crate::storage::PendingTablespaceDefinition>,
        prior_owner: Option<crate::storage::PendingOwnership>,
    },
    TablespaceDropped(u32),
    AccessMethodCreated(u32),
    AccessMethodDropped(u32),
    DatabaseCreated(u32),
    DatabaseAltered {
        slot: u32,
        prior_definition: Option<crate::storage::PendingDatabaseDefinition>,
        prior_owner: Option<crate::storage::PendingOwnership>,
    },
    DatabaseDropped(u32),
    /// CREATE SCHEMA at this slot — undo by dropping it.
    SchemaCreated(u32),
    /// DROP SCHEMA at this slot — undo by reviving it.
    SchemaDropped(u32),
    /// ALTER SCHEMA ... RENAME TO changed a schema identity in place.
    SchemaRenamed(crate::storage::SchemaNameUndo),
    ExtensionCreated(u32),
    ExtensionDropped(u32),
    ExtensionAltered {
        slot: u32,
        prior: Option<crate::storage::PendingExtensionDefinition>,
    },
    ExtensionDependencyChanged {
        slot: u32,
        prior: Option<crate::storage::PendingExtensionDependency>,
    },
    ExtensionConfigChanged {
        slot: u32,
        prior: Option<crate::storage::PendingExtensionConfig>,
    },
    /// CREATE/ALTER/DROP ROLE changed one transaction-private role overlay.
    /// Restoring the prior overlay makes repeated changes and savepoints exact.
    RoleChanged {
        slot: u32,
        prior: Option<crate::storage::PendingRole>,
    },
    RoleMembershipChanged {
        slot: u32,
        prior: Option<crate::storage::PendingRoleMembership>,
    },
    RoleSettingChanged {
        slot: u32,
        prior: Option<crate::storage::PendingRoleSetting>,
    },
    SystemSettingChanged {
        slot: u32,
        prior: Option<crate::storage::PendingRoleSetting>,
    },
    ObjectOwnerChanged {
        object: crate::storage::AccessObject,
        prior: Option<crate::storage::PendingOwnership>,
    },
    ObjectAclChanged {
        slot: u32,
        prior: crate::storage::ObjectAclUndo,
    },
    ColumnAclChanged {
        slot: u32,
        prior: Option<crate::storage::PendingAcl>,
    },
    DefaultAclChanged {
        slot: u32,
        prior: Option<crate::storage::PendingDefaultAcl>,
    },
    ParameterAclChanged {
        prior: crate::storage::ParameterAclUndo,
    },
    /// `ALTER FUNCTION` changed a built-in routine's row in this database.
    BuiltinRoutineChanged {
        slot: u16,
        prior: Option<crate::storage::PendingBuiltinRoutine>,
    },
    /// A `COMMENT ON` set or removed an object's comment — undo by restoring
    /// the slot's prior uncommitted overlay. On commit, the overlay is
    /// promoted and journaled.
    CommentSet {
        slot: u32,
        prior: Option<crate::storage::PendingComment>,
    },
    /// A table-constraint rename changed a comment's transaction-local name.
    CommentIdentityChanged {
        slot: u32,
        prior: Option<crate::storage::PendingCommentIdentity>,
    },
}

const DEFAULT_DDL_CAPACITY: usize = 64;
const DEFAULT_MAX_TXN_ANALYZE: usize = 64;
const SUBSCRIPTION_ADVANCES_PER_TXN: usize = 1;
const DEFAULT_MAX_DEFERRED_CONSTRAINTS: usize = 128;

/// A table constraint is versioned across DROP/recreate while a constraint
/// trigger has a stable catalog slot. Keeping these identities distinct means
/// renaming a trigger cannot orphan an already queued firing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConstraintIdentity {
    Table {
        table: u32,
        name: crate::storage::SqlName,
        generation: u16,
    },
    Trigger {
        table: u32,
        slot: u16,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConstraintModeChange {
    /// `None` represents `SET CONSTRAINTS ALL` without expanding catalog state
    /// into the transaction pool.
    pub(crate) constraint: Option<ConstraintIdentity>,
    pub(crate) mode: crate::sql::ast::ConstraintMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeferredTriggerTuple {
    pub(crate) offset: u64,
    pub(crate) length: u32,
}

/// What a queued key check protects: a side of a foreign key, or a
/// deferrable unique or exclusion key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyCheck {
    /// An inserted or updated referencing row's key must have a referenced
    /// row (PostgreSQL's `RI_FKey_check_ins` and `RI_FKey_check_upd`).
    Referencing,
    /// A deleted or re-keyed referenced row's old key must not be referenced
    /// any more (`RI_FKey_noaction_*` and, never deferred, `RI_FKey_restrict_*`).
    Referenced { restrict: bool },
    /// A deleted or re-keyed referenced row's referencing rows are deleted
    /// or rewritten (`RI_FKey_cascade_*`, `RI_FKey_setnull_*`,
    /// `RI_FKey_setdefault_*`), never deferred.
    Action(ReferentialAction),
    /// A written row that met a possible conflict of a deferrable unique or
    /// exclusion key is checked again (PostgreSQL's `unique_key_recheck`,
    /// fired by `PK_ConstraintTrigger_*` or `Unique_ConstraintTrigger_*`).
    Unique,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentCheck {
    Row(ConstraintIdentity),
    Queued {
        index: u64,
        constraint: ConstraintIdentity,
    },
}

/// The rewriting referential actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReferentialAction {
    Cascade,
    SetNull,
    SetDefault,
}

impl KeyCheck {
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Referencing => 1,
            Self::Referenced { restrict: false } => 2,
            Self::Referenced { restrict: true } => 3,
            Self::Action(ReferentialAction::Cascade) => 4,
            Self::Action(ReferentialAction::SetNull) => 5,
            Self::Action(ReferentialAction::SetDefault) => 6,
            Self::Unique => 7,
        }
    }

    pub(crate) const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Referencing),
            2 => Some(Self::Referenced { restrict: false }),
            3 => Some(Self::Referenced { restrict: true }),
            4 => Some(Self::Action(ReferentialAction::Cascade)),
            5 => Some(Self::Action(ReferentialAction::SetNull)),
            6 => Some(Self::Action(ReferentialAction::SetDefault)),
            7 => Some(Self::Unique),
            _ => None,
        }
    }

    /// PostgreSQL creates only the NO ACTION trigger with the constraint's
    /// deferrability; a unique recheck exists only for a deferrable key.
    pub(crate) const fn deferrable(self) -> bool {
        matches!(
            self,
            Self::Referencing | Self::Referenced { restrict: false } | Self::Unique
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeferredTriggerEvent {
    pub(crate) kind: DeferredTriggerKind,
    pub(crate) event: u8,
    pub(crate) updated_columns: ColumnSet,
    pub(crate) old: Option<DeferredTriggerTuple>,
    pub(crate) new: Option<DeferredTriggerTuple>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferredTriggerKind {
    /// `trigger_depth` and `command` name the statement whose end fires an
    /// immediate event: a statement waiting between attempts of its rows
    /// keeps its events from another statement at the same depth.
    Constraint {
        identity: ConstraintIdentity,
        effective_table: u16,
        trigger_depth: u16,
        command: u32,
    },
    AfterRow {
        trigger_slot: u16,
        effective_table: u16,
        trigger_depth: u16,
        command: u32,
    },
    /// A key check queued among the row's AFTER triggers. `rowid` names the
    /// written referencing or keyed row, and `written` the command whose
    /// write of it queued the check; a referenced-side check carries the
    /// old key as its OLD image of `effective_table`.
    KeyCheck {
        identity: ConstraintIdentity,
        check: KeyCheck,
        effective_table: u16,
        trigger_depth: u16,
        command: u32,
        rowid: u64,
        written: u32,
    },
    /// An AFTER STATEMENT trigger, queued after the rows of the statement
    /// that changed its table or view.
    AfterStatement {
        trigger_slot: u16,
        target: crate::storage::TriggerTarget,
        trigger_depth: u16,
        command: u32,
    },
    /// One transition row of a change whose AFTER events another statement
    /// fires (a referential action or a data-modifying `WITH` sub-statement):
    /// its OLD and NEW images in the projected encoding. It is queued fired.
    Transition {
        effective_table: u16,
        trigger_depth: u16,
        command: u32,
    },
}

/// The statement that fires the AFTER events of the writes running at
/// `depth`. PostgreSQL runs a referential action's query without firing
/// triggers of its own: its AFTER events join the queue of the statement
/// whose event runs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AfterEventOwner {
    pub(crate) depth: u16,
    pub(crate) owner_depth: u16,
    pub(crate) owner_command: u32,
    /// The writes read the latest committed rows, as PostgreSQL's
    /// referential queries do under repeatable read.
    pub(crate) latest_snapshot: bool,
}

/// PostgreSQL's per-statement `AfterTriggersTableData`: whether a table
/// operation's BEFORE STATEMENT triggers fired, and its queued AFTER
/// STATEMENT events, which a later change of the same table and operation
/// in the statement replaces.
#[derive(Clone, Copy)]
struct StatementTableEvents {
    serial: u64,
    depth: u16,
    command: u32,
    target: crate::storage::TriggerTarget,
    event: u8,
    before_fired: bool,
    after: Option<(u64, u64)>,
}

/// Table operations whose statement trigger state the running statements
/// keep, across all trigger nesting levels.
pub(crate) const STATEMENT_TABLE_EVENTS: usize = 128;

impl StatementTableEvents {
    const EMPTY: Self = Self {
        serial: 0,
        depth: 0,
        command: 0,
        target: crate::storage::TriggerTarget::Table(0),
        event: 0,
        before_fired: false,
        after: None,
    };
}

pub const DEFERRED_TRIGGER_BYTES: usize = 256 * 1024;

/// Foreign key checks one written row may hold before its AFTER triggers are
/// queued: its own foreign keys and those referencing its table.
const PENDING_ROW_EVENTS: usize = 64;
/// Recent commands whose first queued event position is remembered.
const COMMAND_EVENT_STARTS: usize = 16;
/// Old referenced keys those checks carry.
const PENDING_ROW_EVENT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy)]
struct PendingRowEvent {
    serial: u64,
    table: u16,
    trigger_name: crate::storage::SqlName,
    kind: DeferredTriggerKind,
    event: u8,
    old: Option<(usize, usize)>,
}

/// The foreign key checks of the rows being written that wait for their AFTER
/// triggers. Each carries a serial number, so a rollback to a mark drops only
/// the checks pended after it.
struct PendingRowEvents {
    entries: FixedVec<PendingRowEvent>,
    bytes: FixedBuf,
    serial: u64,
}

impl PendingRowEvents {
    const BUDGET_BYTES: usize =
        PENDING_ROW_EVENTS * core::mem::size_of::<PendingRowEvent>() + PENDING_ROW_EVENT_BYTES;

    fn new(budget: &mut Budget) -> Result<Self, BudgetError> {
        Ok(Self {
            entries: FixedVec::new(budget, "pending foreign key checks", PENDING_ROW_EVENTS)?,
            bytes: FixedBuf::new(
                budget,
                "pending foreign key check keys",
                PENDING_ROW_EVENT_BYTES,
            )?,
            serial: 0,
        })
    }

    fn push(
        &mut self,
        table: u16,
        trigger_name: crate::storage::SqlName,
        kind: DeferredTriggerKind,
        event: u8,
        old: Option<&[u8]>,
    ) -> Result<(), SqlError> {
        let full = || {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "a written row holds more than {} foreign key checks or {} bytes of their keys",
                PENDING_ROW_EVENTS,
                PENDING_ROW_EVENT_BYTES
            )
        };
        if self.entries.len() == self.entries.capacity() {
            return Err(full());
        }
        let old = match old {
            Some(bytes) => {
                let offset = self.bytes.mark();
                if !self.bytes.append(bytes) {
                    return Err(full());
                }
                Some((offset, bytes.len()))
            }
            None => None,
        };
        self.serial += 1;
        self.entries
            .push(PendingRowEvent {
                serial: self.serial,
                table,
                trigger_name,
                kind,
                event,
                old,
            })
            .map_err(|_| full())
    }

    /// The next entry to queue: the oldest of another table, else the
    /// first-named of `table` before `before`.
    fn next(&self, table: &impl Fn(u16) -> bool, before: Option<&str>) -> Option<usize> {
        if let Some(index) = self.entries.iter().position(|entry| !table(entry.table)) {
            return Some(index);
        }
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| before.is_none_or(|before| entry.trigger_name.as_str() < before))
            .min_by(|(_, left), (_, right)| {
                left.trigger_name
                    .as_str()
                    .cmp(right.trigger_name.as_str())
                    .then(left.serial.cmp(&right.serial))
            })
            .map(|(index, _)| index)
    }

    fn remove(&mut self, index: usize) {
        let len = self.entries.len();
        self.entries.as_mut_slice()[index..].rotate_left(1);
        let _ = self.entries.pop();
        debug_assert_eq!(self.entries.len(), len - 1);
        if self.entries.is_empty() {
            self.bytes.clear();
        }
    }

    fn rewind(&mut self, serial: u64) {
        while self
            .entries
            .last()
            .is_some_and(|entry| entry.serial > serial)
        {
            let _ = self.entries.pop();
        }
        if self.entries.is_empty() {
            self.bytes.clear();
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes.clear();
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TransactionCapacity {
    rows: usize,
    ddl: usize,
    descriptors: usize,
    savepoints: usize,
    deferred_constraints: usize,
    deferred_trigger_bytes: usize,
    trigger_event_spill_pages: usize,
    analyze: usize,
    tables: usize,
}

impl TransactionCapacity {
    pub(crate) const fn from_config(config: &crate::config::Config) -> Self {
        Self {
            rows: config.txn_rows,
            ddl: config.max_ddl_per_transaction,
            descriptors: config.max_large_object_descriptors,
            savepoints: config.max_savepoints_per_transaction,
            deferred_constraints: config.max_deferred_constraints_per_transaction,
            deferred_trigger_bytes: config.deferred_trigger_bytes,
            trigger_event_spill_pages: crate::sql::trigger_events::TriggerEventSpill::pages(
                config.trigger_event_spill_bytes,
            ),
            analyze: config.max_analyze_per_transaction,
            tables: config.max_tables.saturating_add(1),
        }
    }

    const fn with_defaults(rows: usize, descriptors: usize, ddl: usize) -> Self {
        Self {
            rows,
            ddl,
            descriptors,
            savepoints: DEFAULT_MAX_SAVEPOINTS,
            deferred_constraints: DEFAULT_MAX_DEFERRED_CONSTRAINTS,
            deferred_trigger_bytes: DEFERRED_TRIGGER_BYTES,
            trigger_event_spill_pages: 0,
            analyze: DEFAULT_MAX_TXN_ANALYZE,
            tables: DEFAULT_MAX_TRUNCATE_TABLES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConstraintLifecycle {
    Rename {
        identity: ConstraintIdentity,
        to: crate::storage::SqlName,
    },
    Drop {
        identity: ConstraintIdentity,
        next_generation: u16,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum StatisticsUndo {
    Table {
        table: u32,
        event: Option<super::plan_invalidations::PlanInvalidationEvent>,
    },
    Extended(u32),
}

/// An eligible transaction cannot advance while its import is authenticated.
pub(crate) struct SnapshotImport<'txn> {
    transaction: &'txn mut TxnState,
}

impl SnapshotImport<'_> {
    pub(crate) fn transaction(&self) -> u32 {
        self.transaction.txid
    }

    pub(crate) fn accept(self, snapshot: u64) -> Result<(), SqlError> {
        if self.transaction.isolation == TransactionIsolation::Serializable {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "a serializable transaction cannot import a snapshot from a non-serializable transaction"
            ));
        }
        self.transaction.snapshot_lsn = Some(snapshot);
        self.transaction.snapshot_taken = true;
        Ok(())
    }
}

impl TxnState {
    pub const fn budget_bytes(capacity: usize) -> usize {
        Self::budget_bytes_with_large_objects(
            capacity,
            DEFAULT_MAX_LARGE_OBJECT_DESCRIPTORS,
            DEFAULT_DDL_CAPACITY,
        )
    }

    pub const fn budget_bytes_with_large_objects(
        capacity: usize,
        descriptor_capacity: usize,
        ddl_capacity: usize,
    ) -> usize {
        Self::budget_bytes_with_capacity(TransactionCapacity::with_defaults(
            capacity,
            descriptor_capacity,
            ddl_capacity,
        ))
    }

    pub(crate) const fn budget_bytes_with_config(config: &crate::config::Config) -> usize {
        Self::budget_bytes_with_capacity(TransactionCapacity::from_config(config))
    }

    const fn budget_bytes_with_capacity(capacity: TransactionCapacity) -> usize {
        capacity
            .rows
            .saturating_mul(core::mem::size_of::<(u32, u64, PriorPending)>())
            .saturating_add(
                capacity
                    .ddl
                    .saturating_mul(core::mem::size_of::<TruncateEvent>()),
            )
            .saturating_add(capacity.tables.saturating_mul(128))
            .saturating_add(capacity.ddl.saturating_mul(core::mem::size_of::<DdlUndo>()))
            .saturating_add(capacity.ddl.saturating_mul(core::mem::size_of::<u32>()))
            .saturating_add(capacity.ddl.saturating_mul(core::mem::size_of::<
                super::plan_invalidations::PlanInvalidationEvent,
            >()))
            .saturating_add(
                capacity
                    .analyze
                    .saturating_mul(core::mem::size_of::<StatisticsUndo>()),
            )
            .saturating_add(
                capacity
                    .savepoints
                    .saturating_mul(core::mem::size_of::<Savepoint>()),
            )
            .saturating_add(
                crate::sql::notify::PER_TXN
                    .saturating_mul(core::mem::size_of::<crate::sql::notify::BufferedNotify>()),
            )
            .saturating_add(crate::sql::notify::PER_TXN_PAYLOAD_BYTES)
            .saturating_add(
                crate::sql::notify::LISTEN_OPS_PER_TXN
                    .saturating_mul(core::mem::size_of::<crate::sql::notify::ListenOp>()),
            )
            .saturating_add(
                SUBSCRIPTION_ADVANCES_PER_TXN
                    .saturating_mul(core::mem::size_of::<crate::storage::SubscriptionAdvance>()),
            )
            .saturating_add(
                capacity
                    .deferred_constraints
                    .saturating_mul(core::mem::size_of::<ConstraintModeChange>()),
            )
            .saturating_add(
                capacity
                    .deferred_constraints
                    .saturating_mul(core::mem::size_of::<ConstraintLifecycle>()),
            )
            .saturating_add(crate::sql::trigger_events::TriggerEventQueue::budget_bytes(
                capacity.deferred_trigger_bytes,
                capacity.trigger_event_spill_pages,
            ))
            .saturating_add(PendingRowEvents::BUDGET_BYTES)
            .saturating_add(
                capacity
                    .descriptors
                    .saturating_mul(core::mem::size_of::<LargeObjectDescriptor>()),
            )
            .saturating_add(core::mem::size_of::<
                Option<std::sync::Arc<super::plan_invalidations::LocalPlanInvalidations>>,
            >())
            .saturating_add(core::mem::size_of::<Option<super::concurrent_index::Command>>())
            .saturating_add(core::mem::size_of::<Option<super::UtilityCommand>>())
    }

    pub fn new(budget: &mut Budget, capacity: usize) -> Result<Self, BudgetError> {
        Self::new_with_large_objects(
            budget,
            capacity,
            DEFAULT_MAX_LARGE_OBJECT_DESCRIPTORS,
            DEFAULT_DDL_CAPACITY,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_ddl_capacity(
        budget: &mut Budget,
        capacity: usize,
        ddl_capacity: usize,
    ) -> Result<Self, BudgetError> {
        Self::new_with_large_objects(
            budget,
            capacity,
            DEFAULT_MAX_LARGE_OBJECT_DESCRIPTORS,
            ddl_capacity,
        )
    }

    pub fn new_with_large_objects(
        budget: &mut Budget,
        capacity: usize,
        descriptor_capacity: usize,
        ddl_capacity: usize,
    ) -> Result<Self, BudgetError> {
        Self::new_with_capacity(
            budget,
            TransactionCapacity::with_defaults(capacity, descriptor_capacity, ddl_capacity),
        )
    }

    pub fn new_with_config(
        budget: &mut Budget,
        config: &crate::config::Config,
    ) -> Result<Self, BudgetError> {
        Self::new_with_capacity(budget, TransactionCapacity::from_config(config))
    }

    fn new_with_capacity(
        budget: &mut Budget,
        capacity: TransactionCapacity,
    ) -> Result<Self, BudgetError> {
        budget.draw(
            core::mem::size_of::<
                Option<std::sync::Arc<super::plan_invalidations::LocalPlanInvalidations>>,
            >(),
            "transaction plan invalidation owner",
        )?;
        budget.draw(
            core::mem::size_of::<Option<super::concurrent_index::Command>>()
                + core::mem::size_of::<Option<super::UtilityCommand>>(),
            "concurrent index command",
        )?;
        let mut large_object_descriptors =
            FixedVec::new(budget, "large_object_descriptors", capacity.descriptors)?;
        for _ in 0..capacity.descriptors {
            large_object_descriptors
                .push(LargeObjectDescriptor::EMPTY)
                .expect("sized to descriptor capacity");
        }
        Ok(Self {
            plan_invalidations: None,
            staged_commit: None,
            commit_admission: None,
            commit_preparation: None,
            catalog_history: None,
            mode: TxnMode::Idle,
            failed: false,
            statement_timeout_consumed: false,
            held_command_complete: None,
            txid: 0,
            isolation: TransactionIsolation::ReadCommitted,
            read_only: false,
            deferrable: false,
            sources: TransactionSources::default(),
            replication_apply: false,
            exclusive_work: false,
            extension_script: false,
            snapshot_lsn: None,
            snapshot_taken: false,
            transaction_start: None,
            suspended_statement: None,
            write_completion_boundary: None,
            with_sub_statement: None,
            pending_write_completion: None,
            pending_procedure: None,
            retained_write: None,
            awaited_parent_read: None,
            running_procedures: 0,
            procedure_restart: false,
            cache_capacity_wait: None,
            checkpoint_request: None,
            memtable_wait: core::cell::Cell::new(None),
            command_id: 1,
            command_counter: 1,
            trigger_depth: 0,
            rule_depth: 0,
            concurrent_partition_detach_pending: false,
            concurrent_index: None,
            immediate_index_utility: None,
            touched: FixedVec::new(budget, "txn_touched", capacity.rows)?,
            truncates: FixedVec::new(budget, "txn_truncates", capacity.ddl)?,
            truncate_wal_tables: FixedBuf::new(
                budget,
                "txn_truncate_wal_tables",
                capacity.tables * 128,
            )?,
            ddl: FixedVec::new(budget, "txn_ddl", capacity.ddl)?,
            ddl_origins: FixedVec::new(budget, "txn_ddl_origins", capacity.ddl)?,
            ddl_plan_events: FixedVec::new(budget, "txn_plan_invalidations", capacity.ddl)?,
            ddl_origin: 0,
            next_ddl_origin: 0,
            statistics_undo: FixedVec::new(budget, "txn_statistics_undo", capacity.analyze)?,
            savepoints: FixedVec::new(budget, "txn_savepoints", capacity.savepoints)?,
            pending_notifies: FixedVec::new(
                budget,
                "txn_pending_notifies",
                crate::sql::notify::PER_TXN,
            )?,
            notify_payloads: FixedBuf::new(
                budget,
                "txn_notify_payloads",
                crate::sql::notify::PER_TXN_PAYLOAD_BYTES,
            )?,
            pending_listen_ops: FixedVec::new(
                budget,
                "txn_pending_listen_ops",
                crate::sql::notify::LISTEN_OPS_PER_TXN,
            )?,
            subscription_advances: FixedVec::new(
                budget,
                "txn_subscription_advances",
                SUBSCRIPTION_ADVANCES_PER_TXN,
            )?,
            constraint_modes: FixedVec::new(
                budget,
                "txn_constraint_modes",
                capacity.deferred_constraints,
            )?,
            constraint_renames: FixedVec::new(
                budget,
                "txn_constraint_renames",
                capacity.deferred_constraints,
            )?,
            trigger_events: crate::sql::trigger_events::TriggerEventQueue::new(
                budget,
                capacity.deferred_trigger_bytes,
                capacity.trigger_event_spill_pages,
            )?,
            pending_row_events: PendingRowEvents::new(budget)?,
            command_event_starts: [(0, 0); COMMAND_EVENT_STARTS],
            after_event_owner: None,
            statement_tables: [StatementTableEvents::EMPTY; STATEMENT_TABLE_EVENTS],
            statement_table_count: 0,
            statement_table_serial: 0,
            last_transition_row: None,
            large_object_descriptors,
        })
    }

    pub(crate) fn statement_large_object_descriptors<'a>(
        &self,
        arena: &'a crate::mem::arena::Arena,
    ) -> Result<&'a [LargeObjectDescriptor], SqlError> {
        let count = self
            .large_object_descriptors
            .iter()
            .rposition(|descriptor| descriptor.active)
            .map_or(0, |index| index + 1);
        arena
            .alloc_slice_copy(&self.large_object_descriptors[..count])
            .map(|descriptors| &*descriptors)
            .map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "large-object retry state exceeds statement memory"
                )
            })
    }

    pub(crate) fn restore_statement_large_object_descriptors(
        &mut self,
        descriptors: &[LargeObjectDescriptor],
    ) {
        assert!(descriptors.len() <= self.large_object_descriptors.len());
        self.large_object_descriptors[..descriptors.len()].copy_from_slice(descriptors);
        self.large_object_descriptors[descriptors.len()..].fill(LargeObjectDescriptor::EMPTY);
    }

    pub(crate) fn matches_statement_large_object_descriptors(
        &self,
        saved: &[LargeObjectDescriptor],
    ) -> bool {
        self.large_object_descriptors.get(..saved.len()) == Some(saved)
            && self.large_object_descriptors[saved.len()..]
                .iter()
                .all(|descriptor| !descriptor.active)
    }

    pub(crate) fn open_large_object_descriptor(
        &mut self,
        oid: crate::storage::LargeObjectOid,
        mode: LargeObjectDescriptorMode,
    ) -> Result<i32, SqlError> {
        let slot = self
            .large_object_descriptors
            .iter()
            .position(|descriptor| !descriptor.active)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "too many open large objects (limit {})",
                    self.large_object_descriptors.len()
                )
            })?;
        self.large_object_descriptors[slot] = LargeObjectDescriptor {
            oid,
            position: 0,
            mode,
            opened_savepoint_depth: self.savepoints.len(),
            active: true,
        };
        Ok(slot as i32)
    }

    pub(crate) fn large_object_descriptor(
        &self,
        fd: i32,
    ) -> Result<&LargeObjectDescriptor, SqlError> {
        let descriptor = usize::try_from(fd)
            .ok()
            .and_then(|slot| self.large_object_descriptors.get(slot))
            .filter(|descriptor| descriptor.active)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "invalid large-object descriptor: {}",
                    fd
                )
            })?;
        Ok(descriptor)
    }

    pub(crate) fn large_object_descriptor_mut(
        &mut self,
        fd: i32,
    ) -> Result<&mut LargeObjectDescriptor, SqlError> {
        let slot = usize::try_from(fd).ok().filter(|slot| {
            self.large_object_descriptors
                .get(*slot)
                .is_some_and(|descriptor| descriptor.active)
        });
        slot.map(|slot| &mut self.large_object_descriptors[slot])
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_OBJECT,
                    "invalid large-object descriptor: {}",
                    fd
                )
            })
    }

    pub(crate) fn close_large_object_descriptor(&mut self, fd: i32) -> Result<(), SqlError> {
        self.large_object_descriptor_mut(fd)?.active = false;
        Ok(())
    }

    pub(crate) fn rollback_large_object_descriptors_to(&mut self, savepoint_depth: usize) {
        for descriptor in self.large_object_descriptors.iter_mut() {
            if descriptor.active && descriptor.opened_savepoint_depth > savepoint_depth {
                descriptor.active = false;
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.mode != TxnMode::Idle
    }

    pub(crate) fn restore_prepared_identity(&mut self, transaction_id: u32) {
        debug_assert_eq!(self.txid, 0);
        debug_assert_eq!(self.mode, TxnMode::Idle);
        self.txid = transaction_id;
        self.mode = TxnMode::Explicit;
    }

    pub fn is_explicit(&self) -> bool {
        self.mode == TxnMode::Explicit
    }

    pub(crate) fn is_implicit(&self) -> bool {
        matches!(self.mode, TxnMode::Implicit | TxnMode::ImplicitBlock)
    }

    pub(crate) fn is_transaction_block(&self) -> bool {
        matches!(self.mode, TxnMode::Explicit | TxnMode::ImplicitBlock)
    }

    pub(crate) fn begin_implicit_block(&mut self) {
        if self.mode == TxnMode::Implicit {
            self.mode = TxnMode::ImplicitBlock;
        }
    }

    pub(crate) fn defer_concurrent_index_cancel(&mut self) {
        if let Some(command) = &mut self.concurrent_index {
            command.cancel_after_commit = true;
        }
    }

    pub(crate) fn begin_concurrent_partition_detach(&mut self) {
        self.concurrent_partition_detach_pending = true;
    }

    pub(crate) fn concurrent_partition_detach_pending(&self) -> bool {
        self.concurrent_partition_detach_pending
    }

    pub(crate) fn take_concurrent_partition_detach(&mut self) -> bool {
        core::mem::take(&mut self.concurrent_partition_detach_pending)
    }

    pub(crate) fn has_savepoints(&self) -> bool {
        !self.savepoints.is_empty()
    }

    pub(crate) fn savepoint_names(&self) -> impl Iterator<Item = StackStr<63>> + '_ {
        self.savepoints.iter().map(|savepoint| savepoint.name)
    }

    pub(crate) fn publish_foreign_statement_context(
        &self,
        storage: &Storage,
    ) -> Result<(), SqlError> {
        // A remote connection can first open inside a procedural block, after
        // command admission. Its savepoint stack must include that block.
        storage.set_foreign_statement_context(
            self.txid,
            self.isolation == TransactionIsolation::Serializable,
            self.savepoint_names(),
        )
    }

    /// The ReadyForQuery status byte: idle / in transaction / failed.
    /// The current command-id, stamped on this statement's row writes and used
    /// as the read snapshot within the statement.
    pub fn command_id(&self) -> u32 {
        self.command_id
    }

    /// Advances to the next command. Called once at the start of each statement,
    /// so all of a statement's sub-parts (a WITH clause's data-modifying CTEs
    /// and its main query) share one command-id and therefore one snapshot.
    fn next_command_identity(&self) -> Result<u32, SqlError> {
        self.command_counter
            .checked_add(1)
            .filter(|command| *command < crate::storage::SNAPSHOT_ALL)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "transaction command identity space is exhausted"
                )
            })
    }

    pub(crate) fn begin_statement_clock(&self) {
        if let Some(admission) = &self.commit_admission {
            super::datetime::restore_statement_clock(admission.clock);
        } else if let Some(preparation) = &self.commit_preparation {
            super::datetime::restore_statement_clock(preparation.clock);
        } else if let Some(suspended) = &self.suspended_statement {
            super::datetime::restore_statement_clock(suspended.clock);
        } else if let Some(wait) = &self.cache_capacity_wait {
            super::datetime::restore_statement_clock(wait.clock);
        } else {
            // A new statement owes no checkpoint yet.
            self.memtable_wait.set(None);
            super::datetime::begin_statement();
            if let Some(start) = self.transaction_start {
                super::datetime::restore_transaction_clock(start);
            }
        }
    }

    /// Records that an exclusive step works in this transaction, if one is
    /// active.
    pub(crate) fn note_exclusive_step(&mut self) {
        if self.is_active() {
            self.exclusive_work = true;
        }
    }

    /// Whether only an exclusive step may continue this transaction: it has
    /// work beyond owned rows, or the commit under way must run alone.
    pub(crate) fn needs_exclusive_step(&self) -> bool {
        self.is_active() && !self.changed_only_rows()
            || (self.staged_commit.is_some()
                || self.commit_admission.is_some()
                || self.commit_preparation.is_some())
                && !self.commits_shared()
    }

    /// Whether a connection's next step in this transaction must run alone,
    /// given the wait its statement parked on, if any.
    pub(crate) fn next_step_needs_exclusive(&self, parked: Option<super::StatementWait>) -> bool {
        parked == Some(super::StatementWait::ExclusiveStep) || self.needs_exclusive_step()
    }

    /// Every step of the transaction was shared, so it changed at most rows
    /// it owns, and no trigger event waits for the commit: it commits in a
    /// shared step under the commit lock. A serializable transaction that
    /// wrote rows commits exclusively, since its conflict validation and its
    /// publication are not atomic against the conflicts other steps record.
    pub(crate) fn commits_shared(&self) -> bool {
        self.changed_only_rows()
            && self.trigger_queue_is_empty()
            && (self.touched.is_empty() || self.isolation != TransactionIsolation::Serializable)
    }

    /// Every step of the transaction was shared, so it changed at most rows
    /// it owns: it may roll back in a shared step under the commit lock.
    pub(crate) fn changed_only_rows(&self) -> bool {
        !self.exclusive_work && self.ddl.is_empty() && self.truncates.is_empty()
    }

    pub(crate) fn activate_transaction_clock(&mut self) {
        let start = *self
            .transaction_start
            .get_or_insert_with(super::datetime::statement_micros);
        super::datetime::restore_transaction_clock(start);
    }

    pub(super) fn commit_control(&self) -> CommitControl {
        CommitControl {
            mode: self.mode,
            txid: self.txid,
            isolation: self.isolation,
            read_only: self.read_only,
            deferrable: self.deferrable,
            replication_apply: self.replication_apply,
            snapshot_lsn: self.snapshot_lsn,
            snapshot_taken: self.snapshot_taken,
            transaction_start: self.transaction_start,
            command_id: self.command_id,
            command_counter: self.command_counter,
        }
    }

    pub(super) fn install_commit_wait(&mut self, control: CommitControl, staged: StagedCommit) {
        assert!(
            !self.is_active() && self.staged_commit.is_none(),
            "empty commit buffer"
        );
        self.mode = control.mode;
        self.txid = control.txid;
        self.isolation = control.isolation;
        self.read_only = control.read_only;
        self.deferrable = control.deferrable;
        self.replication_apply = control.replication_apply;
        self.exclusive_work = true;
        self.snapshot_lsn = control.snapshot_lsn;
        self.snapshot_taken = control.snapshot_taken;
        self.transaction_start = control.transaction_start;
        self.command_id = control.command_id;
        self.command_counter = control.command_counter;
        self.staged_commit = Some(staged);
    }

    pub(crate) fn staged_commit(&self) -> Option<StagedCommit> {
        self.staged_commit
    }

    pub(super) fn begin_commit_preparation(
        &mut self,
        step: CommitPreparationStep,
        read_owner: Option<crate::store::ReadOwner>,
    ) {
        debug_assert!(self.is_active() && !self.commit_pending());
        self.commit_preparation = Some(CommitPreparation {
            clock: super::datetime::statement_clock(),
            deadline: super::query::statement_deadline(),
            read_owner,
            step,
            constraints: (step == CommitPreparationStep::Deferred)
                .then(CommitConstraintProgress::default),
        });
    }

    pub(crate) fn commit_preparing(&self) -> bool {
        self.commit_preparation.is_some()
    }

    pub(super) fn commit_preparation_step(&self) -> Option<CommitPreparationStep> {
        self.commit_preparation
            .as_ref()
            .map(|preparation| preparation.step)
    }

    pub(super) fn set_commit_preparation_step(
        &mut self,
        step: CommitPreparationStep,
        constraints: Option<CommitConstraintProgress>,
    ) {
        let preparation = self
            .commit_preparation
            .as_mut()
            .expect("commit preparation");
        preparation.step = step;
        preparation.constraints = constraints;
    }

    pub(super) fn replays_commit_event(&self) -> bool {
        self.commit_preparation
            .as_ref()
            .and_then(|preparation| preparation.constraints.as_ref())
            .is_some_and(|progress| progress.replay.is_some())
    }

    pub(super) fn take_commit_constraint_progress(&mut self) -> Option<CommitConstraintProgress> {
        self.commit_preparation
            .as_mut()
            .and_then(|preparation| preparation.constraints.take())
    }

    pub(super) fn finish_commit_preparation(&mut self) -> Option<crate::store::ReadOwner> {
        self.commit_preparation
            .take()
            .and_then(|preparation| preparation.read_owner)
    }

    pub(crate) fn cancellable_commit_pending(&self) -> bool {
        self.commit_preparing() || self.commit_admission().is_some()
    }

    pub(crate) fn commit_pending(&self) -> bool {
        self.cancellable_commit_pending() || self.staged_commit().is_some()
    }

    /// SQL effects are complete, but admission may still wait before WAL is
    /// committed. Unlike a staged commit, this phase remains cancellable.
    pub(crate) fn begin_commit_admission(
        &mut self,
        target: CommitTarget,
        wal_prefix: usize,
    ) -> usize {
        assert!(self.is_active() && self.staged_commit.is_none());
        if let Some(admission) = &self.commit_admission {
            assert_eq!(
                admission.target, target,
                "commit admission target is retained"
            );
        } else {
            self.commit_admission = Some(CommitAdmission {
                target,
                clock: super::datetime::statement_clock(),
                deadline: super::query::statement_deadline(),
                prepared_locks_staged: false,
                prepared_resolution_staged: false,
                wal_prefix,
            });
        }
        self.commit_admission
            .expect("admission is initialized")
            .wal_prefix
    }

    pub(crate) fn commit_admission(&self) -> Option<CommitTarget> {
        self.commit_admission.map(|admission| admission.target)
    }

    pub(super) fn prepared_locks_staged(&self) -> bool {
        self.commit_admission
            .as_ref()
            .expect("prepared lock image requires admission")
            .prepared_locks_staged
    }

    pub(super) fn mark_prepared_locks_staged(&mut self, wal_prefix: usize) {
        let admission = self
            .commit_admission
            .as_mut()
            .expect("prepared lock image requires admission");
        assert!(matches!(admission.target, CommitTarget::Prepare { .. }));
        admission.prepared_locks_staged = true;
        admission.wal_prefix = wal_prefix;
    }

    pub(super) fn prepared_resolution_staged(&self) -> bool {
        self.commit_admission
            .as_ref()
            .expect("prepared resolution requires admission")
            .prepared_resolution_staged
    }

    pub(super) fn mark_prepared_resolution_staged(&mut self, wal_prefix: usize) {
        let admission = self
            .commit_admission
            .as_mut()
            .expect("prepared resolution requires admission");
        assert!(matches!(
            admission.target,
            CommitTarget::CommitPrepared { .. } | CommitTarget::RollbackPrepared { .. }
        ));
        admission.prepared_resolution_staged = true;
        admission.wal_prefix = wal_prefix;
    }

    pub(crate) fn stage_commit(&mut self, lsn: u64, target: CommitTarget, barrier: CommitBarrier) {
        assert!(
            self.staged_commit.is_none(),
            "commit staging is performed once"
        );
        if let Some(admission) = self.commit_admission.take() {
            assert_eq!(
                admission.target, target,
                "admitted commit target is retained"
            );
        }
        self.staged_commit = Some(StagedCommit {
            queue: None,
            lsn,
            target,
            barrier,
        });
    }

    pub(crate) fn take_staged_commit(&mut self) -> Option<StagedCommit> {
        self.staged_commit.take()
    }

    pub(crate) fn suspended_statement_deadline(&self) -> Option<i64> {
        let deadline = self
            .commit_admission
            .as_ref()
            .map(|admission| admission.deadline)
            .or_else(|| {
                self.commit_preparation
                    .as_ref()
                    .map(|preparation| preparation.deadline)
            })
            .or_else(|| {
                self.suspended_statement
                    .as_ref()
                    .map(|suspended| suspended.deadline)
            })
            .or_else(|| self.cache_capacity_wait.as_ref().map(|wait| wait.deadline));
        if self.statement_timeout_consumed {
            deadline.map(|_| 0)
        } else {
            deadline
        }
    }

    /// Moves a suspended statement's armed deadline into the past, so tests
    /// expire statement_timeout without racing the host clock. Returns the
    /// deadline it replaced.
    #[cfg(test)]
    pub(crate) fn expire_suspended_statement_deadline(&mut self) -> i64 {
        let deadline = self
            .commit_preparation
            .as_mut()
            .map(|preparation| &mut preparation.deadline)
            .or_else(|| {
                self.suspended_statement
                    .as_mut()
                    .map(|suspended| &mut suspended.deadline)
            })
            .expect("a suspended statement");
        assert_ne!(*deadline, 0, "statement_timeout is armed");
        core::mem::replace(deadline, 1)
    }

    pub(crate) fn enter_statement_timeout(&mut self, entry: super::StatementTimeoutEntry) {
        if self.staged_commit.is_some() {
            super::query::disarm_timeout();
            return;
        }
        let timeout_ms = match entry {
            super::StatementTimeoutEntry::Command { timeout_ms } => timeout_ms,
            super::StatementTimeoutEntry::Captured { deadline } => {
                self.restore_statement_deadline(deadline);
                return;
            }
            super::StatementTimeoutEntry::Nested => return,
        };
        if let Some(deadline) = self.suspended_statement_deadline() {
            self.restore_statement_deadline(deadline);
        } else if let Some(command) = &self.concurrent_index {
            self.restore_statement_deadline(command.deadline);
        } else {
            self.statement_timeout_consumed = false;
            super::query::arm_timeout(timeout_ms);
        }
    }

    pub(crate) fn restore_statement_deadline(&self, deadline: i64) {
        super::query::restore_statement_deadline(
            if self.statement_timeout_consumed || self.staged_commit.is_some() {
                0
            } else {
                deadline
            },
        );
    }

    pub(super) fn catch_query_cancellation(&mut self, now: i64) {
        self.statement_timeout_consumed |= super::query::consume_expired_timeout(now);
    }

    pub(super) fn suspended_statement_context(
        &self,
    ) -> Option<super::exec::PlpgsqlTransactionContext> {
        self.suspended_statement
            .as_ref()
            .map(|state| state.context)
            .or_else(|| self.cache_capacity_wait.as_ref().map(|wait| wait.context))
    }

    pub(super) fn suspend_statement(
        &mut self,
        lease: Option<crate::storage::StatementSnapshotLease>,
        clock: super::datetime::StatementClock,
        deadline: i64,
        context: super::exec::PlpgsqlTransactionContext,
    ) {
        if let Some(suspended) = &self.suspended_statement {
            assert!(lease.is_none(), "one retained statement snapshot");
            assert!(
                suspended.context == context,
                "one command invocation context"
            );
            return;
        }
        self.suspended_statement = Some(SuspendedStatement {
            lease,
            command: self.command_id,
            clock,
            deadline,
            context,
        });
    }

    /// Whether a statement that waited left its command and snapshot for
    /// its next run.
    pub(super) fn has_suspended_statement(&self) -> bool {
        self.suspended_statement.is_some()
    }

    pub(super) fn resume_statement(&mut self) -> Option<SuspendedStatement> {
        let suspended = self.suspended_statement.take()?;
        self.command_id = suspended.command;
        Some(suspended)
    }

    pub(crate) fn release_suspended_statement(&mut self) {
        self.suspended_statement = None;
        self.retained_write = None;
        self.awaited_parent_read = None;
        self.cache_capacity_wait = None;
        self.checkpoint_request = None;
    }

    /// The checkpoint the statement running again waits for to make room in
    /// the memtable; none for a statement that has not waited.
    pub(super) fn memtable_wait(&self) -> Option<crate::checkpoint::CheckpointRequest> {
        self.memtable_wait.get()
    }

    pub(super) fn set_memtable_wait(
        &mut self,
        request: Option<crate::checkpoint::CheckpointRequest>,
    ) {
        self.memtable_wait.set(request);
    }

    /// Runs as `command` again, an earlier command of the running statement
    /// that a resumed write step continues.
    pub(crate) fn resume_command(&mut self, command: u32) {
        debug_assert!(command <= self.command_counter);
        self.command_id = command;
    }

    pub fn begin_command(&mut self) -> Result<(), SqlError> {
        let command = self.next_command_identity()?;
        self.command_counter = command;
        self.command_id = command;
        self.command_event_starts.copy_within(1.., 0);
        self.command_event_starts[COMMAND_EVENT_STARTS - 1] = (command, self.trigger_events.end());
        self.awaited_parent_read = None;
        Ok(())
    }

    /// Keeps the snapshot of the check that waits for a row lock. Earlier
    /// events replayed by the same statement must use their own snapshots.
    pub(crate) fn await_parent_read(
        &mut self,
        check: ParentCheck,
        read: crate::storage::ValidationRead,
    ) {
        self.awaited_parent_read = Some((check, read));
    }

    pub(crate) fn take_awaited_parent_read(
        &mut self,
        check: ParentCheck,
    ) -> Option<crate::storage::ValidationRead> {
        let (awaited, read) = self.awaited_parent_read?;
        (awaited == check).then(|| {
            self.awaited_parent_read = None;
            read
        })
    }

    #[cfg(test)]
    pub(super) fn test_set_command_id(&mut self, command: u32) {
        self.command_id = command;
        self.command_counter = command;
    }

    pub(crate) fn enter_trigger_sql<'txn>(
        &'txn mut self,
        storage: &Storage,
    ) -> Result<TriggerSqlScope<'txn>, SqlError> {
        if self.trigger_depth == MAX_TRIGGER_NESTING {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "trigger nesting exceeds {} levels",
                MAX_TRIGGER_NESTING
            ));
        }
        let command = self.next_command_identity()?;
        let latest = storage.statement_snapshot_lsn(self.txid)?;
        let snapshot = if self
            .after_event_owner
            .is_some_and(|owner| owner.latest_snapshot && owner.depth == self.trigger_depth + 1)
        {
            latest
        } else {
            self.statement_snapshot(latest)
        };
        if matches!(
            self.isolation,
            TransactionIsolation::RepeatableRead | TransactionIsolation::Serializable
        ) {
            storage.register_snapshot(self.txid, snapshot)?;
        }
        let parent_command = self.command_id;
        let parent_depth = self.trigger_depth;
        self.command_counter = command;
        self.command_id = command;
        self.trigger_depth += 1;
        let snapshot = storage.nested_statement_snapshot(snapshot);
        Ok(TriggerSqlScope {
            transaction: self,
            parent_command,
            parent_depth,
            _snapshot: snapshot,
        })
    }

    /// Joins the nested command already running instead of starting one:
    /// the `WITH` queries of a PL/pgSQL statement and its write share one
    /// command and snapshot, so neither sees the other's changes.
    pub(crate) fn share_trigger_sql<'txn>(
        &'txn mut self,
        storage: &Storage,
    ) -> TriggerSqlScope<'txn> {
        let parent_command = self.command_id;
        let parent_depth = self.trigger_depth;
        TriggerSqlScope {
            transaction: self,
            parent_command,
            parent_depth,
            _snapshot: storage.same_statement_snapshot(),
        }
    }

    pub(crate) fn trigger_depth(&self) -> u16 {
        self.trigger_depth
    }

    #[cfg(test)]
    pub(crate) fn has_pending_write_completion(&self) -> bool {
        self.pending_write_completion.is_some()
    }

    /// Whether the waiting statement keeps work and output it already did:
    /// its next run continues instead of starting again. A saved procedure or
    /// `DO` body keeps its finished statements and their notices and rows.
    pub(crate) fn retains_statement_progress(&self) -> bool {
        self.pending_write_completion.is_some()
            || self.retained_write.is_some()
            || self.pending_procedure.is_some()
    }

    #[cfg(test)]
    pub(crate) fn has_retained_write(&self) -> bool {
        self.retained_write.is_some()
    }

    pub(super) fn retain_write(&mut self, write: super::exec::RetainedWrite) {
        self.retained_write = Some(write);
    }

    pub(super) fn take_retained_write(&mut self) -> Option<super::exec::RetainedWrite> {
        self.retained_write.take()
    }

    pub(crate) fn release_retained_write(&mut self) {
        self.retained_write = None;
    }

    pub(crate) fn enter_extension_script(&mut self) {
        assert!(!self.extension_script, "extension scripts cannot nest");
        self.extension_script = true;
    }

    pub(crate) fn leave_extension_script(&mut self) {
        assert!(self.extension_script, "extension script scope is paired");
        self.extension_script = false;
    }

    pub(crate) fn in_extension_script(&self) -> bool {
        self.extension_script
    }

    /// Enters a rule action's execution. Recursion through rules is
    /// rejected while the statement is rewritten; this bounds the nesting
    /// of rule actions that run statements with rules of their own.
    pub(crate) fn enter_rule(&mut self) -> Result<(), SqlError> {
        if usize::from(self.rule_depth) == MAX_RULE_NESTING {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "rewrite rules nest more than {} levels deep",
                MAX_RULE_NESTING
            ));
        }
        self.rule_depth += 1;
        Ok(())
    }

    pub(crate) fn leave_rule(&mut self) {
        self.rule_depth = self
            .rule_depth
            .checked_sub(1)
            .expect("rewrite-rule nesting is paired");
    }

    pub fn set_characteristics(
        &mut self,
        isolation: TransactionIsolation,
        read_only: bool,
        deferrable: bool,
    ) {
        self.isolation = isolation;
        self.read_only = read_only;
        self.deferrable = deferrable;
        self.sources = TransactionSources::default();
    }

    pub(crate) fn capture_configuration(&self) -> TransactionConfiguration {
        TransactionConfiguration {
            isolation: self.isolation,
            read_only: self.read_only,
            deferrable: self.deferrable,
            sources: self.sources,
        }
    }

    pub(crate) fn restore_configuration(&mut self, configuration: TransactionConfiguration) {
        self.isolation = configuration.isolation;
        self.read_only = configuration.read_only;
        self.deferrable = configuration.deferrable;
        self.sources = configuration.sources;
    }

    pub(crate) fn restore_read_only_source(&mut self, explicitly_set: bool) {
        self.sources.read_only = explicitly_set;
    }

    pub(crate) fn setting_source(&self, name: &str) -> Option<&'static str> {
        let explicitly_set = if name.eq_ignore_ascii_case("transaction_isolation") {
            self.sources.isolation
        } else if name.eq_ignore_ascii_case("transaction_read_only") {
            self.sources.read_only
        } else if name.eq_ignore_ascii_case("transaction_deferrable") {
            self.sources.deferrable
        } else {
            return None;
        };
        Some(if explicitly_set {
            "session"
        } else {
            "override"
        })
    }

    pub(crate) fn apply_transaction_option(
        &mut self,
        option: super::ast::TransactionOption,
    ) -> Result<(), SqlError> {
        use super::ast::TransactionOption;
        match option {
            TransactionOption::Isolation(isolation) => {
                if isolation != self.isolation {
                    if self.snapshot_taken {
                        return Err(sql_err!(
                            sqlstate::ACTIVE_SQL_TRANSACTION,
                            "SET TRANSACTION ISOLATION LEVEL must be called before any query"
                        ));
                    }
                    if self.has_savepoints() {
                        return Err(sql_err!(
                            sqlstate::ACTIVE_SQL_TRANSACTION,
                            "SET TRANSACTION ISOLATION LEVEL must not be called in a subtransaction"
                        ));
                    }
                }
                self.isolation = isolation;
                self.sources.isolation = true;
            }
            TransactionOption::ReadOnly(read_only) => {
                if !read_only && self.read_only {
                    if self.has_savepoints() {
                        return Err(sql_err!(
                            sqlstate::ACTIVE_SQL_TRANSACTION,
                            "cannot set transaction read-write mode inside a read-only transaction"
                        ));
                    }
                    if self.snapshot_taken {
                        return Err(sql_err!(
                            sqlstate::ACTIVE_SQL_TRANSACTION,
                            "transaction read-write mode must be set before any query"
                        ));
                    }
                }
                self.read_only = read_only;
                self.sources.read_only = true;
            }
            TransactionOption::Deferrable(deferrable) => {
                if self.has_savepoints() {
                    return Err(sql_err!(
                        sqlstate::ACTIVE_SQL_TRANSACTION,
                        "SET TRANSACTION [NOT] DEFERRABLE cannot be called within a subtransaction"
                    ));
                }
                if self.snapshot_taken {
                    return Err(sql_err!(
                        sqlstate::ACTIVE_SQL_TRANSACTION,
                        "SET TRANSACTION [NOT] DEFERRABLE must be called before any query"
                    ));
                }
                self.deferrable = deferrable;
                self.sources.deferrable = true;
            }
        }
        Ok(())
    }

    /// Selects this statement's durable commit snapshot. A repeatable-read
    /// transaction pins its first data statement; READ COMMITTED follows the
    /// latest committed LSN on every statement.
    pub fn statement_snapshot(&mut self, current_lsn: u64) -> u64 {
        self.snapshot_taken = true;
        match self.isolation {
            TransactionIsolation::ReadUncommitted | TransactionIsolation::ReadCommitted => {
                current_lsn
            }
            TransactionIsolation::RepeatableRead | TransactionIsolation::Serializable => {
                *self.snapshot_lsn.get_or_insert(current_lsn)
            }
        }
    }

    fn check_snapshot_import(&self, assigned: bool) -> Result<(), SqlError> {
        if !self.is_active() {
            return Err(sql_err!(
                sqlstate::NO_ACTIVE_SQL_TRANSACTION,
                "there is no transaction in progress"
            ));
        }
        if self.snapshot_taken || assigned || self.has_savepoints() {
            return Err(sql_err!(
                sqlstate::ACTIVE_SQL_TRANSACTION,
                "SET TRANSACTION SNAPSHOT must be called before any query"
            ));
        }
        if matches!(
            self.isolation,
            TransactionIsolation::ReadUncommitted | TransactionIsolation::ReadCommitted
        ) {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "a snapshot-importing transaction must have isolation level SERIALIZABLE or REPEATABLE READ"
            ));
        }
        Ok(())
    }

    pub(crate) fn prepare_snapshot_import(
        &mut self,
        assigned: bool,
    ) -> Result<SnapshotImport<'_>, SqlError> {
        self.check_snapshot_import(assigned)?;
        Ok(SnapshotImport { transaction: self })
    }

    pub fn snapshot_lsn(&self) -> Option<u64> {
        self.snapshot_lsn
    }

    pub fn snapshot_taken(&self) -> bool {
        self.snapshot_taken
    }

    pub fn status_byte(&self) -> u8 {
        match (self.mode, self.failed) {
            (TxnMode::Explicit, true) => b'E',
            (TxnMode::Explicit, false) => b'T',
            _ => b'I',
        }
    }

    pub fn touch(
        &mut self,
        table_slot: u32,
        rowid: u64,
        prior: PriorPending,
    ) -> Result<(), SqlError> {
        self.touched.push((table_slot, rowid, prior)).map_err(|_| {
            sql_err!(
                crate::sql::eval::sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "transaction touches more than {} rows (txn_rows)",
                self.touched.capacity()
            )
        })
    }

    pub fn touched(&self) -> &[(u32, u64, PriorPending)] {
        &self.touched
    }

    pub(crate) fn record_truncate(
        &mut self,
        storage: &Storage,
        tables: &[usize],
        cascade: bool,
        restart_identity: bool,
        command_id: u32,
    ) -> Result<(), SqlError> {
        if self.truncates.len() == self.truncates.capacity()
            || tables.len() > self.truncate_table_capacity()
        {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "transaction TRUNCATE capacity exceeded"
            ));
        }
        let event = TruncateEvent {
            scope: storage.runtime_input_scope(),
            targets: storage.capture_truncate_targets(tables, self.txid)?,
            command_id,
            cascade,
            restart_identity,
        };
        if let Some(owner) = &self.plan_invalidations {
            for target in event.targets.iter() {
                owner.apply(event.plan_event(target.created_at));
            }
        }
        self.truncates
            .push(event)
            .expect("TRUNCATE event capacity checked before mutation");
        Ok(())
    }

    /// Whether a TRUNCATE of table `slot` keeps its files, as PostgreSQL's
    /// does for a table created or already truncated in the current
    /// subtransaction.
    pub(crate) fn truncate_in_place(&self, slot: usize) -> bool {
        let (ddl_mark, truncate_mark) = self.savepoints.last().map_or((0, 0), |savepoint| {
            (savepoint.ddl_mark, savepoint.truncate_mark)
        });
        self.ddl[ddl_mark..]
            .iter()
            .any(|undo| matches!(undo, DdlUndo::Created(created) if *created as usize == slot))
            || self.truncates[truncate_mark..].iter().any(|event| {
                event
                    .targets
                    .iter()
                    .any(|target| usize::from(target.slot) == slot)
            })
    }

    pub(crate) fn truncates(&self) -> &[TruncateEvent] {
        &self.truncates
    }

    pub(crate) fn truncate_table_capacity(&self) -> usize {
        self.truncate_wal_tables.capacity() / 128
    }

    pub(crate) fn constraint_capacity(&self) -> usize {
        self.constraint_modes.capacity()
    }

    pub(crate) fn truncate_wal_tables<'a>(
        &'a mut self,
        event: &'a TruncateEvent,
    ) -> (&'a [crate::storage::TruncateTarget], &'a mut FixedBuf) {
        (&event.targets, &mut self.truncate_wal_tables)
    }

    /// Buffers a NOTIFY, collapsing an identical (channel, payload) already
    /// buffered in this transaction (PostgreSQL deduplicates within a
    /// transaction). The payload is copied into the companion byte buffer.
    pub fn buffer_notify(
        &mut self,
        pid: i32,
        channel: crate::sql::notify::Channel,
        payload: &str,
    ) -> Result<(), SqlError> {
        let bytes = self.notify_payloads.readable();
        let duplicate = self.pending_notifies.as_slice().iter().any(|existing| {
            existing.pid == pid
                && existing.channel.as_str() == channel.as_str()
                && &bytes[existing.payload_offset..existing.payload_offset + existing.payload_len]
                    == payload.as_bytes()
        });
        if duplicate {
            return Ok(());
        }
        let payload_offset = self.notify_payloads.mark();
        if !self.notify_payloads.append(payload.as_bytes()) {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "transaction's notification payloads exceed {} bytes (txn_notify_payloads)",
                self.notify_payloads.capacity()
            ));
        }
        self.pending_notifies
            .push(crate::sql::notify::BufferedNotify {
                pid,
                channel,
                payload_offset,
                payload_len: payload.len(),
            })
            .map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "transaction raises more than {} notifications (txn_pending_notifies)",
                    self.pending_notifies.capacity()
                )
            })
    }

    /// Buffers a LISTEN/UNLISTEN to apply at commit.
    pub fn buffer_listen_op(&mut self, op: crate::sql::notify::ListenOp) -> Result<(), SqlError> {
        self.pending_listen_ops.push(op).map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "transaction performs more than {} LISTEN/UNLISTEN operations (txn_pending_listen_ops)",
                self.pending_listen_ops.capacity()
            )
        })
    }

    pub fn pending_notify_count(&self) -> usize {
        self.pending_notifies.len()
    }

    /// Reconstructs the `i`th buffered notification (payload from the companion
    /// buffer) for delivery at commit.
    pub fn pending_notification(&self, i: usize) -> crate::sql::notify::Notification {
        let entry = self.pending_notifies.as_slice()[i];
        let bytes = &self.notify_payloads.readable()
            [entry.payload_offset..entry.payload_offset + entry.payload_len];
        crate::sql::notify::Notification::from_bytes(entry.pid, entry.channel, bytes)
    }

    pub fn pending_listen_ops(&self) -> &[crate::sql::notify::ListenOp] {
        &self.pending_listen_ops
    }

    pub(crate) fn has_session_notification_actions(&self) -> bool {
        !self.pending_notifies.is_empty() || !self.pending_listen_ops.is_empty()
    }

    /// An apply transaction belongs to exactly one subscription. A later
    /// frontier for that subscription replaces the prior one before WAL is
    /// staged; a second identity is a protocol-boundary error.
    pub(crate) fn record_subscription_advance(
        &mut self,
        advance: crate::storage::SubscriptionAdvance,
    ) -> Result<(), SqlError> {
        if let Some(existing) = self.subscription_advances.iter_mut().next() {
            if existing.name() == advance.name() {
                *existing = advance;
                return Ok(());
            }
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "one local transaction cannot apply multiple subscriptions"
            ));
        }
        self.subscription_advances.push(advance).map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "one local transaction cannot apply multiple subscriptions"
            )
        })
    }

    pub(crate) fn subscription_advances(&self) -> &[crate::storage::SubscriptionAdvance] {
        &self.subscription_advances
    }

    pub(crate) fn constraint_mode(
        &self,
        constraint: ConstraintIdentity,
        timing: crate::storage::ConstraintTiming,
    ) -> crate::sql::ast::ConstraintMode {
        if !timing.is_deferrable() {
            return crate::sql::ast::ConstraintMode::Immediate;
        }
        let constraint = self.current_constraint_identity(constraint);
        for change in self.constraint_modes.iter().rev() {
            if change.constraint.is_none()
                || change
                    .constraint
                    .map(|identity| self.current_constraint_identity(identity))
                    == Some(constraint)
            {
                return change.mode;
            }
        }
        if timing.initially_deferred() {
            crate::sql::ast::ConstraintMode::Deferred
        } else {
            crate::sql::ast::ConstraintMode::Immediate
        }
    }

    pub(crate) fn record_constraint_mode(
        &mut self,
        constraint: Option<ConstraintIdentity>,
        mode: crate::sql::ast::ConstraintMode,
    ) -> Result<(), SqlError> {
        self.constraint_modes
            .push(ConstraintModeChange { constraint, mode })
            .map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "transaction changes constraint modes more than {} times",
                    self.constraint_capacity()
                )
            })
    }

    pub(crate) fn can_record_constraint_modes(&self, additional: usize) -> bool {
        self.constraint_modes
            .len()
            .checked_add(additional)
            .is_some_and(|needed| needed <= self.constraint_modes.capacity())
    }

    pub(crate) fn rename_constraint(
        &mut self,
        table: u32,
        from: crate::storage::SqlName,
        to: crate::storage::SqlName,
    ) -> Result<(), SqlError> {
        let identity = self.constraint_identity(table, from);
        self.constraint_renames
            .push(ConstraintLifecycle::Rename { identity, to })
            .map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "transaction renames more than {} constraints",
                    self.constraint_capacity()
                )
            })
    }

    pub(crate) fn drop_constraint(
        &mut self,
        table: u32,
        name: crate::storage::SqlName,
    ) -> Result<(), SqlError> {
        let identity = self.constraint_identity(table, name);
        let ConstraintIdentity::Table { generation, .. } = identity else {
            unreachable!("table constraint lookup returns a table identity")
        };
        let next_generation = generation.checked_add(1).ok_or_else(|| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "constraint generation is exhausted"
            )
        })?;
        self.constraint_renames
            .push(ConstraintLifecycle::Drop {
                identity,
                next_generation,
            })
            .map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "transaction changes more than {} constraint identities",
                    self.constraint_capacity()
                )
            })
    }

    pub(crate) fn constraint_identity(
        &self,
        table: u32,
        name: crate::storage::SqlName,
    ) -> ConstraintIdentity {
        for event in self.constraint_renames.iter().rev() {
            match *event {
                ConstraintLifecycle::Drop {
                    identity:
                        ConstraintIdentity::Table {
                            table: identity_table,
                            name: identity_name,
                            ..
                        },
                    next_generation,
                } if identity_table == table && identity_name == name => {
                    return ConstraintIdentity::Table {
                        table,
                        name,
                        generation: next_generation,
                    };
                }
                ConstraintLifecycle::Rename {
                    identity:
                        identity @ ConstraintIdentity::Table {
                            table: identity_table,
                            ..
                        },
                    to,
                } if identity_table == table && to == name => {
                    let ConstraintIdentity::Table { generation, .. } = identity else {
                        unreachable!("constraint lifecycle contains table identities")
                    };
                    return ConstraintIdentity::Table {
                        table,
                        name,
                        generation,
                    };
                }
                _ => {}
            }
        }
        ConstraintIdentity::Table {
            table,
            name,
            generation: 0,
        }
    }

    pub(crate) fn catalog_constraint_identity(
        &self,
        identity: ConstraintIdentity,
    ) -> ConstraintIdentity {
        match identity {
            ConstraintIdentity::Table { table, name, .. } => self.constraint_identity(table, name),
            ConstraintIdentity::Trigger { .. } => identity,
        }
    }

    pub(crate) fn current_constraint_identity(
        &self,
        mut identity: ConstraintIdentity,
    ) -> ConstraintIdentity {
        if !matches!(identity, ConstraintIdentity::Table { .. }) {
            return identity;
        }
        for event in self.constraint_renames.iter() {
            if let ConstraintLifecycle::Rename {
                identity: renamed,
                to,
            } = *event
                && renamed == identity
            {
                let ConstraintIdentity::Table {
                    table, generation, ..
                } = identity
                else {
                    unreachable!("constraint lifecycle contains table identities")
                };
                identity = ConstraintIdentity::Table {
                    table,
                    name: to,
                    generation,
                };
            }
        }
        identity
    }

    pub(crate) fn dropped_constraint_names(
        &self,
        table: u32,
    ) -> impl Iterator<Item = crate::storage::SqlName> + '_ {
        self.constraint_renames
            .iter()
            .filter_map(move |event| match *event {
                ConstraintLifecycle::Drop {
                    identity:
                        ConstraintIdentity::Table {
                            table: dropped_table,
                            name,
                            ..
                        },
                    ..
                } if dropped_table == table => Some(name),
                _ => None,
            })
    }

    pub(crate) fn constraint_identity_is_current(&self, identity: ConstraintIdentity) -> bool {
        let current = self.current_constraint_identity(identity);
        match current {
            ConstraintIdentity::Table { table, name, .. } => {
                self.constraint_identity(table, name) == current
            }
            ConstraintIdentity::Trigger { .. } => true,
        }
    }

    pub(crate) fn rewind_constraints(
        &mut self,
        mode_mark: usize,
        rename_mark: usize,
        (trigger_events, pending_row_events, statement_tables): (
            crate::sql::trigger_events::TriggerEventMark,
            u64,
            u64,
        ),
    ) {
        while self.constraint_modes.len() > mode_mark {
            self.constraint_modes.pop();
        }
        while self.constraint_renames.len() > rename_mark {
            self.constraint_renames.pop();
        }
        self.trigger_events.rewind(trigger_events);
        self.pending_row_events.rewind(pending_row_events);
        let end = self.trigger_events.end();
        for (_, start) in &mut self.command_event_starts {
            *start = (*start).min(end);
        }
        // State a rolled-back part of a statement created goes with it.
        let mut kept = 0;
        for index in 0..self.statement_table_count {
            let entry = self.statement_tables[index];
            if entry.serial > statement_tables {
                continue;
            }
            self.statement_tables[kept] = entry;
            kept += 1;
        }
        self.statement_table_count = kept;
    }

    pub(crate) fn queue_constraint_trigger(
        &mut self,
        identity: ConstraintIdentity,
        effective_table: u16,
        event: u8,
        updated_columns: ColumnSet,
        old: Option<&[u8]>,
        new: Option<&[u8]>,
    ) -> Result<(), SqlError> {
        self.queue_trigger_event(
            DeferredTriggerKind::Constraint {
                identity,
                effective_table,
                trigger_depth: self.after_event_owner().0,
                command: self.after_event_owner().1,
            },
            event,
            updated_columns,
            old,
            new,
        )
    }

    pub(crate) fn queue_after_row_trigger(
        &mut self,
        trigger_slot: u16,
        effective_table: u16,
        event: u8,
        updated_columns: ColumnSet,
        old: Option<&[u8]>,
        new: Option<&[u8]>,
    ) -> Result<(), SqlError> {
        self.queue_trigger_event(
            DeferredTriggerKind::AfterRow {
                trigger_slot,
                effective_table,
                trigger_depth: self.after_event_owner().0,
                command: self.after_event_owner().1,
            },
            event,
            updated_columns,
            old,
            new,
        )
    }

    fn queue_trigger_event(
        &mut self,
        kind: DeferredTriggerKind,
        event: u8,
        updated_columns: ColumnSet,
        old: Option<&[u8]>,
        new: Option<&[u8]>,
    ) -> Result<(), SqlError> {
        self.trigger_events
            .push(
                &DeferredTriggerEvent {
                    kind,
                    event,
                    updated_columns,
                    old: None,
                    new: None,
                },
                old,
                new,
            )
            .map(|_| ())
    }

    /// Holds a foreign key check of the row being written until its AFTER
    /// triggers are queued, so it takes its place among them by name.
    #[expect(
        clippy::too_many_arguments,
        reason = "a pending check carries its complete queued identity"
    )]
    pub(crate) fn pend_key_check_event(
        &mut self,
        table: u16,
        trigger_name: crate::storage::SqlName,
        identity: ConstraintIdentity,
        check: KeyCheck,
        effective_table: u16,
        event: u8,
        rowid: u64,
        written: u32,
        old: Option<&[u8]>,
    ) -> Result<(), SqlError> {
        let (trigger_depth, command) = self.after_event_owner();
        let kind = DeferredTriggerKind::KeyCheck {
            identity,
            check,
            effective_table,
            trigger_depth,
            command,
            rowid,
            written,
        };
        self.pending_row_events
            .push(table, trigger_name, kind, event, old)
    }

    /// Queues the pending foreign key checks of tables other than `table`,
    /// then those of `table` named before `before` (all of them without a
    /// name), in name order.
    pub(crate) fn queue_pending_row_events(
        &mut self,
        table: impl Fn(u16) -> bool,
        before: Option<&str>,
    ) -> Result<(), SqlError> {
        while let Some(index) = self.pending_row_events.next(&table, before) {
            let entry = self.pending_row_events.entries[index];
            let old = entry.old.map(|(offset, length)| {
                &self.pending_row_events.bytes.readable()[offset..offset + length]
            });
            self.trigger_events.push(
                &DeferredTriggerEvent {
                    kind: entry.kind,
                    event: entry.event,
                    updated_columns: ColumnSet::EMPTY,
                    old: None,
                    new: None,
                },
                old,
                None,
            )?;
            self.pending_row_events.remove(index);
        }
        Ok(())
    }

    /// Queues every pending foreign key check in the order it was written.
    pub(crate) fn queue_all_pending_row_events(&mut self) -> Result<(), SqlError> {
        while !self.pending_row_events.entries.is_empty() {
            let entry = self.pending_row_events.entries[0];
            let old = entry.old.map(|(offset, length)| {
                &self.pending_row_events.bytes.readable()[offset..offset + length]
            });
            self.trigger_events.push(
                &DeferredTriggerEvent {
                    kind: entry.kind,
                    event: entry.event,
                    updated_columns: ColumnSet::EMPTY,
                    old: None,
                    new: None,
                },
                old,
                None,
            )?;
            self.pending_row_events.remove(0);
        }
        Ok(())
    }

    /// The statement (trigger depth, command) that fires the AFTER events of
    /// the write running now.
    pub(crate) fn after_event_owner(&self) -> (u16, u32) {
        match self.after_event_owner {
            Some(owner) if owner.depth == self.trigger_depth => {
                (owner.owner_depth, owner.owner_command)
            }
            _ => (self.trigger_depth, self.command_id),
        }
    }

    /// Whether the write running now leaves its AFTER events to an enclosing
    /// statement.
    pub(crate) fn defers_after_events(&self) -> bool {
        self.after_event_owner
            .is_some_and(|owner| owner.depth == self.trigger_depth)
    }

    /// Installs the owner of the AFTER events of writes at `owner.depth`,
    /// returning the one it replaces.
    pub(crate) fn replace_after_event_owner(
        &mut self,
        owner: Option<AfterEventOwner>,
    ) -> Option<AfterEventOwner> {
        core::mem::replace(&mut self.after_event_owner, owner)
    }

    /// The statement trigger state of `table` and `event` in the statement
    /// owning the running write's AFTER events, created when missing. Entries
    /// of statements that ended (deeper ones, or another command at the same
    /// depth) are dropped first.
    fn statement_table_events(
        &mut self,
        target: crate::storage::TriggerTarget,
        event: u8,
    ) -> Result<&mut StatementTableEvents, SqlError> {
        let (depth, command) = self.after_event_owner();
        let mut kept = 0;
        for index in 0..self.statement_table_count {
            let entry = self.statement_tables[index];
            if entry.depth >= depth && entry.command != command {
                continue;
            }
            self.statement_tables[kept] = entry;
            kept += 1;
        }
        self.statement_table_count = kept;
        if let Some(index) = self.statement_tables[..kept].iter().position(|entry| {
            entry.depth == depth
                && entry.command == command
                && entry.target == target
                && entry.event == event
        }) {
            return Ok(&mut self.statement_tables[index]);
        }
        if kept == STATEMENT_TABLE_EVENTS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "statement triggers of more than {} table operations are pending",
                STATEMENT_TABLE_EVENTS
            ));
        }
        self.statement_table_serial += 1;
        self.statement_tables[kept] = StatementTableEvents {
            serial: self.statement_table_serial,
            depth,
            command,
            target,
            event,
            before_fired: false,
            after: None,
        };
        self.statement_table_count += 1;
        Ok(&mut self.statement_tables[kept])
    }

    /// Whether `table`'s BEFORE STATEMENT triggers for `event` fire now: once
    /// per table and operation in a statement, its referential actions and
    /// its data-modifying `WITH` sub-statements included.
    pub(crate) fn claim_before_statement(
        &mut self,
        table: u16,
        event: u8,
    ) -> Result<bool, SqlError> {
        let entry =
            self.statement_table_events(crate::storage::TriggerTarget::Table(table), event)?;
        Ok(!core::mem::replace(&mut entry.before_fired, true))
    }

    /// Undoes [`Self::claim_before_statement`] for an attempt that waited
    /// while its BEFORE STATEMENT triggers fired and will fire them again.
    pub(crate) fn release_before_statement(
        &mut self,
        table: u16,
        event: u8,
    ) -> Result<(), SqlError> {
        self.statement_table_events(crate::storage::TriggerTarget::Table(table), event)?
            .before_fired = false;
        Ok(())
    }

    /// Starts queuing `table`'s AFTER STATEMENT triggers for `event` in the
    /// statement owning the running write's AFTER events: those an earlier
    /// change of the same table and operation queued and that have not
    /// fired are dropped (PostgreSQL's `cancel_prior_stmt_triggers`). Returns
    /// where the new ones start.
    pub(crate) fn begin_after_statement_triggers(
        &mut self,
        target: crate::storage::TriggerTarget,
        event: u8,
    ) -> Result<u64, SqlError> {
        let (trigger_depth, command) = self.after_event_owner();
        if let Some((start, end)) = self.statement_table_events(target, event)?.after {
            let mut id = start;
            while id < end && id < self.trigger_events.end() {
                let (queued, next, fired) = self.trigger_events.event(id)?;
                if !fired
                    && queued.event == event
                    && matches!(
                        queued.kind,
                        DeferredTriggerKind::AfterStatement {
                            target: queued_target,
                            trigger_depth: depth,
                            command: queued_by,
                            ..
                        } if queued_target == target
                            && depth == trigger_depth
                            && queued_by == command
                    )
                {
                    self.trigger_events.fire(id)?;
                }
                id = next;
            }
        }
        Ok(self.trigger_events.end())
    }

    /// Queues one AFTER STATEMENT trigger of `table` for `event`.
    pub(crate) fn queue_after_statement_trigger(
        &mut self,
        trigger_slot: u16,
        target: crate::storage::TriggerTarget,
        event: u8,
        updated_columns: ColumnSet,
    ) -> Result<(), SqlError> {
        let (trigger_depth, command) = self.after_event_owner();
        self.queue_trigger_event(
            DeferredTriggerKind::AfterStatement {
                trigger_slot,
                target,
                trigger_depth,
                command,
            },
            event,
            updated_columns,
            None,
            None,
        )
    }

    /// Records the AFTER STATEMENT triggers queued since `start` as those a
    /// later change of `table` for `event` replaces.
    pub(crate) fn finish_after_statement_triggers(
        &mut self,
        target: crate::storage::TriggerTarget,
        event: u8,
        start: u64,
    ) -> Result<(), SqlError> {
        let end = self.trigger_events.end();
        self.statement_table_events(target, event)?.after = (end > start).then_some((start, end));
        Ok(())
    }

    /// Queues one transition row of `table` for the statement owning the
    /// running write's AFTER events.
    pub(crate) fn queue_transition_row(
        &mut self,
        table: u16,
        event: u8,
        old: Option<&[u8]>,
        new: Option<&[u8]>,
    ) -> Result<(), SqlError> {
        let (trigger_depth, command) = self.after_event_owner();
        let id = self.trigger_events.push(
            &DeferredTriggerEvent {
                kind: DeferredTriggerKind::Transition {
                    effective_table: table,
                    trigger_depth,
                    command,
                },
                event,
                updated_columns: ColumnSet::EMPTY,
                old: None,
                new: None,
            },
            old,
            new,
        )?;
        self.last_transition_row = Some(id);
        self.trigger_events.fire(id)
    }

    /// Whether a transition row (see [`Self::queue_transition_row`]) may be
    /// queued at or after event `start`.
    pub(crate) fn has_queued_transition_rows(&self, start: u64) -> bool {
        self.last_transition_row
            .is_some_and(|last| last >= start && last < self.trigger_events.end())
    }

    pub(crate) fn attach_trigger_event_spill(
        &mut self,
        spill: crate::sql::trigger_events::SharedTriggerEventSpill,
    ) {
        self.trigger_events.attach_spill(spill);
    }

    /// The queued event `id`, the identity of the next one, and whether it
    /// fired.
    pub(crate) fn trigger_event(
        &mut self,
        id: u64,
    ) -> Result<(DeferredTriggerEvent, u64, bool), SqlError> {
        self.trigger_events.event(id)
    }

    /// The first event `command` can have queued.
    pub(crate) fn trigger_events_from(&self, command: u32) -> u64 {
        self.command_event_starts
            .iter()
            .rev()
            .find(|(started, _)| *started == command)
            .map_or(0, |(_, start)| *start)
    }

    /// The identity one past the last queued event.
    pub(crate) fn trigger_events_end(&self) -> u64 {
        self.trigger_events.end()
    }

    /// There are no pending row events or retained trigger events.
    pub(crate) fn trigger_queue_is_empty(&self) -> bool {
        self.pending_row_events.entries.is_empty() && self.trigger_events.end() == 0
    }

    pub(crate) fn has_deferred_triggers(&mut self) -> Result<bool, SqlError> {
        Ok(!self.pending_row_events.entries.is_empty() || self.trigger_events.has_waiting()?)
    }

    /// Copies a queued row image into `arena`.
    pub(crate) fn trigger_event_tuple<'a>(
        &mut self,
        tuple: DeferredTriggerTuple,
        arena: &'a crate::mem::arena::Arena,
    ) -> Result<&'a [u8], SqlError> {
        let bytes = arena
            .alloc_slice_with(tuple.length as usize, |_| 0u8)
            .map_err(|_| crate::sql::eval::arena_full())?;
        self.trigger_events.tuple(tuple, bytes)?;
        Ok(bytes)
    }

    /// Marks a queued event fired. Statement and savepoint rollback re-arm it.
    pub(crate) fn fire_trigger_event(&mut self, id: u64) -> Result<(), SqlError> {
        self.trigger_events.fire(id)
    }

    /// Empties the event queue once every event fired and no SQL savepoint
    /// can make one live again. Fired events otherwise form the undo state
    /// for `ROLLBACK TO SAVEPOINT`.
    pub(crate) fn compact_trigger_events(&mut self) {
        if self.commit_preparing() || !self.savepoints.is_empty() {
            return;
        }
        if self.pending_row_events.entries.is_empty()
            && matches!(self.trigger_events.has_waiting(), Ok(false))
        {
            self.trigger_events.clear();
        }
    }

    /// Discards this transaction's buffered notifications and listen ops (at
    /// commit after they are applied, and at rollback).
    pub fn clear_pending_notifications(&mut self) {
        self.pending_notifies.clear();
        self.notify_payloads.clear();
        self.pending_listen_ops.clear();
    }

    /// Rewinds the notification buffers to a savepoint's marks (ROLLBACK TO).
    pub fn rewind_notifications(
        &mut self,
        notify_mark: usize,
        payload_mark: usize,
        listen_mark: usize,
    ) {
        while self.pending_notifies.len() > notify_mark {
            self.pending_notifies.pop();
        }
        self.notify_payloads.truncate_to(payload_mark);
        while self.pending_listen_ops.len() > listen_mark {
            self.pending_listen_ops.pop();
        }
    }

    /// Establishes a savepoint at the current undo position. A duplicate name
    /// is allowed (PostgreSQL shadows the older one).
    pub(crate) fn savepoint(
        &mut self,
        name: &str,
        wal_mark: usize,
        lock_mark: u64,
        cursor_mark: Option<super::cursor::CursorCreationMark>,
    ) -> Result<(), SqlError> {
        let sp = Savepoint {
            name: {
                let mut s = StackStr::new();
                let _ = core::fmt::Write::write_str(&mut s, name);
                s
            },
            read_only: self.read_only,
            read_only_source: self.sources.read_only,
            touched_mark: self.touched.len(),
            truncate_mark: self.truncates.len(),
            ddl_mark: self.ddl.len(),
            statistics_mark: self.statistics_undo.len(),
            wal_mark,
            lock_mark,
            cursor_mark,
            notify_mark: self.pending_notifies.len(),
            notify_payload_mark: self.notify_payloads.mark(),
            listen_mark: self.pending_listen_ops.len(),
            subscription_advance_mark: self.subscription_advances.len(),
            constraint_mode_mark: self.constraint_modes.len(),
            constraint_rename_mark: self.constraint_renames.len(),
            trigger_event_mark: self.trigger_events.mark(),
            pending_row_event_mark: self.pending_row_events.serial,
            statement_table_mark: self.statement_table_serial,
            failed: self.failed,
        };
        self.savepoints.push(sp).map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "more than {} active savepoints",
                self.savepoints.capacity()
            )
        })
    }

    pub(crate) fn statement_mark(&self, wal: usize, lock: u64) -> StatementMark {
        StatementMark {
            txid: self.txid,
            touched: self.touched.len(),
            truncates: self.truncates.len(),
            ddl: self.ddl.len(),
            statistics: self.statistics_undo.len(),
            wal,
            lock,
            notifications: self.pending_notifies.len(),
            notification_payload: self.notify_payloads.mark(),
            listen_ops: self.pending_listen_ops.len(),
            subscription_advances: self.subscription_advances.len(),
            constraint_modes: self.constraint_modes.len(),
            constraint_renames: self.constraint_renames.len(),
            trigger_events: self.trigger_events.mark(),
            pending_row_events: self.pending_row_events.serial,
            statement_tables: self.statement_table_serial,
        }
    }

    pub(crate) fn transaction_effect_mark(&self) -> TransactionEffectMark {
        TransactionEffectMark([
            self.touched.len() as u64,
            self.truncates.len() as u64,
            self.ddl.len() as u64,
            self.statistics_undo.len() as u64,
            self.pending_notifies.len() as u64,
            self.notify_payloads.mark() as u64,
            self.pending_listen_ops.len() as u64,
            self.subscription_advances.len() as u64,
            self.constraint_modes.len() as u64,
            self.constraint_renames.len() as u64,
            self.trigger_events.end(),
            u64::from(self.trigger_events.mark().fired),
            self.pending_row_events.serial,
        ])
    }

    pub(crate) fn owns_statement_mark(&self, mark: StatementMark) -> bool {
        self.is_active() && self.txid == mark.txid
    }

    /// Index of the most recent savepoint with this name.
    pub fn savepoint_index(&self, name: &str) -> Option<usize> {
        self.savepoints
            .as_slice()
            .iter()
            .rposition(|s| s.name.as_str() == name)
    }

    pub fn savepoint_at(&self, index: usize) -> Savepoint {
        self.savepoints.as_slice()[index].clone()
    }

    /// Drops the savepoint at `index` and every one nested inside it (for
    /// `RELEASE SAVEPOINT`; the changes themselves are kept).
    pub fn release_savepoints_from(&mut self, index: usize) {
        for descriptor in self.large_object_descriptors.iter_mut() {
            if descriptor.active && descriptor.opened_savepoint_depth > index {
                descriptor.opened_savepoint_depth = index;
            }
        }
        while self.savepoints.len() > index {
            self.savepoints.pop();
        }
    }

    /// Drops savepoints nested strictly inside `index`, keeping `index` itself (for
    /// `ROLLBACK TO SAVEPOINT`, which leaves the target reusable).
    pub fn rollback_savepoints_after(&mut self, index: usize) {
        self.rollback_large_object_descriptors_to(index + 1);
        while self.savepoints.len() > index + 1 {
            self.savepoints.pop();
        }
    }

    pub(crate) fn rewind_to_savepoint(&mut self, index: usize, boundary: &Savepoint) {
        self.rewind_touched(boundary.touched_mark);
        self.rewind_truncates(boundary.truncate_mark);
        self.rewind_ddl(boundary.ddl_mark);
        self.rewind_statistics(boundary.statistics_mark);
        self.rewind_subscription_advances(boundary.subscription_advance_mark);
        self.rewind_constraints(
            boundary.constraint_mode_mark,
            boundary.constraint_rename_mark,
            (
                boundary.trigger_event_mark,
                boundary.pending_row_event_mark,
                boundary.statement_table_mark,
            ),
        );
        self.rewind_notifications(
            boundary.notify_mark,
            boundary.notify_payload_mark,
            boundary.listen_mark,
        );
        self.rollback_savepoints_after(index);
        self.read_only = boundary.read_only;
        self.restore_read_only_source(boundary.read_only_source);
        self.failed = boundary.failed;
    }

    /// Truncates the undo logs back to the given marks, returning the removed
    /// touched entries (newest first) so the caller can reverse them.
    pub fn rewind_touched(&mut self, touched_mark: usize) {
        while self.touched.len() > touched_mark {
            self.touched.pop();
        }
    }

    pub(crate) fn rewind_truncates(&mut self, truncate_mark: usize) {
        while self.truncates.len() > truncate_mark {
            let event = self.truncates.pop().expect("nonempty TRUNCATE event list");
            if let Some(owner) = &self.plan_invalidations {
                for target in event.targets.iter() {
                    owner.apply(event.plan_event(target.created_at));
                }
            }
        }
    }

    pub fn rewind_ddl(&mut self, ddl_mark: usize) {
        while self.ddl.len() > ddl_mark {
            self.ddl.pop().expect("DDL exceeds its rewind mark");
            let event = self
                .ddl_plan_events
                .pop()
                .expect("DDL events parallel their changes");
            if let Some(owner) = &self.plan_invalidations {
                owner.apply(event);
            }
            self.ddl_origins.pop();
        }
    }

    pub(crate) fn record_statistics(&mut self, table: u32) -> Result<(), SqlError> {
        self.statistics_undo
            .push(StatisticsUndo::Table { table, event: None })
            .map_err(|_| {
                sql_err!(
                    crate::sql::eval::sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "more than {} ANALYZE targets in one transaction",
                    self.statistics_undo.capacity()
                )
            })
    }

    pub(crate) fn record_statistics_plan_change(
        &mut self,
        storage: &crate::storage::Storage,
        table: u32,
    ) {
        let Some(StatisticsUndo::Table {
            table: selected,
            event,
        }) = self.statistics_undo.last_mut()
        else {
            panic!("ANALYZE retained its statistics receipt before publication")
        };
        assert_eq!(*selected, table, "ANALYZE publishes its admitted relation");
        assert!(
            event.is_none(),
            "ANALYZE publishes each relation estimate once"
        );
        let captured = super::plan_invalidations::PlanInvalidationEvent {
            scope: storage.runtime_input_scope(),
            change: super::plan_invalidations::CatalogPlanChange {
                global: false,
                roles: false,
            },
            selected: Some(crate::storage::SelectedPlanTarget::Relation {
                created_at: storage
                    .table_def(table as usize, self.txid)
                    .identity()
                    .created_at,
            }),
        };
        *event = Some(captured);
        // PostgreSQL heap_inplace_update_and_unlock sends an immediate shared
        // invalidation and retains another receipt for commit or local abort.
        storage.publish_plan_invalidations(core::iter::once(captured));
    }

    pub(crate) fn record_extended_statistics(&mut self, slot: u32) -> Result<(), SqlError> {
        self.statistics_undo
            .push(StatisticsUndo::Extended(slot))
            .map_err(|_| {
                sql_err!(
                    crate::sql::eval::sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "more than {} ANALYZE targets in one transaction",
                    self.statistics_undo.capacity()
                )
            })
    }

    pub(crate) fn statistics_undo(&self) -> &[StatisticsUndo] {
        &self.statistics_undo
    }

    pub(crate) fn rewind_statistics(&mut self, mark: usize) {
        while self.statistics_undo.len() > mark {
            if let Some(StatisticsUndo::Table {
                event: Some(event), ..
            }) = self.statistics_undo.pop()
                && let Some(owner) = &self.plan_invalidations
            {
                owner.apply(event);
            }
        }
    }

    pub(crate) fn rewind_subscription_advances(&mut self, mark: usize) {
        while self.subscription_advances.len() > mark {
            self.subscription_advances.pop();
        }
    }

    pub(crate) fn write_table_definition(
        &mut self,
        storage: &crate::storage::Storage,
        target: crate::storage::TableDefinitionTarget,
        definition: crate::storage::TableDefBuilder,
        column_mapping: &[Option<crate::storage::SqlName>; crate::storage::MAX_COLUMNS],
        row_rewrite: crate::storage::RowRewrite,
        invalidated_statistics: crate::storage::ColumnSet,
    ) -> Result<crate::storage::TableDefinitionTarget, SqlError> {
        if target.transaction() != self.txid {
            return Err(sql_err!(
                crate::sql::eval::sqlstate::SERIALIZATION_FAILURE,
                "table definition selection belongs to another transaction"
            ));
        }
        let change = storage.write_table_def(
            target,
            definition,
            column_mapping,
            row_rewrite,
            invalidated_statistics,
        )?;
        if let Err(error) = self.record_ddl(storage, DdlUndo::TableAltered(change)) {
            storage.rollback_table_def(change);
            return Err(error);
        }
        Ok(change.row_target())
    }

    pub(crate) fn table_definition_changes(
        &self,
    ) -> impl Iterator<Item = crate::storage::TableDefinitionChange> + Clone {
        self.ddl().iter().filter_map(|undo| match undo {
            DdlUndo::TableAltered(change) => Some(*change),
            _ => None,
        })
    }

    pub(crate) fn type_commit_changes(
        &self,
    ) -> impl Iterator<Item = crate::storage::TypeCommitChange> + Clone {
        self.ddl().iter().filter_map(|undo| {
            use crate::storage::TypeCommitChange;
            Some(match undo {
                DdlUndo::DomainCreated(undo)
                | DdlUndo::DomainDropped(undo)
                | DdlUndo::EnumCreated(undo)
                | DdlUndo::EnumDropped(undo)
                | DdlUndo::CompositeCreated(undo)
                | DdlUndo::CompositeDropped(undo) => TypeCommitChange::Lifecycle(*undo),
                DdlUndo::DomainAltered(undo) => TypeCommitChange::Definition(undo.target()),
                DdlUndo::EnumAltered(undo) => TypeCommitChange::Definition(undo.target()),
                DdlUndo::CompositeAltered(undo) => TypeCommitChange::Definition(undo.target()),
                _ => return None,
            })
        })
    }

    pub(crate) fn index_generation_changes(
        &self,
    ) -> impl Iterator<Item = crate::storage::IndexGenerationChange> + Clone {
        self.ddl().iter().filter_map(|undo| {
            use crate::storage::IndexGenerationChange;
            Some(match undo {
                DdlUndo::IndexCreated(slot) => IndexGenerationChange::Created(*slot as usize),
                DdlUndo::IndexDropped(slot) => IndexGenerationChange::Dropped(*slot as usize),
                DdlUndo::IndexAltered { slot, .. } => IndexGenerationChange::State(*slot as usize),
                DdlUndo::IndexRenamed { slot, .. } => {
                    IndexGenerationChange::Renamed(*slot as usize)
                }
                _ => return None,
            })
        })
    }

    pub(crate) fn write_row(
        &mut self,
        storage: &crate::storage::Storage,
        target: crate::storage::TableDefinitionTarget,
        rowid: u64,
        command: u32,
        image: Option<crate::storage::HeapRowRead>,
        statistics: crate::storage::RowWriteStatistics,
    ) -> Result<crate::storage::PendingWriteUndo, SqlError> {
        self.write_row_at(
            storage,
            target,
            crate::storage::WriteRowIdentity::Existing(rowid),
            command,
            image,
            statistics,
        )
    }

    pub(crate) fn write_row_at(
        &mut self,
        storage: &crate::storage::Storage,
        target: crate::storage::TableDefinitionTarget,
        row: crate::storage::WriteRowIdentity,
        command: u32,
        image: Option<crate::storage::HeapRowRead>,
        statistics: crate::storage::RowWriteStatistics,
    ) -> Result<crate::storage::PendingWriteUndo, SqlError> {
        if target.transaction() != self.txid {
            return Err(sql_err!(
                crate::sql::eval::sqlstate::SERIALIZATION_FAILURE,
                "row definition selection belongs to another transaction"
            ));
        }
        let rowid = row.get();
        let stores_image = image.is_some();
        let written = storage.write_pending_image_at(target, row, command, image, statistics);
        self.record_row_write(storage, target, rowid, stores_image, written)
    }

    /// Writes a table rewrite's image of a row under the rewritten
    /// definition `target` selects, keeping the row's identifier.
    pub(crate) fn write_rewritten_row(
        &mut self,
        storage: &crate::storage::Storage,
        target: crate::storage::TableDefinitionTarget,
        rowid: u64,
        command: u32,
        image: crate::storage::HeapRowRead,
    ) -> Result<crate::storage::PendingWriteUndo, SqlError> {
        if target.transaction() != self.txid {
            return Err(sql_err!(
                crate::sql::eval::sqlstate::SERIALIZATION_FAILURE,
                "row definition selection belongs to another transaction"
            ));
        }
        let written = storage.write_rewritten_image(target, rowid, command, image);
        self.record_row_write(storage, target, rowid, true, written)
    }

    /// Writes a prepared transaction's final image of the row, replayed from
    /// its journal.
    pub(crate) fn write_replayed_row(
        &mut self,
        storage: &crate::storage::Storage,
        target: crate::storage::TableDefinitionTarget,
        rowid: u64,
        command: u32,
        image: crate::storage::HeapRowRead,
    ) -> Result<crate::storage::PendingWriteUndo, SqlError> {
        if target.transaction() != self.txid {
            return Err(sql_err!(
                crate::sql::eval::sqlstate::SERIALIZATION_FAILURE,
                "row definition selection belongs to another transaction"
            ));
        }
        let written = storage.write_replayed_image(target, rowid, command, image);
        self.record_row_write(storage, target, rowid, true, written)
    }

    fn record_row_write(
        &mut self,
        storage: &crate::storage::Storage,
        target: crate::storage::TableDefinitionTarget,
        rowid: u64,
        stores_image: bool,
        written: Result<crate::storage::PendingWriteUndo, SqlError>,
    ) -> Result<crate::storage::PendingWriteUndo, SqlError> {
        // The row is published (or not written): other writers' key checks
        // of the table may proceed.
        storage.release_table_keys(target.table());
        let undo = written?;
        if let Err(error) = self.touch(target.table() as u32, rowid, undo) {
            storage.restore_pending(target.table(), rowid, self.txid, undo);
            return Err(error);
        }
        // A data-changing statement prepares the row's commit keys as it
        // stores the row, as PostgreSQL computes index keys, so an error a
        // key raises comes from that row's write.
        if stores_image && crate::sql::query::routine_calls_replay_by_order() {
            let at = self.touched().len() - 1;
            storage.prepare_touched_row_keys(self.txid, &self.touched()[at..])?;
        }
        Ok(undo)
    }

    /// Deletes a row an `UPDATE` or `MERGE` moves to another partition. The
    /// storage marks the deletion as a move so concurrent lockers fail with
    /// PostgreSQL's `40001` instead of skipping the row.
    pub(crate) fn move_row_out(
        &mut self,
        storage: &crate::storage::Storage,
        target: crate::storage::TableDefinitionTarget,
        rowid: u64,
        command: u32,
        statistics: crate::storage::RowWriteStatistics,
    ) -> Result<crate::storage::PendingWriteUndo, SqlError> {
        if target.transaction() != self.txid {
            return Err(sql_err!(
                crate::sql::eval::sqlstate::SERIALIZATION_FAILURE,
                "row definition selection belongs to another transaction"
            ));
        }
        let undo = storage.write_pending_move_out(target, rowid, command, statistics)?;
        if let Err(error) = self.touch(target.table() as u32, rowid, undo) {
            storage.restore_pending(target.table(), rowid, self.txid, undo);
            return Err(error);
        }
        Ok(undo)
    }

    pub(crate) fn record_table_drop(
        &mut self,
        storage: &crate::storage::Storage,
        undo: crate::storage::CatalogDdlUndo,
    ) -> Result<(), SqlError> {
        storage.validate_table_drop(undo, self.txid)?;
        if let Err(error) = self.record_ddl(storage, DdlUndo::Dropped(undo)) {
            storage.finish_table_drop(undo, crate::storage::CatalogDdlDecision::Rollback);
            return Err(error);
        }
        // Every path that drops a foreign table, including a cascade from its
        // partitioned parent or schema, drops its `pg_foreign_table` binding.
        if let Ok(table) = u16::try_from(undo.slot())
            && let Some((binding, _)) = storage.foreign_table(table, self.txid)
        {
            let class = crate::storage::foreign::ForeignObjectClass::Table;
            storage.foreign_catalog_drop(class, binding, self.txid)?;
            if let Err(error) =
                self.record_ddl(storage, DdlUndo::ForeignTableDropped(binding as u32))
            {
                storage.foreign_catalog_rollback_drop(class, binding, self.txid);
                return Err(error);
            }
        }
        Ok(())
    }

    pub(crate) fn record_matview_change(
        &mut self,
        storage: &crate::storage::Storage,
        change: crate::storage::MatviewDdlUndo,
    ) -> Result<(), SqlError> {
        storage.validate_matview_change(change, self.txid)?;
        if let Err(error) = self.record_ddl(storage, DdlUndo::MatviewChanged(change)) {
            storage.finish_matview_change(change, crate::storage::CatalogDdlDecision::Rollback);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn record_routine_change(
        &mut self,
        storage: &crate::storage::Storage,
        change: crate::storage::RoutineChange,
    ) -> Result<(), SqlError> {
        storage.validate_routine_change(change, self.txid)?;
        if let Err(error) = self.record_ddl(storage, DdlUndo::RoutineChanged(change)) {
            storage.finish_routine_change(change, crate::storage::CatalogDdlDecision::Rollback);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn record_sequence_change(
        &mut self,
        storage: &crate::storage::Storage,
        change: crate::storage::SequenceChange,
    ) -> Result<(), SqlError> {
        storage.validate_sequence_change(change, self.txid)?;
        if let Err(error) = self.record_ddl(storage, DdlUndo::SequenceChanged(change)) {
            storage.finish_sequence_change(change, crate::storage::CatalogDdlDecision::Rollback);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn record_catalog_change(
        &mut self,
        storage: &crate::storage::Storage,
        undo: DdlUndo,
    ) -> Result<(), SqlError> {
        if let Err(error) = self.record_ddl(storage, undo.clone()) {
            super::rollback_catalog_change(storage, undo, self.txid);
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn record_ddl(&mut self, storage: &Storage, undo: DdlUndo) -> Result<(), SqlError> {
        if self.ddl.len() == self.ddl.capacity()
            || self.ddl_plan_events.len() == self.ddl_plan_events.capacity()
        {
            return Err(sql_err!(
                crate::sql::eval::sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "transaction contains more than {} catalog changes",
                self.ddl.capacity()
            ));
        }
        let event =
            super::plan_invalidations::PlanInvalidationEvent::capture(storage, &undo, self.txid)?;
        // The changing client's own connections see the change at once.
        if let Some(target) = foreign_connection_target(&undo) {
            storage.invalidate_foreign_connections(
                target,
                crate::storage::ForeignInvalidation::Owner(storage.current_connection_id()),
            );
        }
        self.ddl
            .push(undo)
            .expect("DDL capacity was checked before capturing its event");
        self.ddl_origins
            .push(self.ddl_origin)
            .expect("parallel DDL origin pool has the same capacity");
        self.ddl_plan_events
            .push(event)
            .expect("parallel DDL event pool has the same capacity");
        if let Some(owner) = &self.plan_invalidations {
            owner.apply(event);
        }
        Ok(())
    }

    pub(crate) fn bind_plan_invalidations(
        &mut self,
        owner: &std::sync::Arc<super::plan_invalidations::LocalPlanInvalidations>,
    ) -> Result<(), SqlError> {
        if let Some(current) = &self.plan_invalidations {
            if std::sync::Arc::ptr_eq(current, owner) {
                return Ok(());
            }
            if self.mode != TxnMode::Idle {
                return Err(sql_err!(
                    sqlstate::OBJECT_IN_USE,
                    "active transaction cannot change its SQL plan owner"
                ));
            }
        }
        self.plan_invalidations = Some(std::sync::Arc::clone(owner));
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn plan_invalidation_owner(
        &self,
    ) -> Option<&std::sync::Arc<super::plan_invalidations::LocalPlanInvalidations>> {
        self.plan_invalidations.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn plan_invalidation_stamp(
        &self,
        depends_on_roles: bool,
    ) -> Result<super::plan_invalidations::LocalPlanStamp, SqlError> {
        self.plan_invalidations
            .as_ref()
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "transaction has no SQL plan invalidation owner"
                )
            })?
            .stamp(depends_on_roles)
    }

    pub(crate) fn watch_plan_inputs(
        &self,
        storage: &Storage,
        depends_on_roles: bool,
        dependencies: crate::mem::lease_pool::SharedSlice<crate::storage::RuntimeInputDependency>,
        own_routine: Option<i32>,
    ) -> Result<super::plan_invalidations::LocalPlanStamp, SqlError> {
        let owner = self.plan_invalidations.as_ref().ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "transaction has no SQL plan invalidation owner"
            )
        })?;
        storage.register_plan_backend(owner)?;
        owner.watch(
            depends_on_roles,
            storage.runtime_input_scope(),
            dependencies,
            own_routine,
        )
    }

    pub(crate) fn invalidate_prepared_plan_inputs(&self) {
        if let Some(owner) = &self.plan_invalidations {
            for event in self.plan_events() {
                owner.apply(event);
            }
        }
    }

    /// Prepared transaction data has no backend. Moving it cannot exchange
    /// the frontend's plan ownership with a reused detached slot.
    pub(crate) fn swap_prepared_state(&mut self, detached: &mut Self) {
        assert!(detached.plan_invalidations.is_none());
        core::mem::swap(self, detached);
        core::mem::swap(
            &mut self.plan_invalidations,
            &mut detached.plan_invalidations,
        );
    }

    /// Prepared changes never belonged to the resolving backend's local plans.
    /// Their commit publishes shared invalidations; rollback publishes none.
    pub(crate) fn with_detached_plan_owner<R>(
        &mut self,
        resolve: impl FnOnce(&mut Self) -> R,
    ) -> R {
        struct RestoreOwner<'a> {
            transaction: &'a mut TxnState,
            owner: Option<std::sync::Arc<super::plan_invalidations::LocalPlanInvalidations>>,
        }
        impl Drop for RestoreOwner<'_> {
            fn drop(&mut self) {
                self.transaction.plan_invalidations = self.owner.take();
            }
        }
        let owner = self.plan_invalidations.take();
        let restore = RestoreOwner {
            transaction: self,
            owner,
        };
        let result = resolve(&mut *restore.transaction);
        assert!(restore.transaction.plan_invalidations.is_none());
        result
    }

    /// A queued commit and its waiting frontend share the same backend until
    /// the frontend collects its durable result.
    pub(crate) fn stage_commit_state(&mut self, worker: &mut Self) {
        let owner = self.plan_invalidations.clone();
        core::mem::swap(self, worker);
        self.plan_invalidations = owner;
    }

    pub(crate) fn finish_commit_state(&mut self, worker: &mut Self) {
        core::mem::swap(self, worker);
        worker.clear();
        worker.plan_invalidations = None;
    }

    pub(crate) fn ddl(&self) -> &[DdlUndo] {
        &self.ddl
    }

    pub(crate) fn plan_events(
        &self,
    ) -> impl Iterator<Item = super::plan_invalidations::PlanInvalidationEvent> + '_ {
        self.ddl_plan_events
            .iter()
            .copied()
            .chain(self.truncates.iter().flat_map(|event| {
                event
                    .targets
                    .iter()
                    .map(move |target| event.plan_event(target.created_at))
            }))
            .chain(self.statistics_undo.iter().filter_map(|undo| match undo {
                StatisticsUndo::Table { event, .. } => *event,
                StatisticsUndo::Extended(_) => None,
            }))
    }

    pub(crate) fn ddl_capacity(&self) -> usize {
        self.ddl.capacity()
    }

    pub(crate) fn ddl_origins(&self) -> &[u32] {
        &self.ddl_origins
    }

    pub(crate) fn enter_ddl_origin(&mut self) -> u32 {
        let prior = self.ddl_origin;
        self.next_ddl_origin = self
            .next_ddl_origin
            .checked_add(1)
            .expect("bounded statement nesting cannot exhaust DDL origins");
        self.ddl_origin = self.next_ddl_origin;
        prior
    }

    pub(crate) fn leave_ddl_origin(&mut self, prior: u32) {
        self.ddl_origin = prior;
    }

    pub(crate) fn ddl_origin(&self) -> u32 {
        self.ddl_origin
    }

    pub fn clear(&mut self) {
        self.pending_write_completion = None;
        self.pending_procedure = None;
        self.retained_write = None;
        self.awaited_parent_read = None;
        self.procedure_restart = false;
        self.write_completion_boundary = None;
        self.with_sub_statement = None;
        self.concurrent_index = None;
        self.immediate_index_utility = None;
        if let Some(owner) = &self.plan_invalidations {
            for event in self.plan_events() {
                owner.apply(event);
            }
        }
        self.staged_commit = None;
        self.commit_admission = None;
        self.commit_preparation = None;
        self.catalog_history = None;
        self.mode = TxnMode::Idle;
        self.command_id = 0;
        self.command_counter = 0;
        self.failed = false;
        self.isolation = TransactionIsolation::ReadCommitted;
        self.read_only = false;
        self.deferrable = false;
        self.sources = TransactionSources::default();
        self.replication_apply = false;
        self.exclusive_work = false;
        self.extension_script = false;
        self.snapshot_lsn = None;
        self.snapshot_taken = false;
        self.transaction_start = None;
        self.suspended_statement = None;
        self.cache_capacity_wait = None;
        self.checkpoint_request = None;
        self.touched.clear();
        self.truncates.clear();
        self.truncate_wal_tables.clear();
        self.ddl.clear();
        self.ddl_origins.clear();
        self.ddl_plan_events.clear();
        self.ddl_origin = 0;
        self.next_ddl_origin = 0;
        self.concurrent_partition_detach_pending = false;
        self.statistics_undo.clear();
        self.savepoints.clear();
        // Commit flushes these before clearing; rollback drops them here.
        self.pending_notifies.clear();
        self.notify_payloads.clear();
        self.pending_listen_ops.clear();
        self.subscription_advances.clear();
        self.constraint_modes.clear();
        self.constraint_renames.clear();
        self.trigger_events.clear();
        self.pending_row_events.clear();
        self.command_event_starts = [(0, 0); COMMAND_EVENT_STARTS];
        self.after_event_owner = None;
        self.statement_table_count = 0;
        self.last_transition_row = None;
        for descriptor in self.large_object_descriptors.iter_mut() {
            descriptor.active = false;
        }
    }
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;

    #[test]
    fn referential_writes_share_their_owner_statement_trigger_state() {
        let mut budget = Budget::new(TxnState::budget_bytes(8) + 4096);
        let mut txn = TxnState::new(&mut budget, 8).unwrap();
        txn.test_set_command_id(5);
        let target = crate::storage::TriggerTarget::Table(3);
        let delete = crate::sql::ast::TriggerEvents::DELETE;
        // The outer statement fires its BEFORE STATEMENT trigger once.
        assert!(txn.claim_before_statement(3, delete).unwrap());
        assert!(!txn.claim_before_statement(3, delete).unwrap());
        let start = txn.begin_after_statement_triggers(target, delete).unwrap();
        txn.queue_after_statement_trigger(1, target, delete, ColumnSet::EMPTY)
            .unwrap();
        txn.finish_after_statement_triggers(target, delete, start)
            .unwrap();
        // A referential action's write one level down belongs to it.
        let owner = AfterEventOwner {
            depth: 1,
            owner_depth: 0,
            owner_command: 5,
            latest_snapshot: true,
        };
        assert_eq!(txn.replace_after_event_owner(Some(owner)), None);
        txn.trigger_depth = 1;
        txn.command_id = 6;
        assert!(txn.defers_after_events());
        assert_eq!(txn.after_event_owner(), (0, 5));
        assert!(!txn.claim_before_statement(3, delete).unwrap());
        assert!(txn.claim_before_statement(4, delete).unwrap());
        // Its change of the same table replaces the queued trigger.
        let start = txn.begin_after_statement_triggers(target, delete).unwrap();
        assert!(txn.trigger_events.is_fired(0).unwrap());
        txn.queue_after_statement_trigger(1, target, delete, ColumnSet::EMPTY)
            .unwrap();
        txn.finish_after_statement_triggers(target, delete, start)
            .unwrap();
        txn.queue_transition_row(3, delete, Some(b"row"), None)
            .unwrap();
        assert!(txn.has_queued_transition_rows(start));
        assert!(!txn.has_queued_transition_rows(txn.trigger_events_end()));
        let (queued, next, fired) = txn.trigger_event(start).unwrap();
        assert!(!fired);
        assert!(matches!(
            queued.kind,
            DeferredTriggerKind::AfterStatement {
                trigger_slot: 1,
                target: crate::storage::TriggerTarget::Table(3),
                trigger_depth: 0,
                command: 5,
            }
        ));
        assert!(txn.trigger_event(next).unwrap().2);
        txn.replace_after_event_owner(None);
        txn.trigger_depth = 0;
        txn.command_id = 5;
        // The next statement at the same depth starts afresh.
        txn.command_id = 7;
        assert!(txn.claim_before_statement(3, delete).unwrap());
        assert_eq!(txn.statement_table_count, 1);
    }

    #[test]
    fn statement_retry_restores_large_object_positions_and_descriptor_lifetimes() {
        let mut budget = Budget::new(TxnState::budget_bytes(8) + 4096);
        let mut txn = TxnState::new(&mut budget, 8).unwrap();
        let arena = crate::mem::arena::Arena::new(&mut budget, "descriptor retry", 4096).unwrap();
        let mode = LargeObjectDescriptorMode {
            readable: true,
            writable: true,
        };
        let oid = crate::storage::LargeObjectOid::parse(42).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let empty = txn.statement_large_object_descriptors(&arena).unwrap();
            assert!(empty.is_empty());
            let first = txn.open_large_object_descriptor(oid, mode).unwrap();
            txn.large_object_descriptor_mut(first).unwrap().position = 19;
            let saved = txn.statement_large_object_descriptors(&arena).unwrap();
            for _ in 0..3 {
                txn.large_object_descriptor_mut(first).unwrap().position += 11;
                txn.close_large_object_descriptor(first).unwrap();
                let reused = txn
                    .open_large_object_descriptor(
                        crate::storage::LargeObjectOid::parse(43).unwrap(),
                        mode,
                    )
                    .unwrap();
                assert_eq!(reused, first);
                txn.open_large_object_descriptor(oid, mode).unwrap();
                txn.restore_statement_large_object_descriptors(saved);
                assert_eq!(txn.large_object_descriptor(first).unwrap().position, 19);
                assert_eq!(txn.large_object_descriptor(first).unwrap().oid, oid);
                assert!(txn.large_object_descriptor(first + 1).is_err());
            }
            txn.restore_statement_large_object_descriptors(empty);
            assert!(txn.large_object_descriptor(first).is_err());
        });
    }

    #[test]
    fn configured_transaction_budgets_saturate_and_valid_reservations_are_exact() {
        for field in 0..8 {
            let mut config = crate::config::Config::default_dev();
            match field {
                0 => config.txn_rows = usize::MAX,
                1 => config.max_ddl_per_transaction = usize::MAX,
                2 => config.max_tables = usize::MAX,
                3 => config.max_analyze_per_transaction = usize::MAX,
                4 => config.max_savepoints_per_transaction = usize::MAX,
                5 => config.max_deferred_constraints_per_transaction = usize::MAX,
                6 => config.deferred_trigger_bytes = usize::MAX,
                7 => config.max_large_object_descriptors = usize::MAX,
                _ => unreachable!(),
            }
            assert_eq!(
                TxnState::budget_bytes_with_config(&config),
                usize::MAX,
                "configured field {field}"
            );
        }
        assert_eq!(TxnState::budget_bytes(usize::MAX), usize::MAX);
        let mut config = crate::config::Config::default_dev();
        config.txn_rows = 3;
        config.max_ddl_per_transaction = 2;
        config.max_tables = 2;
        config.max_analyze_per_transaction = 1;
        config.max_savepoints_per_transaction = 3;
        config.max_deferred_constraints_per_transaction = 2;
        config.deferred_trigger_bytes = 73;
        config.max_large_object_descriptors = 2;
        let bytes = TxnState::budget_bytes_with_config(&config);
        let mut budget = Budget::new(bytes);
        let _transaction = TxnState::new_with_config(&mut budget, &config).unwrap();
        assert_eq!(budget.remaining(), 0);
    }

    #[test]
    fn visible_row_heap_ownership_command_exhaustion_preserves_snapshot_boundary() {
        let mut budget = Budget::new(TxnState::budget_bytes(8));
        let mut txn = TxnState::new(&mut budget, 8).unwrap();
        txn.test_set_command_id(crate::storage::SNAPSHOT_ALL - 2);
        crate::mem::guard::forbid_alloc(|| {
            txn.begin_command().unwrap();
            assert_eq!(txn.command_id(), crate::storage::SNAPSHOT_ALL - 1);
            for _ in 0..2 {
                let error = txn.begin_command().unwrap_err();
                assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
                assert_eq!(txn.command_id(), crate::storage::SNAPSHOT_ALL - 1);
            }
            txn.clear();
            assert_eq!(txn.command_id(), 0);
            txn.begin_command().unwrap();
            assert_eq!(txn.command_id(), 1);
        });
    }
}

/// The foreign server or user mapping whose change invalidates cached
/// postgres_fdw connections, as its syscache invalidation does in PostgreSQL:
/// any update of its catalog row, including its owner and privileges.
pub(super) fn foreign_connection_target(
    undo: &DdlUndo,
) -> Option<crate::storage::ForeignConnectionTarget> {
    use crate::storage::ForeignConnectionTarget::{Mapping, Server};
    use crate::storage::foreign::ForeignObjectClass;
    match undo {
        DdlUndo::ForeignServerAltered { slot, .. } | DdlUndo::ForeignServerDropped(slot) => {
            Some(Server(*slot as u16))
        }
        DdlUndo::UserMappingAltered { slot, .. } | DdlUndo::UserMappingDropped(slot) => {
            Some(Mapping(*slot as u16))
        }
        DdlUndo::ForeignOwnerChanged {
            class: ForeignObjectClass::Server,
            slot,
            ..
        } => Some(Server(*slot as u16)),
        DdlUndo::ObjectOwnerChanged { object, .. }
            if object.class == crate::storage::AccessClass::ForeignServer =>
        {
            Some(Server(object.slot))
        }
        DdlUndo::ObjectAclChanged { prior, .. }
            if prior.object().class == crate::storage::AccessClass::ForeignServer =>
        {
            Some(Server(prior.object().slot))
        }
        _ => None,
    }
}
