//! The reactor: socket readiness, fixed connection slots, and the SQL CPU
//! workers that run connection steps.
//!
//! Eligible reads, uploads and commit waits retain their buffers while the
//! reactor runs other connections and bounded maintenance. Each SQL step
//! owns its connection until the worker posts a completion.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::io::reactor::Reactor;
use crate::mem::budget::{Budget, BudgetError};
use crate::mem::fixed_vec::FixedVec;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::pg::auth::{AuthMode, SCRAM_ITERATIONS, ScramServer};
use crate::pg::conn::{After, AuthContext, CancelRequest, Conn, PendingResponse};
use crate::sql::{CheckpointBeat, Engine, ExecutionIdentity, QueryWorkspaceId};

mod workers;

const LISTENER_TOKEN: u64 = u64::MAX;
const SHUTDOWN_TOKEN: u64 = u64::MAX - 1;
/// First reactor token for durable block-store in-flight GET sockets.
const BLOCK_IO_TOKEN: u64 = u64::MAX - 2;
/// First token reserved for outbound logical-subscription workers.  The
/// bounded subscription count is checked against this disjoint range at setup.
const SUBSCRIPTION_TOKEN_BASE: u64 = u64::MAX - 1_000_000;
const OPERATIONS_LISTENER_TOKEN: u64 = u64::MAX - 2_000_000;
const WRITER_PROBE_TOKEN: u64 = u64::MAX - 3_000_000;
const OPERATIONS_TOKEN_BASE: u64 = 1 << 63;
const OPERATIONS_REQUEST_BYTES: usize = 2048;
/// The `/metrics` body: fixed series plus three per SQL worker.
const METRICS_BODY_BYTES: usize = 12_000 + crate::config::MAX_SQL_WORKERS * 240;
const OPERATIONS_RESPONSE_BYTES: usize = METRICS_BODY_BYTES + 4 * 1024;
const COMMIT_BATCH_WINDOW: Duration = Duration::from_millis(2);

/// A deadline prevents incoming traffic from bypassing maintenance backoff.
#[derive(Default)]
struct CheckpointSchedule {
    retry_at: Option<Instant>,
}

impl CheckpointSchedule {
    fn due(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|deadline| now >= deadline)
    }

    fn should_run(&self, requested: bool, now: Instant) -> bool {
        (requested || self.retry_at.is_some()) && self.due(now)
    }

    fn timeout(&self, requested: bool, can_progress: bool, now: Instant) -> Option<Duration> {
        ((requested || self.retry_at.is_some()) && can_progress).then(|| {
            self.retry_at.map_or(Duration::ZERO, |deadline| {
                deadline.saturating_duration_since(now)
            })
        })
    }

    fn observe(&mut self, beat: CheckpointBeat, now: Instant, durability_ready: &mut bool) {
        match beat {
            CheckpointBeat::WaitingForOwner
            | CheckpointBeat::LocalFailure
            | CheckpointBeat::StorageFailure
            | CheckpointBeat::DurableWithLocalFailure => {
                self.retry_at = Some(now + Duration::from_secs(1));
            }
            CheckpointBeat::Idle | CheckpointBeat::Advanced | CheckpointBeat::Durable => {
                self.retry_at = None;
            }
            CheckpointBeat::WaitingForReads => {}
        }
        match beat {
            CheckpointBeat::Durable | CheckpointBeat::DurableWithLocalFailure => {
                *durability_ready = true;
            }
            CheckpointBeat::StorageFailure => *durability_ready = false,
            _ => {}
        }
    }
}

/// Set by the signal handler; the loop drains and exits when it sees this.
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static RELOAD_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Write end of the self-pipe, written by the signal handler to wake the
/// reactor. -1 until installed.
static SHUTDOWN_PIPE_WRITE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// The self-pipe signal handlers write to. It is created once per process and
/// never closed, so a handler can never write to a number another owner has
/// reused, and each server reuses it instead of leaking a new pipe. Both ends
/// are nonblocking: a full pipe already wakes the reactor, so a handler never
/// blocks on it.
struct SignalPipe {
    read: OwnedFd,
    write: OwnedFd,
}

static SIGNAL_PIPE: std::sync::OnceLock<SignalPipe> = std::sync::OnceLock::new();

fn signal_pipe() -> std::io::Result<&'static SignalPipe> {
    if let Some(pipe) = SIGNAL_PIPE.get() {
        return Ok(pipe);
    }
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let pipe = unsafe {
        SignalPipe {
            read: OwnedFd::from_raw_fd(fds[0]),
            write: OwnedFd::from_raw_fd(fds[1]),
        }
    };
    for fd in [fds[0], fds[1]] {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0
                || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0
                || libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    // Servers start one at a time (`ServerClaim`), so this pipe is the one.
    Ok(SIGNAL_PIPE.get_or_init(|| pipe))
}

fn wake_reactor(fd: std::os::fd::RawFd) {
    let byte = [0u8];
    loop {
        if unsafe { libc::write(fd, byte.as_ptr().cast(), 1) } >= 0 {
            return;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            // A full pipe already has a wakeup pending.
            return;
        }
    }
}

/// Discards wake-up bytes. Flags and completion queues carry the requests.
fn drain_signal_pipe(read: BorrowedFd<'_>) {
    let mut buffer = [0u8; 64];
    loop {
        let n = unsafe { libc::read(read.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
        if n == 0
            || (n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted)
        {
            break;
        }
    }
}

/// Signals and the self-pipe above are process-wide, so a process runs one
/// server at a time: a second `Server::new` fails rather than take them over.
static SERVER_CLAIMED: AtomicBool = AtomicBool::new(false);

struct ServerClaim;

impl ServerClaim {
    fn take() -> Result<Self, ServerSetupError> {
        if SERVER_CLAIMED.swap(true, Ordering::SeqCst) {
            return Err(ServerSetupError::AlreadyRunning);
        }
        Ok(Self)
    }
}

impl Drop for ServerClaim {
    fn drop(&mut self) {
        SERVER_CLAIMED.store(false, Ordering::SeqCst);
    }
}

extern "C" fn on_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SHUTDOWN_PIPE_WRITE.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = [1u8];
        // Async-signal-safe: a single write of one byte.
        unsafe {
            libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
}

extern "C" fn on_reload_signal(_sig: libc::c_int) {
    RELOAD_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SHUTDOWN_PIPE_WRITE.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = [2u8];
        unsafe {
            libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
}

pub struct Server {
    reactor: Reactor,
    listener: TcpListener,
    slots: FixedVec<Slot>,
    free: FixedVec<u32>,
    query_workspaces: QueryWorkspaceLeases,
    workers: workers::SqlWorkers<QueryDispatch>,
    running_dispatches: usize,
    io_generation: u64,
    reactor_exclusive: bool,
    stopping: bool,
    reactor_workspace_id: QueryWorkspaceId,
    /// Whether the reactor engine holds a borrowed query workspace
    /// ([`Server::with_reactor_workspace`]).
    reactor_workspace: bool,
    engine: Engine,
    /// Random key sent in BackendKeyData (16 bytes; protocol 3.0 gets the
    /// first 4). A matching CancelRequest interrupts a parked statement.
    cancel_key: [u8; 16],
    next_conn_id: i32,
    /// Pre-rendered "too many connections" ErrorResponse for refusals.
    refusal: ([u8; 128], usize),
    /// Read end of the shutdown self-pipe.
    shutdown_read: BorrowedFd<'static>,
    /// Fixed durable-block GET slots and background request slots. Each
    /// request's socket carries its own registration (`io::Watched`), so the
    /// reactor never holds a number its owner may already have closed.
    block_read_slots: usize,
    background_io_slots: usize,
    /// Whether the last reconciliation watched a block read.
    block_reads_watched: bool,
    read_capacity_generation: u64,
    subscriptions: FixedVec<SubscriptionWorker>,
    operations_listener: Option<TcpListener>,
    operations_slots: FixedVec<OperationsSlot>,
    operations_free: FixedVec<u32>,
    operations_metrics: OperationsMetrics,
    capacity_limits: CapacityLimits,
    memory_reserved_bytes: usize,
    durability_ready: bool,
    ownership_ready: bool,
    credentials_ready: bool,
    credential_reload_pending: bool,
    /// A reload arrived while a credential reload was in progress; it
    /// rereads the credential file once that one settles.
    credential_reload_queued: bool,
    credentials_file: crate::util::StackStr<{ crate::object_store::CREDENTIAL_FILE_BYTES }>,
    /// The configuration file a reload rereads for `sql_workers`.
    config_file: crate::util::StackStr<{ crate::config::CONFIG_PATH_BYTES }>,
    /// Last, so it is dropped after every field that uses the signals.
    _claim: ServerClaim,
}

struct Slot {
    /// Moved into a worker dispatch, then returned in its completion.
    conn: Option<Box<Conn>>,
    generation: u32,
    pid: i32,
    database: Option<u16>,
    database_oid: Option<crate::storage::DatabaseOid>,
    io_generation: u64,
    want_read: bool,
    want_write: bool,
    pending_response: Option<PendingQueryResponse>,
    detached_commit: bool,
    reload_settings: bool,
    terminate: bool,
    close_requested: bool,
    interrupted: Arc<AtomicBool>,
    notifications: crate::mem::buffer::FixedBuf,
}

impl Slot {
    fn conn(&self) -> &Conn {
        self.conn.as_deref().expect("reactor owns the connection")
    }

    fn conn_mut(&mut self) -> &mut Conn {
        self.conn
            .as_deref_mut()
            .expect("reactor owns the connection")
    }

    fn running(&self) -> bool {
        self.conn.is_none()
    }

    fn transport_open(&self) -> bool {
        self.conn.as_ref().is_some_and(|conn| conn.is_open())
    }
}

struct QueryDispatchCompletion {
    dispatch: QueryDispatch,
    identity: ExecutionIdentity,
    required_lsn: Option<u64>,
    response: Option<PendingResponse>,
    cancel_request: Option<CancelRequest>,
}

struct QueryDispatch {
    owner: usize,
    generation: u32,
    workspace: QueryWorkspaceId,
    kind: QueryDispatchKind,
    conn: ConnectionDispatchOwner,
    interrupted: Arc<AtomicBool>,
}

struct ConnectionDispatchOwner(Box<Conn>);

// SAFETY: the box and all retained cursors and arenas have one owner. A
// dispatch takes the box from the reactor slot and returns it only after
// leaving the connection's thread-local scopes and releasing its workspace.
// The retained cursor arenas' Rc copies stay inside that connection.
unsafe impl Send for ConnectionDispatchOwner {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueryDispatchKind {
    Readable,
    Retry { retry_io_waiters: bool },
}

struct WorkerServices {
    cancel_key: [u8; 16],
    auth: AuthContext,
    tls_config: Option<Arc<rustls::ServerConfig>>,
}

struct WorkerContext {
    services: Arc<WorkerServices>,
    engine: Engine,
}

// SAFETY: each engine handle is created with no workspace and handed to one
// worker before use. EngineShared's publisher, storage and workspace pool
// use the same synchronization as worker-owned handles in normal steps.
unsafe impl Send for WorkerContext {}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
static TEST_HELD_DISPATCH: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

impl workers::Task for QueryDispatch {
    type Context = WorkerContext;
    type Completion = QueryDispatchCompletion;

    fn exclusive(&self) -> bool {
        self.conn.0.needs_exclusive_step()
    }

    fn run(mut self, context: &mut WorkerContext) -> QueryDispatchCompletion {
        let WorkerContext { services, engine } = context;
        let conn = &mut self.conn.0;
        let exclusive = !crate::sql::step_gate::in_shared_step();
        if exclusive {
            conn.note_exclusive_step();
        }
        conn.enter_thread();
        engine.select_query_workspace(self.workspace);
        engine.resume_carry(core::mem::take(&mut conn.engine_carry));
        engine.bind_query_connection(conn.id());
        crate::wal::begin_thread_commits();
        crate::sql::lock::begin_step(engine.lock_generation());
        #[cfg(all(test, not(feature = "sql-fixture-suite")))]
        if TEST_HELD_DISPATCH
            .compare_exchange(conn.id(), -conn.id(), Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            while TEST_HELD_DISPATCH.load(Ordering::Acquire) == -conn.id()
                && !self.interrupted.load(Ordering::Acquire)
            {
                std::thread::park_timeout(Duration::from_millis(1));
            }
        }
        let response = crate::sql::query::with_cancel_flag(&self.interrupted, || match self.kind {
            QueryDispatchKind::Readable => Some(conn.on_readable(
                engine,
                &services.cancel_key,
                &services.auth,
                services.tls_config.as_ref(),
            )),
            QueryDispatchKind::Retry { retry_io_waiters } => {
                conn.retry_parked(engine, &services.cancel_key, retry_io_waiters)
            }
        });
        let required_lsn = crate::wal::thread_commit_lsn().or_else(|| {
            conn.txn
                .staged_commit()
                .filter(|staged| staged.barrier == crate::sql::txn::CommitBarrier::Journal)
                .map(|staged| staged.lsn)
        });
        let cancel_request = conn.take_cancel_request();
        let identity = engine.execution_identity();
        if exclusive {
            conn.note_exclusive_step();
        }
        crate::sql::lock::end_step();
        conn.leave_thread();
        conn.engine_carry = engine.finish_step();
        QueryDispatchCompletion {
            dispatch: self,
            identity,
            required_lsn,
            response,
            cancel_request,
        }
    }
}

/// A response waiting at the shared publication barrier after its statement
/// workspace has been released.
struct PendingQueryResponse {
    required_lsn: Option<u64>,
    response: PendingResponse,
    identity: ExecutionIdentity,
}

/// Exclusive ownership of the engine's startup-reserved query workspaces.
/// The waiting roster is bounded by the connection-slot count and preserves
/// arrival order while dispatches run independently of reactor turns.
struct QueryWorkspaceLeases {
    owners: FixedVec<Option<usize>>,
    waiters: FixedVec<usize>,
    next: usize,
}

impl QueryWorkspaceLeases {
    fn new(
        budget: &mut Budget,
        workspace_count: usize,
        connection_count: usize,
    ) -> Result<Self, BudgetError> {
        let mut owners = FixedVec::new(budget, "query_workspace_owners", workspace_count)?;
        for _ in 0..workspace_count {
            owners.push(None).expect("sized to query_workspace_slots");
        }
        Ok(Self {
            owners,
            waiters: FixedVec::new(budget, "query_workspace_waiters", connection_count)?,
            next: 0,
        })
    }

    const fn budget_bytes(workspace_count: usize, connection_count: usize) -> usize {
        workspace_count
            .saturating_mul(core::mem::size_of::<Option<usize>>())
            .saturating_add(connection_count.saturating_mul(core::mem::size_of::<usize>()))
    }

    fn acquire(&mut self, owner: usize) -> Option<QueryWorkspaceId> {
        if let Some(workspace) = self.try_acquire(owner) {
            return Some(workspace);
        }
        if !self.waiters.contains(&owner) {
            self.waiters
                .push(owner)
                .expect("one waiter per fixed connection slot");
        }
        None
    }

    fn try_acquire(&mut self, owner: usize) -> Option<QueryWorkspaceId> {
        if let Some(index) = self
            .owners
            .iter()
            .position(|candidate| *candidate == Some(owner))
        {
            return Some(QueryWorkspaceId::from_index(index));
        }
        for offset in 0..self.owners.len() {
            let index = (self.next + offset) % self.owners.len();
            if self.owners[index].is_none() {
                self.owners[index] = Some(owner);
                self.next = (index + 1) % self.owners.len();
                if let Some(waiter) = self.waiters.iter().position(|waiter| *waiter == owner) {
                    self.remove_waiter(waiter);
                }
                return Some(QueryWorkspaceId::from_index(index));
            }
        }
        None
    }

    /// Releases `owner` and hands the same workspace to the oldest waiter.
    fn release(&mut self, owner: usize) -> Option<(usize, QueryWorkspaceId)> {
        let workspace = self
            .owners
            .iter()
            .position(|candidate| *candidate == Some(owner))?;
        self.owners[workspace] = None;
        if self.waiters.is_empty() {
            return None;
        }
        let next_owner = self.waiters[0];
        self.remove_waiter(0);
        self.owners[workspace] = Some(next_owner);
        Some((next_owner, QueryWorkspaceId::from_index(workspace)))
    }

    fn release_workspace(
        &mut self,
        owner: usize,
        workspace: QueryWorkspaceId,
    ) -> Option<(usize, QueryWorkspaceId)> {
        assert_eq!(
            self.owners[workspace.index()],
            Some(owner),
            "query completion must release its exact workspace lease"
        );
        self.release(owner)
    }

    fn cancel(&mut self, owner: usize) -> Option<(usize, QueryWorkspaceId)> {
        if let Some(waiter) = self.waiters.iter().position(|waiter| *waiter == owner) {
            self.remove_waiter(waiter);
        }
        self.release(owner)
    }

    fn remove_waiter(&mut self, index: usize) {
        for position in index + 1..self.waiters.len() {
            self.waiters[position - 1] = self.waiters[position];
        }
        self.waiters.pop();
    }

    fn used(&self) -> usize {
        self.owners.iter().filter(|owner| owner.is_some()).count()
    }

    fn waiting_for(&self, owner: usize) -> bool {
        self.waiters.contains(&owner)
    }

    fn waiting(&self) -> usize {
        self.waiters.len()
    }
}

struct OperationsSlot {
    stream: Option<TcpStream>,
    request: crate::mem::buffer::FixedBuf,
    response: crate::mem::buffer::FixedBuf,
    writer_probe: Option<OperationsProbe>,
}

#[derive(Clone, Copy)]
struct OperationsProbe {
    endpoint: OperationsEndpoint,
    ticket: Option<crate::checkpoint::WriterProbeTicket>,
}

#[derive(Default)]
struct OperationsMetrics {
    postgres_accepted: u64,
    postgres_refused: u64,
    postgres_closed: u64,
    http_requests: u64,
    http_errors: u64,
    credential_reload_successes: u64,
    credential_reload_failures: u64,
    sql_workers_reload_successes: u64,
    sql_workers_reload_failures: u64,
}

#[derive(Clone, Copy)]
struct CapacityLimits {
    postgres_connections: usize,
    query_workspace_slots: usize,
    operations_connections: usize,
    block_cache_bytes: usize,
    disk_cache_bytes: usize,
    temporary_spill_bytes: usize,
    tables: usize,
    indexes: usize,
    databases: usize,
    schemas: usize,
    roles: usize,
    prepared_transactions: usize,
    replication_slots: usize,
    subscriptions: usize,
    foreign_sessions: usize,
    object_store: bool,
    credential_rotation: bool,
    tls_budget_bytes: usize,
}

struct SubscriptionWorker {
    client: crate::pg::replication_client::ReplicationClient,
    sql: crate::pg::replication_client::ReplicationClient,
    apply: crate::pg::subscription_apply::SubscriptionApply,
    bootstrap: SubscriptionBootstrapWork,
    name: Option<crate::storage::SqlName>,
    definition: Option<SubscriptionBinding>,
    /// Whether `client`'s socket is registered on the reactor. The worker
    /// deregisters it before the client closes it.
    registered: bool,
    want_write: bool,
    retry_at: Option<std::time::Instant>,
    /// Whether `sql`'s socket is registered on the reactor.
    sql_registered: bool,
    sql_want_write: bool,
    ready: [u8; 2],
    /// The client runs DROP SUBSCRIPTION's publisher slot drop.
    slot_drop: bool,
    /// The worker of this free slot runs a CREATE SUBSCRIPTION step.
    connect: Option<SubscriptionConnectWork>,
    detached_commit: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubscriptionConnectStage {
    Connecting,
    CheckingPublications,
    ListingTables,
    CreatingSlot,
}

/// One CREATE SUBSCRIPTION step a free slot's worker runs: its SQL client
/// checks the publications and lists their tables, its replication client
/// creates the slot.
#[derive(Clone, Copy)]
struct SubscriptionConnectWork {
    stage: SubscriptionConnectStage,
    request: crate::storage::SubscriptionConnectRequest,
    /// The requested publications, by position, the publisher has.
    found: u64,
}

const SUBSCRIPTION_FILTER_BYTES: usize = 4096;
const SUBSCRIPTION_QUERY_BYTES: usize = 8192;

#[derive(Clone, Copy)]
struct SubscriptionBootstrapTable {
    schema: crate::storage::SqlName,
    name: crate::storage::SqlName,
    columns: [crate::storage::SqlName; crate::storage::MAX_COLUMNS],
    column_count: usize,
    filter: crate::util::StackStr<SUBSCRIPTION_FILTER_BYTES>,
    filter_all: bool,
    copy: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubscriptionBootstrapStage {
    Idle,
    AwaitingSnapshot,
    ConnectingSql,
    Discovering,
    Copying,
    DroppingSyncSlot,
}

struct SubscriptionBootstrapWork {
    stage: SubscriptionBootstrapStage,
    snapshot: Option<crate::pg::replication_client::SlotSnapshot>,
    tables: FixedVec<SubscriptionBootstrapTable>,
    table: usize,
    copy_setup: Option<crate::sql::exec::CopySetup>,
    line: crate::mem::buffer::FixedBuf,
    binary_header_pending: bool,
    binary_end_seen: bool,
    /// Input rows of the table copy so far, for COPY error context.
    copied_rows: u64,
}

fn subscription_name_array(
    input: &[u8],
) -> Result<
    (
        [crate::storage::SqlName; crate::storage::MAX_COLUMNS],
        usize,
    ),
    (),
> {
    let input = core::str::from_utf8(input).map_err(|_| ())?;
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'{') || bytes.last() != Some(&b'}') {
        return Err(());
    }
    let mut names = [crate::storage::SqlName::EMPTY; crate::storage::MAX_COLUMNS];
    let mut count = 0;
    let mut at = 1;
    while at + 1 < bytes.len() {
        if count == names.len() {
            return Err(());
        }
        let mut value = crate::util::StackStr::<63>::new();
        let quoted = bytes[at] == b'"';
        if quoted {
            at += 1;
        }
        loop {
            let byte = *bytes.get(at).ok_or(())?;
            if quoted && byte == b'"' {
                at += 1;
                break;
            }
            if !quoted && matches!(byte, b',' | b'}') {
                break;
            }
            if byte == b'\\' {
                at += 1;
                let escaped = *bytes.get(at).ok_or(())?;
                use core::fmt::Write as _;
                write!(value, "{}", escaped as char).map_err(|_| ())?;
                at += 1;
                continue;
            }
            if byte == b'}' {
                return Err(());
            }
            let rest = core::str::from_utf8(&bytes[at..]).map_err(|_| ())?;
            let character = rest.chars().next().ok_or(())?;
            use core::fmt::Write as _;
            write!(value, "{character}").map_err(|_| ())?;
            at += character.len_utf8();
        }
        if value.is_truncated()
            || value.as_str().is_empty()
            || (!quoted && value.as_str() == "NULL")
        {
            return Err(());
        }
        let value = crate::storage::SqlName::parse(value.as_str()).map_err(|_| ())?;
        if names[..count].contains(&value) {
            return Err(());
        }
        names[count] = value;
        count += 1;
        match bytes.get(at) {
            Some(b',') => at += 1,
            Some(b'}') if at + 1 == bytes.len() => break,
            _ => return Err(()),
        }
    }
    if count == 0 {
        return Err(());
    }
    Ok((names, count))
}

fn append_sql_literal<const N: usize>(out: &mut crate::util::StackStr<N>, value: &str) {
    use core::fmt::Write as _;
    let _ = write!(out, "'");
    for character in value.chars() {
        if character == '\'' {
            let _ = write!(out, "''");
        } else {
            let _ = write!(out, "{character}");
        }
    }
    let _ = write!(out, "'");
}

fn append_sql_identifier<const N: usize>(out: &mut crate::util::StackStr<N>, value: &str) {
    use core::fmt::Write as _;
    let _ = write!(out, "\"");
    for character in value.chars() {
        if character == '"' {
            let _ = write!(out, "\"\"");
        } else {
            let _ = write!(out, "{character}");
        }
    }
    let _ = write!(out, "\"");
}

fn subscription_discovery_query(
    snapshot: crate::pg::replication_client::SlotSnapshot,
    publications: &[crate::storage::SqlName],
) -> Result<crate::util::StackStr<SUBSCRIPTION_QUERY_BYTES>, ()> {
    use core::fmt::Write as _;
    let mut query = crate::util::StackStr::new();
    let _ = write!(
        query,
        "BEGIN ISOLATION LEVEL REPEATABLE READ; SET TRANSACTION SNAPSHOT "
    );
    append_sql_literal(&mut query, snapshot.name.as_str());
    let _ = write!(
        query,
        "; SELECT pubname::text, schemaname::text, tablename::text, attnames::text, rowfilter FROM pg_catalog.pg_publication_tables WHERE pubname IN ("
    );
    for (index, publication) in publications.iter().enumerate() {
        if index != 0 {
            let _ = write!(query, ",");
        }
        append_sql_literal(&mut query, publication.as_str());
    }
    let _ = write!(query, ") ORDER BY schemaname, tablename, pubname");
    (!query.is_truncated()).then_some(query).ok_or(())
}

/// A query of CREATE SUBSCRIPTION naming its publications as literals.
fn subscription_connect_query(
    head: &str,
    publications: &[crate::storage::SqlName],
    tail: &str,
) -> Result<crate::util::StackStr<SUBSCRIPTION_QUERY_BYTES>, ()> {
    use core::fmt::Write as _;
    let mut query = crate::util::StackStr::new();
    let _ = query.write_str(head);
    for (index, publication) in publications.iter().enumerate() {
        if index != 0 {
            let _ = query.write_str(", ");
        }
        append_sql_literal(&mut query, publication.as_str());
    }
    let _ = query.write_str(tail);
    (!query.is_truncated()).then_some(query).ok_or(())
}

fn subscription_copy_query(
    table: SubscriptionBootstrapTable,
    binary: bool,
) -> Result<crate::util::StackStr<SUBSCRIPTION_QUERY_BYTES>, ()> {
    use core::fmt::Write as _;
    let mut query = crate::util::StackStr::new();
    let _ = write!(query, "COPY (SELECT ");
    for (index, column) in table.columns[..table.column_count].iter().enumerate() {
        if index != 0 {
            let _ = write!(query, ",");
        }
        append_sql_identifier(&mut query, column.as_str());
    }
    let _ = write!(query, " FROM ");
    append_sql_identifier(&mut query, table.schema.as_str());
    let _ = write!(query, ".");
    append_sql_identifier(&mut query, table.name.as_str());
    if !table.filter_all && !table.filter.as_str().is_empty() {
        let _ = write!(query, " WHERE {}", table.filter.as_str());
    }
    let _ = write!(query, ") TO STDOUT");
    if binary {
        let _ = write!(query, " (FORMAT binary)");
    }
    (!query.is_truncated()).then_some(query).ok_or(())
}

impl SubscriptionBootstrapWork {
    fn absorb_discovery_row(
        &mut self,
        row: crate::pg::replication_client::SqlDataRow<'_>,
    ) -> Result<(), crate::pg::replication_client::ClientError> {
        let [_, schema, table, columns, filter] = row.columns() else {
            return Err(crate::pg::replication_client::ClientError::PublisherError);
        };
        let parse_name = |value: &Option<&[u8]>| {
            core::str::from_utf8(
                value.ok_or(crate::pg::replication_client::ClientError::PublisherError)?,
            )
            .map_err(|_| crate::pg::replication_client::ClientError::PublisherError)
            .and_then(|value| {
                crate::storage::SqlName::parse(value)
                    .map_err(|_| crate::pg::replication_client::ClientError::PublisherError)
            })
        };
        let schema = parse_name(schema)?;
        let table = parse_name(table)?;
        let (columns, column_count) = subscription_name_array(
            columns.ok_or(crate::pg::replication_client::ClientError::PublisherError)?,
        )
        .map_err(|_| crate::pg::replication_client::ClientError::PublisherError)?;
        let existing = self
            .tables
            .iter()
            .position(|entry| entry.schema == schema && entry.name == table);
        let index = if let Some(index) = existing {
            let entry = self.tables[index];
            if entry.column_count != column_count
                || entry.columns[..entry.column_count] != columns[..column_count]
            {
                return Err(crate::pg::replication_client::ClientError::PublisherError);
            }
            index
        } else {
            let index = self.tables.len();
            self.tables
                .push(SubscriptionBootstrapTable {
                    schema,
                    name: table,
                    columns,
                    column_count,
                    filter: crate::util::StackStr::new(),
                    filter_all: false,
                    copy: true,
                })
                .map_err(|_| crate::pg::replication_client::ClientError::WireFull)?;
            index
        };
        let entry = &mut self.tables[index];
        match filter {
            None => {
                entry.filter_all = true;
                entry.filter = crate::util::StackStr::new();
            }
            Some(filter) if !entry.filter_all => {
                let filter = core::str::from_utf8(filter)
                    .map_err(|_| crate::pg::replication_client::ClientError::PublisherError)?;
                use core::fmt::Write as _;
                if !entry.filter.as_str().is_empty() {
                    write!(entry.filter, " OR ")
                        .map_err(|_| crate::pg::replication_client::ClientError::WireFull)?;
                }
                write!(entry.filter, "({filter})")
                    .map_err(|_| crate::pg::replication_client::ClientError::WireFull)?;
                if entry.filter.is_truncated() {
                    return Err(crate::pg::replication_client::ClientError::WireFull);
                }
            }
            Some(_) => {}
        }
        Ok(())
    }
}

/// Worker identity excludes the acknowledgement frontier: a successful apply
/// advances that frontier frequently, whereas only a committed stream
/// definition must reconnect the publisher session.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SubscriptionBinding {
    stream: crate::storage::SubscriptionStream,
    endpoint: crate::pg::replication_client::SubscriptionEndpoint,
    publications: [crate::storage::SqlName; crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS],
    publication_count: usize,
    slot: Option<crate::storage::SqlName>,
    manage_slot_behavior: bool,
    bootstrap_slot: Option<crate::storage::SqlName>,
    drop_bootstrap_slot: bool,
    bootstrap: crate::storage::SubscriptionBootstrap,
    enabled: bool,
    behavior: crate::storage::SubscriptionBehavior,
}

impl From<crate::sql::SubscriptionRuntime> for SubscriptionBinding {
    fn from(runtime: crate::sql::SubscriptionRuntime) -> Self {
        Self {
            stream: runtime.stream,
            endpoint: runtime.endpoint,
            publications: runtime.publications,
            publication_count: runtime.publication_count,
            slot: runtime.slot,
            manage_slot_behavior: runtime.manage_slot_behavior,
            bootstrap_slot: runtime.bootstrap_slot,
            drop_bootstrap_slot: runtime.drop_bootstrap_slot,
            bootstrap: runtime.bootstrap,
            enabled: runtime.enabled,
            behavior: runtime.behavior,
        }
    }
}

/// The I/O failure that ended [`Server::run`] and the reactor operation it
/// ended. Formatting it allocates nothing: the operating system's text for
/// the error is not rendered, only its kind and number.
pub struct RunError {
    pub operation: &'static str,
    pub error: std::io::Error,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: kind={:?} os_error={:?}",
            self.operation,
            self.error.kind(),
            self.error.raw_os_error()
        )
    }
}

impl std::fmt::Debug for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// Names the reactor operation an I/O result belongs to.
trait During<T> {
    fn during(self, operation: &'static str) -> Result<T, RunError>;
}

impl<T> During<T> for std::io::Result<T> {
    fn during(self, operation: &'static str) -> Result<T, RunError> {
        self.map_err(|error| RunError { operation, error })
    }
}

#[derive(Debug)]
pub enum ServerSetupError {
    Budget(BudgetError),
    Io(&'static str, std::io::Error),
    Engine(crate::sql::EngineSetupError),
    /// Another server in this process holds the signal handlers.
    AlreadyRunning,
}

impl std::fmt::Display for ServerSetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Budget(e) => write!(f, "{e}"),
            Self::Io(what, e) => write!(f, "{what}: {e}"),
            Self::Engine(e) => write!(f, "{e}"),
            Self::AlreadyRunning => f.write_str("another server is running in this process"),
        }
    }
}

impl From<crate::sql::EngineSetupError> for ServerSetupError {
    fn from(e: crate::sql::EngineSetupError) -> Self {
        Self::Engine(e)
    }
}

impl std::error::Error for ServerSetupError {}

impl From<BudgetError> for ServerSetupError {
    fn from(e: BudgetError) -> Self {
        Self::Budget(e)
    }
}

impl Server {
    fn block_read_slots(config: &Config) -> usize {
        if config.object_store_on {
            config.object_store_get_slots
        } else {
            0
        }
    }

    fn writer_probe_slots(config: &Config) -> usize {
        usize::from(config.object_store_on && !config.operations_listen_addr.is_empty())
    }

    fn background_io_slots(config: &Config) -> usize {
        if config.object_store_on {
            config
                .object_store_put_slots
                .saturating_add(config.object_store_block_put_slots)
                .saturating_add(crate::checkpoint::MANIFEST_UPLOAD_SLOTS)
                .saturating_add(2) // independent journal and file-cleanup requests
                .saturating_add(if config.object_store_credentials_file.is_empty() {
                    0
                } else {
                    crate::checkpoint::CREDENTIAL_UPLOAD_SLOTS
                })
        } else {
            0
        }
    }

    /// Bytes reserved directly by the server around the separately budgeted
    /// per-connection buffers and engine storage.
    pub fn budget_bytes(config: &Config) -> usize {
        let connections = config.max_connections as usize;
        let operations_connections = if config.operations_listen_addr.is_empty() {
            0
        } else {
            config.operations_max_connections
        };
        let block_reads = Self::block_read_slots(config);
        let background_io = Self::background_io_slots(config);
        let events = connections
            .saturating_add(2)
            .saturating_add(block_reads)
            .saturating_add(background_io)
            .saturating_add(config.max_subscriptions.saturating_mul(2))
            .saturating_add(usize::from(operations_connections != 0))
            .saturating_add(operations_connections)
            .saturating_add(Self::writer_probe_slots(config));
        [
            Reactor::budget_bytes(events),
            128,
            connections.saturating_mul(
                size_of::<Slot>()
                    .saturating_add(size_of::<u32>())
                    .saturating_add(size_of::<Conn>())
                    .saturating_add(size_of::<AtomicBool>())
                    .saturating_add(crate::pg::conn::HELD_NOTIFICATION_BYTES),
            ),
            QueryWorkspaceLeases::budget_bytes(config.query_workspace_slots, connections),
            workers::SqlWorkers::<QueryDispatch>::budget_bytes(
                config.max_sql_workers,
                config.query_workspace_slots,
            ),
            config
                .max_sql_workers
                .saturating_mul(size_of::<WorkerContext>()),
            operations_connections.saturating_mul(
                core::mem::size_of::<OperationsSlot>()
                    .saturating_add(core::mem::size_of::<u32>())
                    .saturating_add(OPERATIONS_REQUEST_BYTES)
                    .saturating_add(OPERATIONS_RESPONSE_BYTES),
            ),
            Self::extra_budget_bytes(config),
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }

    /// TLS-pool capacity for the complete fixed outbound subscription worker
    /// set.  The workers are allocated at startup even when their catalog
    /// entries are disabled, so enabling one cannot grow runtime memory.
    pub fn extra_tls_pool_bytes(config: &Config) -> usize {
        config
            .max_subscriptions
            .saturating_mul(2)
            .saturating_mul(crate::object_store::tls::CLIENT_SESSION_BYTES)
    }

    pub fn extra_budget_bytes(config: &Config) -> usize {
        let worker_bytes = crate::pg::replication_client::ReplicationClient::budget_bytes(
            crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS,
            config.subscription_receive_bytes,
            config.subscription_send_bytes,
        )
        .saturating_mul(2)
        .saturating_add(crate::pg::subscription_apply::SubscriptionApply::budget_bytes(config))
        .saturating_add(
            config
                .subscription_relation_capacity
                .saturating_mul(core::mem::size_of::<SubscriptionBootstrapTable>()),
        )
        .saturating_add(config.copy_line_bytes);
        config
            .max_subscriptions
            .saturating_mul(core::mem::size_of::<SubscriptionWorker>())
            .saturating_add(config.max_subscriptions.saturating_mul(worker_bytes))
    }

    pub fn new(config: &Config, budget: &mut Budget) -> Result<Self, ServerSetupError> {
        let claim = ServerClaim::take()?;
        let max_conns = config.max_connections as usize;
        let operations_connections = if config.operations_listen_addr.is_empty() {
            0
        } else {
            config.operations_max_connections
        };
        let listener = bind_listener(&config.listen_addr)
            .map_err(|e| ServerSetupError::Io("bind listen_addr", e))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| ServerSetupError::Io("set listener nonblocking", e))?;
        let operations_listener = if config.operations_listen_addr.is_empty() {
            None
        } else {
            let listener = bind_listener(&config.operations_listen_addr)
                .map_err(|e| ServerSetupError::Io("bind operations_listen_addr", e))?;
            listener
                .set_nonblocking(true)
                .map_err(|e| ServerSetupError::Io("set operations listener nonblocking", e))?;
            Some(listener)
        };

        let block_read_slots = Self::block_read_slots(config);
        let background_io_slots = Self::background_io_slots(config);
        if block_read_slots
            .saturating_add(background_io_slots)
            .saturating_add(config.max_subscriptions.saturating_mul(2))
            >= 999_998
        {
            return Err(ServerSetupError::Io(
                "object request slots",
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "object_store_get_slots, object_store_put_slots, object_store_block_put_slots, manifest, cleanup and credential clients and max_subscriptions exceed reactor token capacity",
                ),
            ));
        }
        let mut reactor = Reactor::new(
            budget,
            max_conns
                + 2
                + block_read_slots
                + background_io_slots
                + 2 * config.max_subscriptions
                + usize::from(operations_listener.is_some())
                + operations_connections
                + Self::writer_probe_slots(config),
        )
        .map_err(|e| match e {
            crate::io::reactor::ReactorSetupError::Budget(b) => ServerSetupError::Budget(b),
            crate::io::reactor::ReactorSetupError::Os(io) => {
                ServerSetupError::Io("create kqueue", io)
            }
        })?;
        reactor
            .register_read(listener.as_fd(), LISTENER_TOKEN)
            .map_err(|e| ServerSetupError::Io("register listener", e))?;
        if let Some(listener) = &operations_listener {
            reactor
                .register_read(listener.as_fd(), OPERATIONS_LISTENER_TOKEN)
                .map_err(|e| ServerSetupError::Io("register operations listener", e))?;
        }

        let mut slots = FixedVec::new(budget, "conn_slots", max_conns)?;
        let mut free = FixedVec::new(budget, "conn_free_list", max_conns)?;
        let query_workspaces =
            QueryWorkspaceLeases::new(budget, config.query_workspace_slots, max_conns)?;
        let mut engine = Engine::new(config, budget)?;
        engine.release_query_workspace();
        let mut subscriptions =
            FixedVec::new(budget, "subscription_workers", config.max_subscriptions)?;
        let mut operations_slots =
            FixedVec::new(budget, "operations_slots", operations_connections)?;
        let mut operations_free =
            FixedVec::new(budget, "operations_free_list", operations_connections)?;
        let subscription_tls =
            crate::object_store::tls::build_client_config(&config.subscription_tls_ca_file)
                .map_err(|error| {
                    ServerSetupError::Io("subscription TLS", std::io::Error::other(error))
                })?;
        budget.draw_array(
            max_conns,
            size_of::<Conn>() + size_of::<AtomicBool>(),
            "connection_dispatch_owners",
        )?;
        for i in (0..max_conns as u32).rev() {
            slots
                .push(Slot {
                    conn: Some(Box::new(Conn::new(config, budget)?)),
                    generation: 0,
                    pid: 0,
                    database: None,
                    database_oid: None,
                    io_generation: 0,
                    want_read: false,
                    want_write: false,
                    pending_response: None,
                    detached_commit: false,
                    reload_settings: false,
                    terminate: false,
                    close_requested: false,
                    interrupted: Arc::new(AtomicBool::new(false)),
                    notifications: crate::mem::buffer::FixedBuf::new(
                        budget,
                        "connection_notification_mailbox",
                        crate::pg::conn::HELD_NOTIFICATION_BYTES,
                    )?,
                })
                .expect("sized to max_conns");
            free.push(i).expect("sized to max_conns");
        }
        for _ in 0..config.max_subscriptions {
            subscriptions
                .push(SubscriptionWorker {
                    client: crate::pg::replication_client::ReplicationClient::new_unbound(
                        budget,
                        crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS,
                        config.subscription_receive_bytes,
                        config.subscription_send_bytes,
                        Some(&subscription_tls),
                    )
                    .map_err(|error| {
                        ServerSetupError::Io(
                            "allocate subscription worker",
                            std::io::Error::other(error),
                        )
                    })?,
                    apply: crate::pg::subscription_apply::SubscriptionApply::new(
                        budget,
                        crate::storage::SubscriptionStream::EMPTY,
                        config,
                        0,
                        crate::storage::SubscriptionBehavior::POSTGRESQL_18_DEFAULT,
                    )?,
                    sql: crate::pg::replication_client::ReplicationClient::new_unbound(
                        budget,
                        0,
                        config.subscription_receive_bytes,
                        config.subscription_send_bytes,
                        Some(&subscription_tls),
                    )
                    .map_err(|error| {
                        ServerSetupError::Io(
                            "allocate subscription SQL worker",
                            std::io::Error::other(error),
                        )
                    })?,
                    bootstrap: SubscriptionBootstrapWork {
                        stage: SubscriptionBootstrapStage::Idle,
                        snapshot: None,
                        tables: FixedVec::new(
                            budget,
                            "subscription_bootstrap_tables",
                            config.subscription_relation_capacity,
                        )?,
                        table: 0,
                        copy_setup: None,
                        line: crate::mem::buffer::FixedBuf::new(
                            budget,
                            "subscription_copy_line",
                            config.copy_line_bytes,
                        )?,
                        binary_header_pending: false,
                        binary_end_seen: false,
                        copied_rows: 0,
                    },
                    name: None,
                    definition: None,
                    registered: false,
                    want_write: false,
                    retry_at: None,
                    sql_registered: false,
                    sql_want_write: false,
                    ready: [0; 2],
                    slot_drop: false,
                    connect: None,
                    detached_commit: false,
                })
                .expect("sized to max_subscriptions");
        }
        for index in (0..operations_connections as u32).rev() {
            operations_slots
                .push(OperationsSlot {
                    stream: None,
                    request: crate::mem::buffer::FixedBuf::new(
                        budget,
                        "operations_request",
                        OPERATIONS_REQUEST_BYTES,
                    )?,
                    response: crate::mem::buffer::FixedBuf::new(
                        budget,
                        "operations_response",
                        OPERATIONS_RESPONSE_BYTES,
                    )?,
                    writer_probe: None,
                })
                .expect("sized to operations_max_connections");
            operations_free
                .push(index)
                .expect("sized to operations_max_connections");
        }

        let mut cancel_key = [0u8; 16];
        let rc = unsafe { libc::getentropy(cancel_key.as_mut_ptr().cast(), cancel_key.len()) };
        if rc != 0 {
            return Err(ServerSetupError::Io(
                "getentropy for cancel key",
                std::io::Error::last_os_error(),
            ));
        }

        let refusal = Self::render_refusal(budget)?;
        let config_file = crate::util::StackStr::from_str(&config.config_file);
        if config_file.is_truncated() {
            return Err(ServerSetupError::Io(
                "configuration file path",
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "the configuration file path exceeds 1024 bytes, which a reload reopens",
                ),
            ));
        }

        // Self-pipe for graceful shutdown, woken by the signal handler.
        let pipe = signal_pipe().map_err(|e| ServerSetupError::Io("shutdown pipe", e))?;
        drain_signal_pipe(pipe.read.as_fd());
        SHUTDOWN_PIPE_WRITE.store(pipe.write.as_raw_fd(), Ordering::SeqCst);
        reactor
            .register_read(pipe.read.as_fd(), SHUTDOWN_TOKEN)
            .map_err(|e| ServerSetupError::Io("register shutdown pipe", e))?;
        SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
        RELOAD_REQUESTED.store(false, Ordering::SeqCst);
        // Install handlers for SIGTERM, SIGINT, and credential reload.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
            sa.sa_sigaction = on_reload_signal as *const () as usize;
            libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut());
        }

        let mode = match config.auth.as_str() {
            "trust" => AuthMode::Trust,
            "password" => AuthMode::Password,
            "md5" => AuthMode::Md5,
            "scram-sha-256" => AuthMode::ScramSha256,
            other => {
                return Err(ServerSetupError::Io(
                    "auth",
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("unknown auth mode '{other}'"),
                    ),
                ));
            }
        };
        if mode != AuthMode::Trust && config.password.is_empty() {
            return Err(ServerSetupError::Io(
                "auth",
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "auth requires a password in the config",
                ),
            ));
        }
        let scram = if mode == AuthMode::ScramSha256 {
            let mut salt = [0u8; 16];
            let rc = unsafe { libc::getentropy(salt.as_mut_ptr().cast(), salt.len()) };
            if rc != 0 {
                return Err(ServerSetupError::Io(
                    "getentropy for scram salt",
                    std::io::Error::last_os_error(),
                ));
            }
            Some(ScramServer::derive(
                &config.password,
                salt,
                SCRAM_ITERATIONS,
            ))
        } else {
            None
        };
        let auth = AuthContext {
            mode,
            password: config.password.clone(),
            scram,
        };

        // Built here, before the allocator freezes, so its startup allocations
        // are free; runtime session work is charged to the TLS pool.
        let tls_config = if config.tls_on {
            Some(
                crate::pg::tls::build_server_config(&config.tls_cert_file, &config.tls_key_file)
                    .map_err(|e| ServerSetupError::Io("tls", std::io::Error::other(e)))?,
            )
        } else {
            None
        };

        if let Some(spill) = engine.trigger_event_spill() {
            for slot in slots.iter_mut() {
                slot.conn_mut().attach_trigger_event_spill(spill.clone());
            }
            for worker in subscriptions.iter_mut() {
                worker.apply.attach_trigger_event_spill(spill.clone());
            }
        }
        budget.draw_array(
            config.max_sql_workers,
            size_of::<WorkerContext>(),
            "sql_worker_contexts",
        )?;
        let services = Arc::new(WorkerServices {
            cancel_key,
            auth,
            tls_config,
        });
        let workers = workers::SqlWorkers::start(
            budget,
            config.max_sql_workers,
            config.sql_workers,
            config.query_workspace_slots,
            crate::sql::exec::QUERY_STACK_BYTES,
            Some(pipe.write.as_raw_fd()),
            |_| WorkerContext {
                services: Arc::clone(&services),
                engine: engine.handle(),
            },
        )?;
        let memory_reserved_bytes = budget.total();
        Ok(Self {
            _claim: claim,
            reactor,
            listener,
            slots,
            free,
            query_workspaces,
            workers,
            running_dispatches: 0,
            io_generation: 0,
            reactor_exclusive: false,
            stopping: false,
            reactor_workspace_id: QueryWorkspaceId::from_index(config.query_workspace_slots),
            reactor_workspace: false,
            engine,
            cancel_key,
            next_conn_id: 1,
            refusal,
            shutdown_read: pipe.read.as_fd(),
            block_read_slots,
            background_io_slots,
            block_reads_watched: false,
            read_capacity_generation: 0,
            subscriptions,
            operations_listener,
            operations_slots,
            operations_free,
            operations_metrics: OperationsMetrics::default(),
            capacity_limits: CapacityLimits {
                postgres_connections: max_conns,
                query_workspace_slots: config.query_workspace_slots,
                operations_connections,
                block_cache_bytes: config.block_cache_bytes,
                disk_cache_bytes: config.disk_cache_bytes,
                temporary_spill_bytes: config.temporary_spill_bytes,
                tables: config.max_tables,
                indexes: config.max_indexes,
                databases: config.max_databases,
                schemas: config.max_schemas,
                roles: config.max_roles,
                prepared_transactions: config.max_prepared_transactions,
                replication_slots: config.max_replication_slots,
                subscriptions: config.max_subscriptions,
                foreign_sessions: config.max_foreign_sessions,
                object_store: config.object_store_on,
                credential_rotation: !reloadable_credentials_file(config).is_empty(),
                tls_budget_bytes: config.tls_pool_bytes
                    + Self::extra_tls_pool_bytes(config)
                    + if config.tls_on {
                        config.max_connections as usize * crate::pg::tls::SERVER_SESSION_BYTES
                    } else {
                        0
                    },
            },
            memory_reserved_bytes,
            durability_ready: true,
            ownership_ready: true,
            credentials_ready: true,
            credential_reload_pending: false,
            credential_reload_queued: false,
            credentials_file: reloadable_credentials_file(config),
            config_file,
        })
    }

    /// Builds the canned ErrorResponse sent when all slots are taken.
    fn render_refusal(budget: &mut Budget) -> Result<([u8; 128], usize), ServerSetupError> {
        use crate::pg::respond::Responder;
        let mut buffer = crate::mem::buffer::FixedBuf::new(budget, "refusal_scratch", 128)?;
        let mut responder = Responder::new(&mut buffer);
        responder
            .error(
                crate::sql::eval::sqlstate::TOO_MANY_CONNECTIONS,
                "sorry, too many clients already",
            )
            .expect("refusal fits in 128 bytes");
        let mut bytes = [0u8; 128];
        let n = buffer.readable().len();
        bytes[..n].copy_from_slice(buffer.readable());
        Ok((bytes, n))
    }

    /// The event loop. Runs until SIGTERM/SIGINT, then drains connections,
    /// takes a final checkpoint, and returns cleanly.
    pub fn run(&mut self) -> Result<(), RunError> {
        self.engine.enable_async_block_reads();
        self.with_reactor_workspace(Self::reconcile_subscriptions)
            .during("reconcile subscriptions at startup")?;
        self.with_reactor_workspace(|server| server.engine.commit_wal())
            .map_err(|error| {
                crate::logging::error_args(
                    "startup_publication_failed",
                    format_args!("{}: {}", error.sqlstate, error.message.as_str()),
                );
                std::io::Error::from(std::io::ErrorKind::Other)
            })
            .during("publish the startup journal")?;
        self.engine.enable_async_durability();
        self.engine.set_commit_batch_window(COMMIT_BATCH_WINDOW);
        let result = self.run_loop();
        self.shutdown();
        result
    }

    fn run_loop(&mut self) -> Result<(), RunError> {
        let mut checkpoint_schedule = CheckpointSchedule::default();
        while !SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            // Local cleanup runs while downloads wait. Once only object I/O
            // remains, socket readiness wakes the reactor instead of polling.
            let (work_pending, can_progress, read_deadline, probe_deadline, publication_deadline) = {
                let mut maintenance = self.engine.maintenance();
                (
                    maintenance.checkpoint_work_pending(),
                    maintenance.checkpoint_can_progress(),
                    maintenance.next_block_read_deadline(),
                    maintenance
                        .writer_probe()
                        .and_then(|probe| probe.deadline()),
                    maintenance.next_publication_deadline(),
                )
            };
            let gate = self.workers.gate();
            let maintenance_ready = gate.try_write().is_ok();
            let checkpoint_timeout = checkpoint_schedule.timeout(
                work_pending,
                can_progress && maintenance_ready,
                Instant::now(),
            );
            let read_timeout = read_deadline
                .map(|deadline| deadline.saturating_duration_since(std::time::Instant::now()));
            let timeout = [
                checkpoint_timeout,
                self.next_parked_wait_timeout(),
                maintenance_ready
                    .then(|| self.next_replication_poll_timeout())
                    .flatten(),
                self.next_termination_timeout(),
                read_timeout,
                probe_deadline.map(|deadline| deadline.saturating_duration_since(Instant::now())),
                (maintenance_ready && self.buffered_subscription_work()).then_some(Duration::ZERO),
                // A failed subscription connection retries without needing
                // another socket event.
                maintenance_ready
                    .then(|| self.next_subscription_retry_timeout())
                    .flatten(),
                // A reload must not need another socket event.
                RELOAD_REQUESTED
                    .load(Ordering::SeqCst)
                    .then_some(Duration::ZERO),
                (self.engine.read_capacity_generation() != self.read_capacity_generation)
                    .then_some(Duration::ZERO),
                publication_deadline
                    .map(|deadline| deadline.saturating_duration_since(Instant::now())),
            ]
            .into_iter()
            .flatten()
            .min();
            let n = self.reactor.poll(timeout).during("poll the reactor")?;
            // Drain the pipe before collecting. A completion posted afterwards
            // leaves another wakeup even if it missed this collection.
            drain_signal_pipe(self.shutdown_read);
            self.collect_query_completions();
            self.service_connection_mailboxes();
            let before_durable = self.engine.durable_lsn();
            let mut publication_error = self.advance_dispatch_publication().err();
            if self.engine.fatal_commit_failure().is_some() {
                return Err(std::io::Error::from(std::io::ErrorKind::Other))
                    .during("publish commits");
            }
            self.durability_ready = !self.engine.publication_failed();
            let publication_ready = self.durability_ready;
            let capacity = self.engine.read_capacity_generation();
            let mut completed_block_read = capacity != self.read_capacity_generation;
            self.read_capacity_generation = capacity;
            // Admit orderly closing sockets before other client events.
            for i in 0..n {
                let event = self.reactor.event(i);
                if event.readable && event.eof && self.client_token(event.token) {
                    let index = (event.token & 0xffff_ffff) as usize;
                    let generation = (event.token >> 32) as u32;
                    if self.slots.get(index).is_some_and(|slot| {
                        slot.generation == generation
                            && slot.transport_open()
                            && slot.conn().consume_peer_close()
                    }) {
                        self.release(index);
                    } else {
                        self.dispatch(event.token, true, event.writable, publication_ready);
                    }
                }
            }
            for i in 0..n {
                let event = self.reactor.event(i);
                if event.token == SHUTDOWN_TOKEN {
                    // Wake flags and worker completions were collected above.
                } else if event.token == LISTENER_TOKEN {
                    self.accept_pending();
                } else if event.token == OPERATIONS_LISTENER_TOKEN {
                    self.accept_operations_pending();
                } else if let Some(slot) = self.block_slot(event.token) {
                    completed_block_read |=
                        self.advance_block_io(slot).during("advance a block read")?;
                } else if event.token == WRITER_PROBE_TOKEN {
                    // The owned control GET advances once after this event batch.
                } else if self.background_io_slot(event.token).is_some() {
                    // All upload slots advance together below, including slots
                    // whose connect or request send just became writable.
                } else if let Some((subscription, sql)) = self.subscription_slot(event.token) {
                    self.queue_subscription_event(
                        subscription,
                        sql,
                        event.readable,
                        event.writable,
                    )
                    .during("queue a subscription event")?;
                } else if let Some(slot) = self.operations_slot(event.token) {
                    self.dispatch_operations(slot, event.readable, event.writable);
                } else if !(event.readable && event.eof) {
                    // A closed client's event was dispatched above.
                    self.dispatch(
                        event.token,
                        event.readable,
                        event.writable,
                        publication_ready,
                    );
                }
            }
            if let Some(probe) = self.engine.maintenance().writer_probe() {
                probe.advance(Instant::now());
            }
            self.advance_operations_probes();
            self.collect_query_completions();
            if publication_ready && completed_block_read {
                self.wake_io_waiters();
            }
            if let Err(error) = self.advance_dispatch_publication() {
                publication_error = Some(error);
            }
            self.durability_ready = !self.engine.publication_failed();
            if let Some(error) = &publication_error {
                crate::logging::error_args(
                    "commit_publication_failed",
                    format_args!("{}: {}", error.sqlstate, error.message.as_str()),
                );
            }
            let mut had_responses = self.finish_response_batch(publication_error.as_ref());
            let commit_slots = self.engine.commit_slot_releases();
            self.process_backend_signals();
            if self.durability_ready {
                self.process_committed_side_effects();
            }
            if self.durability_ready && self.engine.durable_lsn() > before_durable {
                self.wake_io_waiters();
                had_responses |= self.finish_response_batch(None);
            }
            if RELOAD_REQUESTED.swap(false, Ordering::SeqCst)
                || self.engine.take_configuration_reload()
            {
                self.reload_configuration();
            }
            self.advance_object_store_credential_reload();
            self.close_expired_terminations();
            if self
                .engine
                .maintenance()
                .advance_block_read_deadlines(Instant::now())
                && self.durability_ready
            {
                self.wake_io_waiters();
                had_responses |= self.finish_response_batch(None);
            }
            if !self.block_reads_watched {
                self.engine.enable_async_block_reads();
            }
            self.advance_reactor_engine_work(&mut checkpoint_schedule, had_responses)
                .during("advance reactor engine work")?;
            if self.durability_ready && self.engine.commit_slot_releases() != commit_slots {
                self.wake_io_waiters();
                self.finish_response_batch(None);
            }
            if self.engine.fatal_commit_failure().is_some() {
                return Err(std::io::Error::from(std::io::ErrorKind::Other))
                    .during("complete a commit");
            }
            if self.durability_ready {
                // A parked completion can become eligible after its response
                // barrier. Recheck before polling even if no socket or timer
                // will report the lock release again.
                self.wake_lock_waiters();
            }
            // Maintenance and its awakened queries can open new requests.
            // Register their final sockets before the next blocking wait.
            self.sync_reactor_io()
                .during("register background requests")?;
        }
        Ok(())
    }

    fn advance_reactor_engine_work(
        &mut self,
        schedule: &mut CheckpointSchedule,
        had_responses: bool,
    ) -> std::io::Result<()> {
        let now = Instant::now();
        let checkpoint_ready = {
            let maintenance = self.engine.maintenance();
            schedule.should_run(maintenance.checkpoint_work_pending(), now)
                && maintenance.checkpoint_can_progress()
        };
        let exclusive_queued = self.slots.iter().any(|slot| {
            slot.detached_commit
                || slot.transport_open()
                    && (slot.close_requested
                        || slot.terminate
                        || slot.interrupted.load(Ordering::Acquire) && slot.conn().is_parked())
        }) || self.durability_ready
            && (self.buffered_subscription_work()
                || self.subscriptions.iter().any(|slot| slot.ready != [0; 2])
                || self
                    .next_subscription_retry_timeout()
                    .is_some_and(|delay| delay.is_zero()));
        let worked = self.try_reactor_exclusive(|server| {
            server.service_connection_mailboxes();
            server.with_reactor_workspace(|server| {
                server.finish_detached_commits();
                server.advance_subscription_commits()?;
                if server.durability_ready {
                    server.process_subscription_events()?;
                    server.pump_replication_streams();
                    server.reconcile_subscriptions()?;
                    for slot in 0..server.subscriptions.len() {
                        let worker = &server.subscriptions[slot];
                        if worker.registered
                            && !worker.apply.awaiting_durability()
                            && worker.client.has_buffered_frame()
                        {
                            server.advance_subscription(slot, false, true, false)?;
                        }
                    }
                }
                std::io::Result::Ok(())
            })?;
            if checkpoint_ready || (had_responses && schedule.should_run(true, now)) {
                let cache_generation = server.engine.cache_capacity_generation();
                let beat = server.engine.checkpoint_beat();
                server.engine.observe_cache_capacity();
                schedule.observe(beat, now, &mut server.durability_ready);
                server.durability_ready &= !server.engine.publication_failed();
                if server.engine.cache_capacity_generation() != cache_generation {
                    server.wake_lock_waiters();
                }
                if matches!(
                    beat,
                    CheckpointBeat::Durable
                        | CheckpointBeat::DurableWithLocalFailure
                        | CheckpointBeat::LocalFailure
                        | CheckpointBeat::StorageFailure
                ) {
                    server.wake_io_waiters();
                }
            }
            Ok(())
        });
        if let Some(result) = worked {
            self.workers.resume_dispatches();
            result
        } else {
            if exclusive_queued {
                self.workers.yield_to_reactor();
            }
            Ok(())
        }
    }

    fn sync_reactor_io(&mut self) -> std::io::Result<()> {
        self.sync_block_read_interest()?;
        self.sync_background_io_interest()?;
        self.sync_writer_probe_interest()
    }

    fn advance_dispatch_publication(&mut self) -> Result<(), crate::sql::eval::SqlError> {
        use crate::sql::CommitProgressMode;
        let gate = self.workers.gate();
        let now = Instant::now();
        let publish = |server: &mut Self| {
            server
                .engine
                .advance_wal_publication(now, CommitProgressMode::Reactor)?;
            server.engine.promote_ready_commits()
        };
        if let Ok(_exclusive) = gate.try_write() {
            self.with_reactor_workspace(publish)?;
        } else if let Ok(_shared) = gate.try_read() {
            let result =
                crate::sql::step_gate::run_step(true, || self.with_reactor_workspace(publish));
            if let Err(error) = result {
                if !error.sqlstate.awaits_exclusive_step() {
                    return Err(error);
                }
                self.workers.yield_to_reactor();
            }
        }
        Ok(())
    }

    /// Graceful shutdown: stop accepting, roll back in-flight transactions,
    /// close connections, take a final checkpoint. Runs post-freeze, so it
    /// must not allocate — messages go to stderr via raw writes.
    fn shutdown(&mut self) {
        stderr_line(
            b"shutdown requested, draining
",
        );
        if let Err(error) = self.reactor.deregister(self.listener.as_fd()) {
            log_io("deregister listener", &error);
        }
        if let Some(listener) = &self.operations_listener
            && let Err(error) = self.reactor.deregister(listener.as_fd())
        {
            log_io("deregister operations listener", &error);
        }
        self.stopping = true;
        self.workers.resume_dispatches();
        for slot in self.slots.iter().filter(|slot| slot.running()) {
            slot.interrupted.store(true, Ordering::Release);
        }
        while self.running_dispatches != 0 {
            drain_signal_pipe(self.shutdown_read);
            self.collect_query_completions();
            if self.running_dispatches != 0 {
                let mut pipe = libc::pollfd {
                    fd: self.shutdown_read.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // The only remaining engine owners are already-dispatched workers.
                unsafe { libc::poll(&mut pipe, 1, -1) };
            }
        }
        self.reactor_exclusive = true;
        self.with_reactor_workspace(Self::finish_shutdown);
    }

    fn finish_shutdown(&mut self) {
        for index in 0..self.operations_slots.len() {
            if self.operations_slots[index].stream.is_some() {
                self.release_operations(index);
            }
        }
        for i in 0..self.slots.len() {
            if self.slots[i].transport_open() {
                self.release(i);
            }
        }
        for slot in 0..self.subscriptions.len() {
            if self.subscriptions[slot].name.is_some() {
                self.unbind_subscription(slot);
            }
        }
        if self.engine.fatal_commit_failure().is_some() || self.engine.commit_wal().is_err() {
            stderr_line(b"shutdown publication unresolved; recovery required\n");
            return;
        }
        self.finish_detached_commits();
        if self.advance_subscription_commits().is_err() {
            stderr_line(b"shutdown subscription commit cleanup failed\n");
            return;
        }
        if self.engine.maintenance().staged_commits_pending() {
            stderr_line(b"shutdown retains unresolved transaction owners\n");
            return;
        }
        if self.engine.maintenance().checkpoint_enabled() {
            match self.engine.checkpoint() {
                Ok(true) => stderr_line(b"final checkpoint written\n"),
                Ok(false) => {}
                Err(_) => stderr_line(b"final checkpoint failed; journal is durable\n"),
            }
        }
        if self.engine.commit_wal().is_err() {
            stderr_line(b"final WAL upload failed\n");
        } else if self.engine.mark_clean_shutdown().is_err() {
            stderr_line(b"clean shutdown marker failed\n");
        }
        stderr_line(
            b"shutdown complete
",
        );
    }

    fn accept_pending(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _peer)) => self.admit(stream),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    log_io("accept", &e);
                    return;
                }
            }
        }
    }

    fn admit(&mut self, stream: TcpStream) {
        if let Err(e) = stream.set_nonblocking(true) {
            log_io("set_nonblocking", &e);
            return;
        }
        let Some(index) = self.free.pop() else {
            self.operations_metrics.postgres_refused =
                self.operations_metrics.postgres_refused.saturating_add(1);
            // Best-effort refusal; the startup response is small enough
            // that a fresh socket buffer will take it without blocking.
            use std::io::Write;
            let mut s = stream;
            let (bytes, n) = &self.refusal;
            let _ = s.write(&bytes[..*n]);
            return;
        };
        self.operations_metrics.postgres_accepted =
            self.operations_metrics.postgres_accepted.saturating_add(1);
        let slot = &mut self.slots[index as usize];
        let id = self.next_conn_id;
        self.next_conn_id = self.next_conn_id.wrapping_add(1).max(1);
        if let Err(e) = slot.conn_mut().open(stream, id) {
            log_io("configure connection socket", &e);
            self.free.push(index).expect("slot was just taken");
            return;
        }
        slot.pid = id;
        slot.want_read = true;
        slot.want_write = false;
        let token = token_for(index, slot.generation);
        if let Err(e) = self
            .reactor
            .register_read(slot.conn().stream().as_fd(), token)
        {
            log_io("register connection", &e);
            slot.conn_mut().close();
            slot.pid = 0;
            slot.generation = slot.generation.wrapping_add(1);
            self.free.push(index).expect("slot was just taken");
        }
    }

    fn dispatch(&mut self, token: u64, readable: bool, writable: bool, publication_ready: bool) {
        let index = (token & 0xffff_ffff) as usize;
        let generation = (token >> 32) as u32;
        let Some(slot) = self.slots.get(index) else {
            return;
        };
        if slot.generation != generation || !slot.transport_open() || slot.close_requested {
            return;
        }
        if readable && slot.want_read && slot.pending_response.is_none() {
            match self.slots[index].conn_mut().read_plain_startup() {
                crate::pg::conn::StartupRead::Waiting => return,
                crate::pg::conn::StartupRead::Close(request) => {
                    if let Some(request) = request {
                        self.cancel(request);
                    }
                    self.recycle_slot(index);
                    return;
                }
                crate::pg::conn::StartupRead::Dispatch => {}
            }
            if !publication_ready {
                self.release(index);
                return;
            }
            if let Some(workspace) = self.query_workspaces.acquire(index) {
                self.dispatch_query(index, workspace, QueryDispatchKind::Readable);
                return;
            }
            if self.slots[index].want_read {
                self.suspend_query_read(index, "park for query workspace");
            }
        }
        if writable && self.slots[index].transport_open() {
            let after = self.slots[index].conn_mut().on_writable();
            if after == After::Close {
                self.release(index);
            } else {
                self.sync_write_interest(index);
            }
        }
    }

    fn suspend_query_read(&mut self, index: usize, context: &'static str) -> bool {
        let slot = &mut self.slots[index];
        if !slot.want_read {
            return true;
        }
        let token = token_for(index as u32, slot.generation);
        match self
            .reactor
            .set_read_interest(slot.conn().stream().as_fd(), token, false)
        {
            Ok(()) => {
                slot.want_read = false;
                true
            }
            Err(error) => {
                log_io(context, &error);
                self.release(index);
                false
            }
        }
    }

    fn dispatch_query(
        &mut self,
        index: usize,
        workspace: QueryWorkspaceId,
        kind: QueryDispatchKind,
    ) {
        if !self.suspend_query_read(index, "queue query dispatch") {
            return;
        }
        let slot = &mut self.slots[index];
        if slot.want_write {
            let token = token_for(index as u32, slot.generation);
            if let Err(error) =
                self.reactor
                    .set_write_interest(slot.conn().stream().as_fd(), token, false)
            {
                log_io("suspend query writes", &error);
                self.release(index);
                return;
            }
            slot.want_write = false;
        }
        slot.interrupted.store(false, Ordering::Release);
        slot.io_generation = self.io_generation;
        let conn = slot.conn.take().expect("dispatch owns the connection");
        self.running_dispatches += 1;
        self.workers.dispatch(QueryDispatch {
            owner: index,
            generation: slot.generation,
            workspace,
            kind,
            conn: ConnectionDispatchOwner(conn),
            interrupted: Arc::clone(&slot.interrupted),
        });
    }

    /// Reactor SQL has its own startup-reserved workspace and scratch.
    fn with_reactor_workspace<R>(&mut self, work: impl FnOnce(&mut Self) -> R) -> R {
        if self.reactor_workspace {
            return work(self);
        }
        let workspace = self.reactor_workspace_id;
        self.engine.select_query_workspace_as_current(workspace);
        self.reactor_workspace = true;
        let result = work(self);
        self.reactor_workspace = false;
        self.engine.release_query_workspace();
        self.engine.release_query_workspace_rows(workspace);
        result
    }

    fn collect_query_completions(&mut self) {
        while let Some(completion) = self.workers.completed() {
            self.complete_query_execution(completion);
        }
    }

    fn release_query_workspace(&mut self, owner: usize, workspace: QueryWorkspaceId) {
        self.engine.release_query_workspace_rows(workspace);
        let handoff = self.query_workspaces.release_workspace(owner, workspace);
        self.wake_query_workspace_handoff(handoff);
    }

    fn complete_query_execution(&mut self, completion: QueryDispatchCompletion) {
        let QueryDispatchCompletion {
            dispatch,
            identity,
            required_lsn,
            response,
            cancel_request,
        } = completion;
        let QueryDispatch {
            owner,
            generation,
            workspace,
            conn: ConnectionDispatchOwner(conn),
            interrupted,
            ..
        } = dispatch;
        let slot = &mut self.slots[owner];
        assert_eq!(slot.generation, generation);
        slot.database = conn.authenticated_database();
        slot.database_oid = conn.authenticated_database_oid();
        assert!(slot.conn.replace(conn).is_none());
        self.running_dispatches -= 1;
        self.release_query_workspace(owner, workspace);
        if self.slots[owner].close_requested {
            self.release(owner);
        } else if let Some(response) = response.filter(|response| response.closes()) {
            self.engine.restore_execution_identity(identity);
            let conn = self.slots[owner].conn_mut();
            conn.enter_thread();
            let after = conn.finish_response(response, None);
            conn.leave_thread();
            self.complete_dispatch(owner, after);
        } else {
            if let Some(response) = response {
                self.slots[owner].pending_response = Some(PendingQueryResponse {
                    required_lsn,
                    response,
                    identity,
                });
            }
            drop(interrupted);
            self.apply_slot_settings(owner);
            self.deliver_slot_notifications(owner);
            if self.slots[owner].pending_response.is_none() && self.slots[owner].transport_open() {
                self.sync_write_interest(owner);
            }
        }
        if let Some(request) = cancel_request {
            self.cancel(request);
        }
    }

    fn wake_query_workspace_handoff(&mut self, mut handoff: Option<(usize, QueryWorkspaceId)>) {
        while let Some((index, workspace)) = handoff {
            let slot = &self.slots[index];
            if self.stopping
                || !slot.transport_open()
                || slot.close_requested
                || slot.terminate
                || slot.pending_response.is_some()
                || !slot.conn().wants_read()
            {
                handoff = self.query_workspaces.cancel(index);
                continue;
            }
            // The original socket event can already be consumed. In particular
            // an SSLRequest's complete header lives in the connection buffer.
            self.dispatch_query(index, workspace, QueryDispatchKind::Readable);
            return;
        }
    }

    /// Publishes all journal records produced during one reactor turn, then
    /// releases every buffered response. The fixed slot array is also the
    /// fixed-capacity group-commit queue.
    fn finish_response_batch(
        &mut self,
        publication_error: Option<&crate::sql::eval::SqlError>,
    ) -> bool {
        let mut released = false;
        for index in 0..self.slots.len() {
            if self.slots[index].close_requested || self.slots[index].terminate {
                continue;
            }
            let Some(pending) = &self.slots[index].pending_response else {
                continue;
            };
            if publication_error.is_none()
                && pending
                    .required_lsn
                    .is_some_and(|lsn| lsn > self.engine.durable_lsn())
            {
                continue;
            }
            let pending = self.slots[index]
                .pending_response
                .take()
                .expect("checked buffered response");
            self.engine.restore_execution_identity(pending.identity);
            let error = pending
                .required_lsn
                .filter(|lsn| *lsn > self.engine.durable_lsn())
                .and(publication_error);
            let conn = self.slots[index].conn_mut();
            conn.enter_thread();
            let after = conn.finish_response(pending.response, error);
            conn.leave_thread();
            self.complete_dispatch(index, after);
            released = true;
        }
        released
    }

    fn complete_dispatch(&mut self, index: usize, after: After) {
        if !self.slots[index].conn().owns_pending_object_reads() {
            self.engine
                .cancel_read_owner(self.slots[index].conn().execution_identity().read_owner());
        }
        match after {
            After::Close => self.release(index),
            After::Continue => {
                let slot = &mut self.slots[index];
                let read_desired = slot.conn().wants_read()
                    && slot.pending_response.is_none()
                    && !slot.close_requested
                    && !slot.terminate
                    && !self.query_workspaces.waiting_for(index);
                if read_desired != slot.want_read {
                    let token = token_for(index as u32, slot.generation);
                    match self.reactor.set_read_interest(
                        slot.conn().stream().as_fd(),
                        token,
                        read_desired,
                    ) {
                        Ok(()) => slot.want_read = read_desired,
                        Err(e) => {
                            log_io("set read interest", &e);
                            self.release(index);
                            return;
                        }
                    }
                }
                let desired = slot.conn().wants_write();
                if desired != slot.want_write {
                    let token = token_for(index as u32, slot.generation);
                    match self.reactor.set_write_interest(
                        slot.conn().stream().as_fd(),
                        token,
                        desired,
                    ) {
                        Ok(()) => slot.want_write = desired,
                        Err(e) => {
                            log_io("set write interest", &e);
                            self.release(index);
                        }
                    }
                }
            }
        }
    }

    fn process_committed_side_effects(&mut self) {
        self.terminate_dropped_database_connections();
        if self.engine.take_system_settings_reload() {
            for index in 0..self.slots.len() {
                if self.slots[index].pid != 0 {
                    self.slots[index].reload_settings = true;
                    self.apply_slot_settings(index);
                }
            }
        }
        if self.engine.has_notifications() {
            self.deliver_notifications();
        }
    }

    fn apply_slot_settings(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        if slot.transport_open() && core::mem::take(&mut slot.reload_settings) {
            let conn = slot.conn_mut();
            conn.enter_thread();
            self.engine
                .apply_system_settings(&conn.guc)
                .expect("stored system settings were validated before publication");
            conn.leave_thread();
        }
    }

    fn terminate_dropped_database_connections(&mut self) {
        for database in 0..self.engine.database_connection_capacity() {
            if !self.engine.database_connection_must_terminate(database) {
                continue;
            }
            for index in 0..self.slots.len() {
                let slot = &self.slots[index];
                if slot.pid != 0 && slot.database == u16::try_from(database).ok() {
                    self.request_termination(index);
                }
            }
        }
    }

    fn cancel(&mut self, request: CancelRequest) {
        if let Some(index) = self
            .slots
            .iter()
            .position(|slot| slot.pid != 0 && request.matches(slot.pid, &self.cancel_key))
        {
            self.request_cancel(index);
        }
    }

    fn request_cancel(&mut self, index: usize) {
        self.slots[index].interrupted.store(true, Ordering::Release);
        self.apply_parked_cancel(index);
    }

    fn apply_parked_cancel(&mut self, index: usize) {
        let slot = &self.slots[index];
        if !slot.transport_open()
            || slot.pending_response.is_some()
            || !slot.interrupted.load(Ordering::Acquire)
        {
            return;
        }
        if !slot.conn().is_parked() {
            slot.interrupted.store(false, Ordering::Release);
            return;
        }
        self.try_reactor_exclusive(|server| {
            server.slots[index]
                .interrupted
                .store(false, Ordering::Release);
            server
                .engine
                .restore_execution_identity(server.slots[index].conn().execution_identity());
            let cancelled = server.with_reactor_workspace(|server| {
                let conn = server.slots[index].conn_mut();
                conn.enter_thread();
                let cancelled = conn.cancel_parked(&mut server.engine);
                conn.leave_thread();
                cancelled
            });
            if cancelled {
                server.sync_write_interest(index);
            }
        });
    }

    fn request_termination(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        if slot.transport_open() && slot.conn().is_terminating() {
            return;
        }
        slot.terminate = true;
        slot.interrupted.store(true, Ordering::Release);
    }

    fn process_backend_signals(&mut self) {
        while let Some(signal) = self.engine.take_backend_signal() {
            let (pid, terminate) = match signal {
                crate::storage::BackendSignal::Cancel(pid) => (pid, false),
                crate::storage::BackendSignal::Terminate(pid) => (pid, true),
            };
            let Some(index) = self.slots.iter().position(|slot| slot.pid == pid) else {
                continue;
            };
            if terminate {
                self.request_termination(index);
            } else {
                self.request_cancel(index);
            }
        }
    }

    fn service_connection_mailboxes(&mut self) {
        for index in 0..self.slots.len() {
            if !self.slots[index].transport_open() {
                continue;
            }
            if self.slots[index].close_requested {
                self.release(index);
            } else if self.slots[index].terminate {
                self.try_reactor_exclusive(|server| {
                    let kept = server.with_reactor_workspace(|server| {
                        let slot = &mut server.slots[index];
                        slot.terminate = false;
                        slot.pending_response = None;
                        slot.interrupted.store(false, Ordering::Release);
                        let conn = slot.conn_mut();
                        conn.enter_thread();
                        let kept = terminate_connection_by_administrator(&mut server.engine, conn);
                        conn.leave_thread();
                        kept
                    });
                    if kept {
                        server.sync_write_interest(index);
                    } else {
                        server.release(index);
                    }
                });
            } else {
                self.apply_parked_cancel(index);
            }
        }
    }

    fn try_reactor_exclusive<T>(&mut self, run: impl FnOnce(&mut Self) -> T) -> Option<T> {
        if self.reactor_exclusive {
            return Some(run(self));
        }
        let gate = self.workers.gate();
        let _guard = match gate.try_write() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => return None,
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("execution gate poisoned"),
        };
        self.reactor_exclusive = true;
        let result = run(self);
        self.reactor_exclusive = false;
        Some(result)
    }

    fn next_parked_wait_timeout(&self) -> Option<Duration> {
        if self.query_workspaces.used() == self.capacity_limits.query_workspace_slots {
            return None;
        }
        self.slots
            .iter()
            .filter(|slot| {
                !slot.close_requested && !slot.terminate && slot.pending_response.is_none()
            })
            .filter_map(|slot| slot.conn.as_ref()?.parked_wait_remaining())
            .min()
    }

    fn next_replication_poll_timeout(&self) -> Option<Duration> {
        self.slots
            .iter()
            .filter(|slot| !slot.close_requested && !slot.terminate)
            .filter_map(|slot| slot.conn.as_ref()?.replication_poll_remaining())
            .min()
    }

    fn next_termination_timeout(&self) -> Option<Duration> {
        self.slots
            .iter()
            .filter(|slot| !slot.close_requested && !slot.terminate)
            .filter_map(|slot| slot.conn.as_ref()?.termination_remaining())
            .min()
    }

    fn close_expired_terminations(&mut self) {
        for index in 0..self.slots.len() {
            if self.slots[index].transport_open() && self.slots[index].conn().termination_expired()
            {
                self.release(index);
            }
        }
    }

    /// Called when the block-store client's non-blocking GET socket is
    /// readable. Advances the pending response read; if it completes, the
    /// block is now cached and any parked statement is retried.
    fn advance_block_io(&mut self, slot: usize) -> std::io::Result<bool> {
        let completed = self
            .engine
            .maintenance()
            .advance_pending_block_read(slot)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::Other))?;
        // Wakeups run after all reactor events, so resumed statements join the
        // same fixed-capacity response/publication batch as readable clients.
        Ok(completed)
    }

    /// Reconciles every fixed object-read slot with the reactor. Each slot
    /// registers its own socket, under the block store's lock, so the socket
    /// is open whenever the queue acts on it. Registration failures surface
    /// from the loop; a parked query must never wait on an unobserved
    /// descriptor.
    fn sync_block_read_interest(&mut self) -> std::io::Result<()> {
        assert_eq!(
            self.block_read_slots,
            self.engine.maintenance().block_read_slots()
        );
        let mut watched = false;
        for slot in 0..self.block_read_slots {
            watched |= self.engine.maintenance().watch_block_read(
                slot,
                self.reactor.queue(),
                BLOCK_IO_TOKEN - slot as u64,
            )?;
        }
        self.block_reads_watched = watched;
        Ok(())
    }

    fn sync_background_io_interest(&mut self) -> std::io::Result<()> {
        assert_eq!(
            self.background_io_slots,
            self.engine.maintenance().background_io_slots()
        );
        for slot in 0..self.background_io_slots {
            let token = BLOCK_IO_TOKEN - (self.block_read_slots + slot) as u64;
            self.engine
                .maintenance()
                .watch_background_io(slot, self.reactor.queue(), token)?;
        }
        Ok(())
    }

    fn sync_writer_probe_interest(&mut self) -> std::io::Result<()> {
        if let Some(probe) = self.engine.maintenance().writer_probe() {
            probe.watch(self.reactor.queue(), WRITER_PROBE_TOKEN)?;
        }
        Ok(())
    }

    fn background_io_slot(&self, token: u64) -> Option<usize> {
        let offset = BLOCK_IO_TOKEN.checked_sub(token)? as usize;
        let slot = offset.checked_sub(self.block_read_slots)?;
        (slot < self.background_io_slots).then_some(slot)
    }

    fn block_slot(&self, token: u64) -> Option<usize> {
        let slot = BLOCK_IO_TOKEN.checked_sub(token)? as usize;
        (slot < self.block_read_slots).then_some(slot)
    }

    fn subscription_slot(&self, token: u64) -> Option<(usize, bool)> {
        let offset = token.checked_sub(SUBSCRIPTION_TOKEN_BASE)? as usize;
        let slot = offset / 2;
        (slot < self.subscriptions.len())
            .then_some(slot)
            .map(|slot| (slot, offset % 2 == 1))
    }

    fn subscription_token(slot: usize, sql: bool) -> u64 {
        SUBSCRIPTION_TOKEN_BASE + (slot * 2 + usize::from(sql)) as u64
    }

    /// Removes a worker client's registration while its socket is open,
    /// before the client closes it.
    fn deregister_subscription_client(&mut self, slot: usize, sql: bool) {
        let worker = &mut self.subscriptions[slot];
        let (client, registered) = if sql {
            (&worker.sql, &mut worker.sql_registered)
        } else {
            (&worker.client, &mut worker.registered)
        };
        if !std::mem::take(registered) {
            return;
        }
        if let Err(error) = self.reactor.deregister(client.as_fd()) {
            log_io("deregister subscription connection", &error);
        }
    }

    fn unbind_subscription(&mut self, slot: usize) {
        self.deregister_subscription_client(slot, false);
        self.deregister_subscription_client(slot, true);
        let worker = &mut self.subscriptions[slot];
        worker.apply.stop(&mut self.engine);
        worker.client.unbind();
        worker.sql.unbind();
        if worker.apply.awaiting_durability() {
            worker.detached_commit = true;
            return;
        }
        worker.detached_commit = false;
        worker.apply.unbind();
        worker.bootstrap.stage = SubscriptionBootstrapStage::Idle;
        worker.bootstrap.snapshot = None;
        worker.bootstrap.tables.clear();
        worker.bootstrap.table = 0;
        worker.bootstrap.copy_setup = None;
        worker.bootstrap.line.clear();
        worker.name = None;
        worker.definition = None;
        worker.slot_drop = false;
        worker.connect = None;
        worker.want_write = false;
        worker.sql_want_write = false;
        worker.ready = [0; 2];
    }

    /// Binds exactly the fixed worker matching each committed enabled catalog
    /// slot.  Failed connects use an explicit retry delay; disabled/dropped
    /// catalog state removes the reactor interest and cannot keep a live
    /// publisher socket behind it.
    fn reconcile_subscriptions(&mut self) -> std::io::Result<()> {
        let now = std::time::Instant::now();
        for slot in 0..self.subscriptions.len() {
            if self.subscriptions[slot].apply.awaiting_durability() {
                self.sync_subscription_interest(slot)?;
                continue;
            }
            if self.subscriptions[slot].slot_drop {
                self.sync_subscription_interest(slot)?;
                continue;
            }
            if let Some(request) = self.engine.start_subscription_slot_drop(slot) {
                if self.subscriptions[slot].client.is_bound()
                    || self.subscriptions[slot].name.is_some()
                {
                    self.unbind_subscription(slot);
                }
                self.subscriptions[slot].retry_at = None;
                let endpoint = match request.endpoint {
                    Ok(endpoint) => endpoint,
                    Err(error) => {
                        let failure =
                            slot_drop_message(true, format_args!("{}", error.message.as_str()));
                        self.finish_subscription_slot_drop(slot, Some(failure));
                        continue;
                    }
                };
                let worker = &mut self.subscriptions[slot];
                match worker
                    .client
                    .bind_drop_slot(endpoint.connection(), request.slot)
                {
                    Ok(()) => {
                        worker.slot_drop = true;
                        self.reactor.register_read(
                            worker.client.as_fd(),
                            Self::subscription_token(slot, false),
                        )?;
                        worker.registered = true;
                        self.sync_subscription_interest(slot)?;
                    }
                    Err(error) => {
                        worker.client.unbind();
                        let failure = slot_drop_client_failure(endpoint.connection(), &error, true);
                        self.finish_subscription_slot_drop(slot, Some(failure));
                    }
                }
                continue;
            }
            if self.subscriptions[slot].connect.is_some() {
                self.sync_subscription_interest(slot)?;
                self.sync_subscription_sql_interest(slot)?;
                continue;
            }
            if let Some((step, request)) = self.engine.start_subscription_connect(slot) {
                self.start_subscription_connect(slot, step, request)?;
                continue;
            }
            if self.engine.subscription_connect_pending(slot) {
                // The statement has not taken the outcome yet.
                continue;
            }
            if self.engine.subscription_slot_drop_pending(slot) {
                // The waiting statement has not taken the outcome yet; the
                // subscription it may still drop keeps no worker.
                if self.subscriptions[slot].name.is_some() {
                    self.unbind_subscription(slot);
                }
                self.subscriptions[slot].retry_at = None;
                continue;
            }
            let runtime = self.engine.subscription_runtime(slot);
            let bound = self.subscriptions[slot].definition;
            match (runtime, bound) {
                (None, Some(_)) => {
                    self.unbind_subscription(slot);
                    self.subscriptions[slot].retry_at = None;
                }
                (None, None) => self.subscriptions[slot].retry_at = None,
                (Some(runtime), Some(binding)) if binding == runtime.into() => {
                    self.sync_subscription_interest(slot)?;
                }
                (Some(runtime), _) => {
                    if self.subscriptions[slot]
                        .retry_at
                        .is_some_and(|deadline| deadline > now)
                    {
                        continue;
                    }
                    if self.subscriptions[slot].name.is_some() {
                        self.unbind_subscription(slot);
                    }
                    let worker = &mut self.subscriptions[slot];
                    worker
                        .apply
                        .bind(runtime.stream, runtime.confirmed_lsn, runtime.behavior)
                        .map_err(|error| {
                            log_subscription_error(Some(runtime.stream.name()), &error);
                            std::io::Error::from(std::io::ErrorKind::InvalidData)
                        })?;
                    let bind = match runtime.bootstrap {
                        crate::storage::SubscriptionBootstrap::CopyExternalSlot
                        | crate::storage::SubscriptionBootstrap::CopyWithoutSlot
                        | crate::storage::SubscriptionBootstrap::Refresh { .. } => {
                            let bootstrap_slot = runtime.bootstrap_slot.ok_or_else(|| {
                                stderr_line(
                                    b"subscription synchronization has no temporary slot\n",
                                );
                                std::io::Error::from(std::io::ErrorKind::InvalidData)
                            })?;
                            worker.bootstrap.stage = SubscriptionBootstrapStage::AwaitingSnapshot;
                            worker.bootstrap.snapshot = None;
                            worker.bootstrap.tables.clear();
                            worker.bootstrap.table = 0;
                            worker.bootstrap.copy_setup = None;
                            worker.bootstrap.line.clear();
                            let result = worker.client.bind_create_sync_slot(
                                runtime.endpoint.connection(),
                                bootstrap_slot,
                                crate::storage::SubscriptionBehavior::POSTGRESQL_18_DEFAULT,
                            );
                            if result.is_err() {
                                worker.bootstrap.stage = SubscriptionBootstrapStage::Idle;
                            }
                            result
                        }
                        crate::storage::SubscriptionBootstrap::Ready if runtime.enabled => {
                            let publisher_slot = runtime.slot.ok_or_else(|| {
                                stderr_line(b"enabled subscription has no publisher slot\n");
                                std::io::Error::from(std::io::ErrorKind::InvalidData)
                            })?;
                            worker.client.bind(
                                crate::pg::replication_client::ReplicationClientSetup {
                                    endpoint: runtime.endpoint.connection(),
                                    slot: publisher_slot,
                                    publications: &runtime.publications
                                        [..runtime.publication_count],
                                    start_lsn: runtime.confirmed_lsn,
                                    protocol: crate::pg::pgoutput::ProtocolVersion::V4,
                                    behavior: runtime.behavior,
                                    manage_slot_behavior: runtime.manage_slot_behavior,
                                },
                            )
                        }
                        _ => {
                            worker.apply.unbind();
                            continue;
                        }
                    };
                    match bind {
                        Ok(()) => {
                            worker.name = Some(runtime.stream.name());
                            worker.definition = Some(runtime.into());
                            worker.retry_at = None;
                            self.reactor.register_read(
                                worker.client.as_fd(),
                                Self::subscription_token(slot, false),
                            )?;
                            worker.registered = true;
                            self.sync_subscription_interest(slot)?;
                        }
                        Err(_) => {
                            worker.apply.unbind();
                            worker.client.unbind();
                            worker.retry_at = Some(now + Duration::from_secs(1));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Subscription SQL keeps its exclusive engine boundary. Remember socket
    /// readiness and mask the descriptor until that work can acquire the gate.
    fn queue_subscription_event(
        &mut self,
        slot: usize,
        sql: bool,
        readable: bool,
        writable: bool,
    ) -> std::io::Result<()> {
        let worker = &mut self.subscriptions[slot];
        let index = usize::from(sql);
        let token = Self::subscription_token(slot, sql);
        let (client, registered, want_write) = if sql {
            (
                &worker.sql,
                worker.sql_registered,
                &mut worker.sql_want_write,
            )
        } else {
            (&worker.client, worker.registered, &mut worker.want_write)
        };
        if !registered {
            return Ok(());
        }
        let prior = worker.ready[index];
        worker.ready[index] |= u8::from(readable) | (u8::from(writable) << 1);
        if prior == 0 && worker.ready[index] != 0 {
            self.reactor
                .set_read_interest(client.as_fd(), token, false)?;
            self.reactor
                .set_write_interest(client.as_fd(), token, false)?;
            *want_write = false;
        }
        Ok(())
    }

    fn process_subscription_events(&mut self) -> std::io::Result<()> {
        for slot in 0..self.subscriptions.len() {
            for sql in [false, true] {
                let ready = core::mem::take(&mut self.subscriptions[slot].ready[usize::from(sql)]);
                if ready != 0 {
                    self.advance_subscription(slot, sql, ready & 1 != 0, ready & 2 != 0)?;
                    if sql {
                        let worker = &self.subscriptions[slot];
                        if worker.sql_registered {
                            self.reactor.set_read_interest(
                                worker.sql.as_fd(),
                                Self::subscription_token(slot, true),
                                true,
                            )?;
                        }
                        self.sync_subscription_sql_interest(slot)?;
                    } else {
                        self.sync_subscription_interest(slot)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn sync_subscription_interest(&mut self, slot: usize) -> std::io::Result<()> {
        let worker = &mut self.subscriptions[slot];
        if !worker.registered {
            return Ok(());
        }
        self.reactor.set_read_interest(
            worker.client.as_fd(),
            Self::subscription_token(slot, false),
            !worker.apply.awaiting_durability(),
        )?;
        let wanted = worker.client.wants_write();
        if wanted != worker.want_write {
            self.reactor.set_write_interest(
                worker.client.as_fd(),
                Self::subscription_token(slot, false),
                wanted,
            )?;
            worker.want_write = wanted;
        }
        Ok(())
    }

    fn sync_subscription_sql_interest(&mut self, slot: usize) -> std::io::Result<()> {
        let worker = &mut self.subscriptions[slot];
        if !worker.sql_registered {
            return Ok(());
        }
        let wanted = worker.sql.wants_write();
        if wanted != worker.sql_want_write {
            self.reactor.set_write_interest(
                worker.sql.as_fd(),
                Self::subscription_token(slot, true),
                wanted,
            )?;
            worker.sql_want_write = wanted;
        }
        Ok(())
    }

    fn queue_subscription_copy(&mut self, slot: usize) -> Result<bool, crate::sql::eval::SqlError> {
        let worker = &mut self.subscriptions[slot];
        while worker.bootstrap.table < worker.bootstrap.tables.len()
            && !worker.bootstrap.tables[worker.bootstrap.table].copy
        {
            worker.bootstrap.table += 1;
        }
        if worker.bootstrap.table == worker.bootstrap.tables.len() {
            return Ok(false);
        }
        let table = *worker
            .bootstrap
            .tables
            .get(worker.bootstrap.table)
            .ok_or_else(|| {
                crate::sql_err!(
                    crate::sql::eval::sqlstate::INTERNAL_ERROR,
                    "subscription COPY table cursor is invalid"
                )
            })?;
        let setup = worker.apply.start_copy_table(
            &mut self.engine,
            table.schema,
            table.name,
            &table.columns[..table.column_count],
        )?;
        let binary = worker
            .definition
            .expect("bootstrap worker has a definition")
            .behavior
            .binary;
        let query = subscription_copy_query(table, binary).map_err(|_| {
            crate::sql_err!(
                crate::sql::eval::sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "subscription COPY query exceeds its fixed capacity"
            )
        })?;
        worker.sql.query(query.as_str()).map_err(|_| {
            crate::sql_err!(
                crate::sql::eval::sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "subscription publisher send buffer is full"
            )
        })?;
        worker.bootstrap.copy_setup = Some(setup);
        worker.bootstrap.binary_header_pending = binary;
        worker.bootstrap.binary_end_seen = false;
        worker.bootstrap.copied_rows = 0;
        worker.bootstrap.stage = SubscriptionBootstrapStage::Copying;
        Ok(true)
    }

    fn finish_or_drop_subscription_bootstrap(
        &mut self,
        slot: usize,
        copied_tables: bool,
    ) -> Result<bool, ()> {
        let binding = self.subscriptions[slot].definition.ok_or(())?;
        if binding.drop_bootstrap_slot {
            self.deregister_subscription_client(slot, false);
            let worker = &mut self.subscriptions[slot];
            worker.client.unbind();
            worker
                .client
                .bind_drop_slot(
                    binding.endpoint.connection(),
                    binding.bootstrap_slot.ok_or(())?,
                )
                .map_err(|_| ())?;
            self.reactor
                .register_read(worker.client.as_fd(), Self::subscription_token(slot, false))
                .map_err(|_| ())?;
            worker.registered = true;
            worker.want_write = false;
            worker.bootstrap.stage = SubscriptionBootstrapStage::DroppingSyncSlot;
            return Ok(false);
        }
        let worker = &mut self.subscriptions[slot];
        let snapshot = worker.bootstrap.snapshot.ok_or(())?;
        let result = if copied_tables {
            worker
                .apply
                .finish_bootstrap(&mut self.engine, snapshot.consistent_lsn)
        } else {
            worker
                .apply
                .establish_frontier(&mut self.engine, snapshot.consistent_lsn)
        };
        result.map_err(|_| ())?;
        self.unbind_subscription(slot);
        Ok(true)
    }

    /// Starts a CREATE SUBSCRIPTION step on free slot `slot`'s worker.
    fn start_subscription_connect(
        &mut self,
        slot: usize,
        step: crate::storage::SubscriptionConnectStep,
        request: crate::storage::SubscriptionConnectRequest,
    ) -> std::io::Result<()> {
        if self.subscriptions[slot].client.is_bound() || self.subscriptions[slot].sql.is_bound() {
            self.unbind_subscription(slot);
        }
        self.subscriptions[slot].retry_at = None;
        let endpoint = match request.connection.require_endpoint_for(request.name) {
            Ok(endpoint) => endpoint.connection(),
            Err(error) => {
                let failure = slot_drop_message(true, format_args!("{}", error.message.as_str()));
                self.finish_subscription_connect(slot, Some(failure));
                return Ok(());
            }
        };
        let worker = &mut self.subscriptions[slot];
        let (bound, sql) = match step {
            crate::storage::SubscriptionConnectStep::Discover => {
                (worker.sql.bind_sql(endpoint), true)
            }
            crate::storage::SubscriptionConnectStep::CreateSlot => (
                worker.client.bind_create_subscription_slot(
                    endpoint,
                    request.slot,
                    request.behavior,
                ),
                false,
            ),
        };
        match bound {
            Ok(()) => {
                worker.connect = Some(SubscriptionConnectWork {
                    stage: if sql {
                        SubscriptionConnectStage::Connecting
                    } else {
                        SubscriptionConnectStage::CreatingSlot
                    },
                    request,
                    found: 0,
                });
                if sql {
                    self.reactor
                        .register_read(worker.sql.as_fd(), Self::subscription_token(slot, true))?;
                    worker.sql_registered = true;
                    self.sync_subscription_sql_interest(slot)?;
                } else {
                    self.reactor.register_read(
                        worker.client.as_fd(),
                        Self::subscription_token(slot, false),
                    )?;
                    worker.registered = true;
                    self.sync_subscription_interest(slot)?;
                }
            }
            Err(error) => {
                worker.client.unbind();
                worker.sql.unbind();
                let failure = slot_drop_client_failure(endpoint, &error, true);
                self.finish_subscription_connect(slot, Some(failure));
            }
        }
        Ok(())
    }

    /// Advances CREATE SUBSCRIPTION's publication and table discovery on the
    /// SQL client of `slot`'s worker.
    fn advance_subscription_connect_sql(
        &mut self,
        slot: usize,
        readable: bool,
        writable: bool,
    ) -> std::io::Result<()> {
        let worker = &mut self.subscriptions[slot];
        let Some(mut work) = worker.connect else {
            return Ok(());
        };
        if !worker.sql.is_bound() {
            return Ok(());
        }
        let endpoint = worker
            .sql
            .endpoint()
            .expect("a bound connect client has an endpoint");
        let establishing = worker.sql.is_establishing();
        let mut result = Ok(());
        if writable {
            result = worker.sql.writable();
        }
        let mut ready = false;
        if result.is_ok() && readable {
            let engine = &self.engine;
            result = worker.sql.readable(usize::MAX, |event| {
                use crate::pg::replication_client::{ClientError, ClientEvent, SqlEvent};
                let ClientEvent::Sql(event) = event else {
                    return Err(ClientError::PublisherError);
                };
                let text = |value: Option<&[u8]>| {
                    value
                        .and_then(|value| core::str::from_utf8(value).ok())
                        .and_then(|value| crate::storage::SqlName::parse(value).ok())
                        .ok_or(ClientError::PublisherError)
                };
                match (work.stage, event) {
                    (SubscriptionConnectStage::Connecting, SqlEvent::Ready { .. }) => ready = true,
                    (
                        SubscriptionConnectStage::CheckingPublications
                        | SubscriptionConnectStage::ListingTables,
                        SqlEvent::RowDescription { .. } | SqlEvent::CommandComplete { .. },
                    ) => {}
                    (SubscriptionConnectStage::CheckingPublications, SqlEvent::DataRow(row)) => {
                        let [name] = row.columns() else {
                            return Err(ClientError::PublisherError);
                        };
                        let name = text(*name)?;
                        if let Some(position) = work.request.publications
                            [..work.request.publication_count]
                            .iter()
                            .position(|publication| *publication == name)
                        {
                            work.found |= 1 << position;
                        }
                    }
                    (SubscriptionConnectStage::ListingTables, SqlEvent::DataRow(row)) => {
                        let [schema, name, _] = row.columns() else {
                            return Err(ClientError::PublisherError);
                        };
                        engine.record_subscription_connect_table(
                            slot,
                            crate::storage::PublisherTable {
                                schema: text(*schema)?,
                                name: text(*name)?,
                            },
                        );
                    }
                    (
                        SubscriptionConnectStage::CheckingPublications
                        | SubscriptionConnectStage::ListingTables,
                        SqlEvent::Ready { .. },
                    ) => ready = true,
                    _ => return Err(ClientError::PublisherError),
                }
                Ok(())
            });
        }
        if let Err(error) = result {
            let failure = slot_drop_client_failure(endpoint, &error, establishing);
            self.finish_subscription_connect(slot, Some(failure));
            return Ok(());
        }
        let worker = &mut self.subscriptions[slot];
        if ready {
            let publications = &work.request.publications[..work.request.publication_count];
            let query = match work.stage {
                SubscriptionConnectStage::Connecting => {
                    work.stage = SubscriptionConnectStage::CheckingPublications;
                    subscription_connect_query(
                        "SELECT t.pubname FROM pg_catalog.pg_publication t WHERE t.pubname IN (",
                        publications,
                        ")",
                    )
                }
                SubscriptionConnectStage::CheckingPublications => {
                    let all = if publications.len() == 64 {
                        u64::MAX
                    } else {
                        (1u64 << publications.len()) - 1
                    };
                    self.engine
                        .record_subscription_connect_missing(slot, all & !work.found);
                    work.stage = SubscriptionConnectStage::ListingTables;
                    // Each table once per distinct column list
                    // (`fetch_table_list`).
                    subscription_connect_query(
                        "SELECT DISTINCT n.nspname::text, c.relname::text, gpt.attrs FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN (SELECT (pg_catalog.pg_get_publication_tables(VARIADIC array_agg(pubname::text))).* FROM pg_catalog.pg_publication WHERE pubname IN (",
                        publications,
                        ")) AS gpt ON gpt.relid = c.oid ORDER BY 1, 2",
                    )
                }
                _ => {
                    self.finish_subscription_connect(slot, None);
                    return Ok(());
                }
            };
            let sent = query.and_then(|query| worker.sql.query(query.as_str()).map_err(|_| ()));
            if sent.is_err() {
                let failure = slot_drop_message(
                    false,
                    format_args!("subscription publisher query exceeds its send buffer"),
                );
                self.finish_subscription_connect(slot, Some(failure));
                return Ok(());
            }
        }
        self.subscriptions[slot].connect = Some(work);
        self.sync_subscription_sql_interest(slot)
    }

    /// Advances CREATE SUBSCRIPTION's slot creation.
    fn advance_subscription_connect_slot(
        &mut self,
        slot: usize,
        readable: bool,
        writable: bool,
    ) -> std::io::Result<()> {
        let worker = &mut self.subscriptions[slot];
        let endpoint = worker
            .client
            .endpoint()
            .expect("a bound connect client has an endpoint");
        let establishing = worker.client.is_establishing();
        let mut result = Ok(());
        if writable {
            result = worker.client.writable();
        }
        if result.is_ok() && readable {
            result = worker.client.readable(1, |_| {
                Err(crate::pg::replication_client::ClientError::Protocol(
                    crate::pg::replication_client::FrameError::Malformed,
                ))
            });
        }
        match result {
            Err(error) => {
                let failure = slot_drop_client_failure(endpoint, &error, establishing);
                self.finish_subscription_connect(slot, Some(failure));
            }
            Ok(()) if worker.client.command_complete() => {
                self.finish_subscription_connect(slot, None);
            }
            Ok(()) => self.sync_subscription_interest(slot)?,
        }
        Ok(())
    }

    /// Hands a CREATE SUBSCRIPTION step's outcome to its waiting statement.
    fn finish_subscription_connect(
        &mut self,
        slot: usize,
        failure: Option<crate::storage::SlotDropFailure>,
    ) {
        self.unbind_subscription(slot);
        self.engine.finish_subscription_connect(slot, failure);
        self.wake_io_waiters();
    }

    /// Advances DROP SUBSCRIPTION's publisher slot drop. Its outcome, success
    /// or failure, goes to the waiting statement; it is never retried here.
    fn advance_subscription_slot_drop(
        &mut self,
        slot: usize,
        readable: bool,
        writable: bool,
    ) -> std::io::Result<()> {
        let worker = &mut self.subscriptions[slot];
        let endpoint = worker
            .client
            .endpoint()
            .expect("a bound slot drop client has an endpoint");
        let establishing = worker.client.is_establishing();
        let mut result = Ok(());
        if writable {
            result = worker.client.writable();
        }
        if result.is_ok() && readable {
            result = worker.client.readable(1, |_| {
                Err(crate::pg::replication_client::ClientError::Protocol(
                    crate::pg::replication_client::FrameError::Malformed,
                ))
            });
        }
        match result {
            Err(error) => {
                let failure = slot_drop_client_failure(endpoint, &error, establishing);
                self.finish_subscription_slot_drop(slot, Some(failure));
            }
            Ok(()) if worker.client.command_complete() => {
                self.finish_subscription_slot_drop(slot, None);
            }
            Ok(()) => self.sync_subscription_interest(slot)?,
        }
        Ok(())
    }

    /// Hands a slot drop's outcome to its waiting statement.
    fn finish_subscription_slot_drop(
        &mut self,
        slot: usize,
        failure: Option<crate::storage::SlotDropFailure>,
    ) {
        self.unbind_subscription(slot);
        self.engine.finish_subscription_slot_drop(slot, failure);
        self.wake_io_waiters();
    }

    fn next_subscription_retry_timeout(&self) -> Option<Duration> {
        let now = Instant::now();
        self.subscriptions
            .iter()
            .filter_map(|worker| worker.retry_at)
            .map(|deadline| deadline.saturating_duration_since(now))
            .min()
    }

    fn advance_subscription_commits(&mut self) -> std::io::Result<()> {
        for slot in 0..self.subscriptions.len() {
            if !self.subscriptions[slot].apply.awaiting_durability() {
                continue;
            }
            let result = self.subscriptions[slot].apply.poll_commit(&mut self.engine);
            match result {
                Ok(crate::pg::subscription_apply::ApplyResult::Acknowledge {
                    flushed_lsn,
                    reply_requested,
                }) => {
                    if self.subscriptions[slot].detached_commit
                        || self.subscriptions[slot]
                            .client
                            .acknowledge(flushed_lsn, reply_requested)
                            .is_err()
                    {
                        self.unbind_subscription(slot);
                    } else {
                        self.sync_subscription_interest(slot)?;
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    log_subscription_error(self.subscriptions[slot].name, &error);
                    self.unbind_subscription(slot);
                }
            }
        }
        Ok(())
    }

    fn buffered_subscription_work(&self) -> bool {
        self.subscriptions.iter().any(|worker| {
            worker.registered
                && !worker.apply.awaiting_durability()
                && worker.client.has_buffered_frame()
        })
    }

    fn advance_subscription(
        &mut self,
        slot: usize,
        sql: bool,
        readable: bool,
        writable: bool,
    ) -> std::io::Result<()> {
        if sql {
            // Readiness reported in the poll batch that closed the SQL
            // connection belongs to that connection.
            if !self.subscriptions[slot].sql.is_bound() {
                return Ok(());
            }
            if self.subscriptions[slot].connect.is_some() {
                return self.advance_subscription_connect_sql(slot, readable, writable);
            }
            return self.advance_subscription_sql(slot, readable, writable);
        }
        let worker = &mut self.subscriptions[slot];
        // Readiness reported in the same poll batch that unbound the worker
        // (its subscription was disabled or dropped) belongs to the closed
        // connection.
        if !worker.client.is_bound() {
            return Ok(());
        }
        if worker.slot_drop {
            return self.advance_subscription_slot_drop(slot, readable, writable);
        }
        if worker.connect.is_some() {
            return self.advance_subscription_connect_slot(slot, readable, writable);
        }
        let mut failed = false;
        let mut publisher_failure = None;
        if writable && worker.client.writable().is_err() {
            failed = true;
        }
        if !failed && readable && !worker.apply.awaiting_durability() {
            let mut acknowledgement = None;
            let readable = worker.client.readable(1, |event| {
                let crate::pg::replication_client::ClientEvent::Replication(frame) = event else {
                    return Ok(());
                };
                match worker.apply.receive(&mut self.engine, frame) {
                    Ok(
                        crate::pg::subscription_apply::ApplyResult::None
                        | crate::pg::subscription_apply::ApplyResult::AwaitingDurability,
                    ) => Ok(()),
                    Ok(crate::pg::subscription_apply::ApplyResult::Acknowledge {
                        flushed_lsn,
                        reply_requested,
                    }) => {
                        acknowledgement = Some((flushed_lsn, reply_requested));
                        Ok(())
                    }
                    Err(error) => {
                        log_subscription_error(worker.name, &error);
                        Err(crate::pg::replication_client::ClientError::PublisherError)
                    }
                }
            });
            match readable {
                Ok(()) => {}
                Err(error) => {
                    log_subscription_client_error(worker.name, &error);
                    if let crate::pg::replication_client::ClientError::Publisher(error) = error {
                        publisher_failure = Some(error);
                    }
                    failed = true;
                }
            }
            if let Some((flushed_lsn, reply_requested)) = acknowledgement
                && worker
                    .client
                    .acknowledge(flushed_lsn, reply_requested)
                    .is_err()
            {
                failed = true;
            }
            if !failed
                && worker.bootstrap.stage == SubscriptionBootstrapStage::DroppingSyncSlot
                && worker.client.command_complete()
            {
                let snapshot = worker
                    .bootstrap
                    .snapshot
                    .expect("sync-slot drop retains snapshot frontier");
                let completed = worker
                    .apply
                    .finish_bootstrap(&mut self.engine, snapshot.consistent_lsn);
                if completed.is_err() {
                    failed = true;
                } else {
                    self.unbind_subscription(slot);
                    return Ok(());
                }
            }
            if !failed
                && worker.bootstrap.stage == SubscriptionBootstrapStage::AwaitingSnapshot
                && let Some(snapshot) = worker.client.slot_snapshot()
            {
                let endpoint = worker
                    .definition
                    .expect("bound subscription has a definition")
                    .endpoint;
                match worker.sql.bind_sql(endpoint.connection()) {
                    Ok(()) => {
                        if self
                            .reactor
                            .register_read(worker.sql.as_fd(), Self::subscription_token(slot, true))
                            .is_err()
                        {
                            failed = true;
                        } else {
                            worker.sql_registered = true;
                            worker.bootstrap.snapshot = Some(snapshot);
                            worker.bootstrap.stage = SubscriptionBootstrapStage::ConnectingSql;
                        }
                    }
                    Err(_) => failed = true,
                }
            }
        }
        if failed {
            let binding = self.subscriptions[slot].definition;
            let stream = binding.map(|binding| binding.stream);
            let retry = binding.is_none_or(|binding| !binding.behavior.disable_on_error);
            self.unbind_subscription(slot);
            if let (Some(stream), Some(failure)) = (stream, publisher_failure) {
                // The durable record keeps the start of the publisher's message.
                let failure = crate::storage::SubscriptionFailure {
                    sqlstate: failure.sqlstate,
                    message: crate::util::StackStr::from_str(failure.message.as_str()),
                };
                if let Err(error) = self.engine.fail_subscription(stream, failure) {
                    log_subscription_error(Some(stream.name()), &error);
                }
            }
            if retry {
                self.subscriptions[slot].retry_at =
                    Some(std::time::Instant::now() + Duration::from_secs(1));
            }
        } else {
            self.sync_subscription_interest(slot)?;
            self.sync_subscription_sql_interest(slot)?;
        }
        Ok(())
    }

    fn advance_subscription_sql(
        &mut self,
        slot: usize,
        readable: bool,
        writable: bool,
    ) -> std::io::Result<()> {
        let worker = &mut self.subscriptions[slot];
        let mut failed = writable && worker.sql.writable().is_err();
        let mut publisher_failure = None;
        let mut local_failure = None;
        let mut connected = false;
        let mut discovery_ready = false;
        let mut table_ready = false;
        if !failed && readable {
            let stage = worker.bootstrap.stage;
            let result = worker.sql.readable(usize::MAX, |event| {
                let crate::pg::replication_client::ClientEvent::Sql(event) = event else {
                    return Err(crate::pg::replication_client::ClientError::PublisherError);
                };
                match (stage, event) {
                    (
                        SubscriptionBootstrapStage::ConnectingSql,
                        crate::pg::replication_client::SqlEvent::Ready {
                            transaction_status: b'I',
                        },
                    ) => connected = true,
                    (
                        SubscriptionBootstrapStage::Discovering,
                        crate::pg::replication_client::SqlEvent::RowDescription { fields: 5 },
                    ) => {}
                    (
                        SubscriptionBootstrapStage::Discovering,
                        crate::pg::replication_client::SqlEvent::DataRow(row),
                    ) => worker.bootstrap.absorb_discovery_row(row)?,
                    (
                        SubscriptionBootstrapStage::Discovering,
                        crate::pg::replication_client::SqlEvent::CommandComplete { .. },
                    ) => {}
                    (
                        SubscriptionBootstrapStage::Discovering,
                        crate::pg::replication_client::SqlEvent::Ready {
                            transaction_status: b'T',
                        },
                    ) => discovery_ready = true,
                    (
                        SubscriptionBootstrapStage::Copying,
                        crate::pg::replication_client::SqlEvent::CopyOut {
                            fields,
                            binary,
                        },
                    ) if usize::from(fields)
                        == worker
                            .bootstrap
                            .copy_setup
                            .as_ref()
                            .expect("copying stage owns setup")
                            .n_targets
                        && binary
                            == worker
                                .definition
                                .expect("copying stage owns definition")
                                .behavior
                                .binary => {}
                    (
                        SubscriptionBootstrapStage::Copying,
                        crate::pg::replication_client::SqlEvent::CopyData(bytes),
                    ) => {
                        let binary = worker
                            .definition
                            .expect("copying stage owns definition")
                            .behavior
                            .binary;
                        if binary {
                            if !worker.bootstrap.line.append(bytes) {
                                return Err(crate::pg::replication_client::ClientError::WireFull);
                            }
                            if worker.bootstrap.binary_header_pending {
                                match crate::sql::copy::binary_header(
                                    worker.bootstrap.line.readable(),
                                ) {
                                    crate::sql::copy::BinaryHeader::Incomplete => return Ok(()),
                                    crate::sql::copy::BinaryHeader::Bad => {
                                        return Err(crate::pg::replication_client::ClientError::PublisherError);
                                    }
                                    crate::sql::copy::BinaryHeader::Done(length) => {
                                        worker.bootstrap.line.consume(length);
                                        worker.bootstrap.binary_header_pending = false;
                                    }
                                }
                            }
                            loop {
                                match crate::sql::copy::binary_frame(
                                    worker.bootstrap.line.readable(),
                                ) {
                                    crate::sql::copy::BinaryFrame::Incomplete => break,
                                    crate::sql::copy::BinaryFrame::Bad => {
                                        return Err(crate::pg::replication_client::ClientError::PublisherError);
                                    }
                                    crate::sql::copy::BinaryFrame::Trailer => {
                                        worker.bootstrap.line.consume(2);
                                        worker.bootstrap.binary_end_seen = true;
                                    }
                                    crate::sql::copy::BinaryFrame::Row(length) => {
                                        if worker.bootstrap.binary_end_seen {
                                            return Err(crate::pg::replication_client::ClientError::PublisherError);
                                        }
                                        let setup = worker
                                            .bootstrap
                                            .copy_setup
                                            .as_ref()
                                            .expect("copying stage owns setup");
                                        worker.bootstrap.copied_rows += 1;
                                        if let Err(error) = worker.apply.copy_binary_row(
                                            &mut self.engine,
                                            setup,
                                            &worker.bootstrap.line.readable()[..length],
                                            worker.bootstrap.copied_rows,
                                        ) {
                                            local_failure = Some(error);
                                            return Err(crate::pg::replication_client::ClientError::PublisherError);
                                        }
                                        worker.bootstrap.line.consume(length);
                                    }
                                }
                            }
                        } else {
                            for byte in bytes {
                                if *byte == b'\n' {
                                    let setup = worker
                                        .bootstrap
                                        .copy_setup
                                        .as_ref()
                                        .expect("copying stage owns setup");
                                    worker.bootstrap.copied_rows += 1;
                                    if let Err(error) = worker.apply.copy_line(
                                        &mut self.engine,
                                        setup,
                                        worker.bootstrap.line.readable(),
                                        worker.bootstrap.copied_rows,
                                    ) {
                                        local_failure = Some(error);
                                        return Err(crate::pg::replication_client::ClientError::PublisherError);
                                    }
                                    worker.bootstrap.line.clear();
                                } else if !worker.bootstrap.line.append(&[*byte]) {
                                    return Err(crate::pg::replication_client::ClientError::WireFull);
                                }
                            }
                        }
                    }
                    (
                        SubscriptionBootstrapStage::Copying,
                        crate::pg::replication_client::SqlEvent::CopyDone,
                    ) => {
                        let binary = worker
                            .definition
                            .expect("copying stage owns definition")
                            .behavior
                            .binary;
                        if !worker.bootstrap.line.is_empty()
                            || (binary
                                && (worker.bootstrap.binary_header_pending
                                    || !worker.bootstrap.binary_end_seen))
                        {
                            return Err(crate::pg::replication_client::ClientError::PublisherError);
                        }
                        let setup = worker
                            .bootstrap
                            .copy_setup
                            .as_ref()
                            .expect("copying stage owns setup");
                        if let Err(error) = worker.apply.finish_copy_table(&mut self.engine, setup)
                        {
                            local_failure = Some(error);
                            return Err(crate::pg::replication_client::ClientError::PublisherError);
                        }
                    }
                    (
                        SubscriptionBootstrapStage::Copying,
                        crate::pg::replication_client::SqlEvent::CommandComplete { .. },
                    ) => {}
                    (
                        SubscriptionBootstrapStage::Copying,
                        crate::pg::replication_client::SqlEvent::Ready {
                            transaction_status: b'T',
                        },
                    ) => table_ready = true,
                    _ => {
                        return Err(crate::pg::replication_client::ClientError::PublisherError);
                    }
                }
                Ok(())
            });
            if let Err(error) = &result {
                if let Some(local) = &local_failure {
                    log_subscription_error(worker.name, local);
                } else {
                    log_subscription_client_error(worker.name, error);
                }
                if let crate::pg::replication_client::ClientError::Publisher(error) = error {
                    publisher_failure = Some(*error);
                }
            }
            failed = result.is_err();
        }
        if !failed && connected {
            let binding = worker.definition.expect("bound bootstrap definition");
            let snapshot = worker.bootstrap.snapshot.expect("created slot snapshot");
            let query = subscription_discovery_query(
                snapshot,
                &binding.publications[..binding.publication_count],
            );
            match query.and_then(|query| worker.sql.query(query.as_str()).map_err(|_| ())) {
                Ok(()) => worker.bootstrap.stage = SubscriptionBootstrapStage::Discovering,
                Err(()) => failed = true,
            }
        }
        if !failed && discovery_ready {
            let copy_data = worker.definition.is_some_and(|binding| {
                matches!(
                    binding.bootstrap,
                    crate::storage::SubscriptionBootstrap::CopyExternalSlot
                        | crate::storage::SubscriptionBootstrap::CopyWithoutSlot
                        | crate::storage::SubscriptionBootstrap::Refresh { copy_data: true }
                )
            });
            let stream = worker
                .definition
                .expect("bound bootstrap definition")
                .stream;
            for table in worker.bootstrap.tables.iter_mut() {
                table.copy = copy_data
                    && !self.engine.subscription_relation_is_ready(
                        stream,
                        table.schema.as_str(),
                        table.name.as_str(),
                    );
            }
            let has_copy = worker.bootstrap.tables.iter().any(|table| table.copy);
            if let Err(error) = worker.apply.begin_bootstrap(&mut self.engine) {
                local_failure = Some(error);
                failed = true;
            } else {
                for table in worker.bootstrap.tables.iter() {
                    if let Err(error) = worker.apply.register_bootstrap_relation(
                        &mut self.engine,
                        table.schema,
                        table.name,
                    ) {
                        local_failure = Some(error);
                        failed = true;
                        break;
                    }
                }
            }
            if !failed && !has_copy {
                match self.finish_or_drop_subscription_bootstrap(slot, true) {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(()) => failed = true,
                }
            } else if !failed {
                match self.queue_subscription_copy(slot) {
                    Ok(true) => {}
                    Ok(false) => failed = true,
                    Err(error) => {
                        local_failure = Some(error);
                        failed = true;
                    }
                }
            }
        }
        if !failed && table_ready {
            let worker = &mut self.subscriptions[slot];
            worker.bootstrap.table += 1;
            worker.bootstrap.copy_setup = None;
            match self.queue_subscription_copy(slot) {
                Ok(false) => match self.finish_or_drop_subscription_bootstrap(slot, true) {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(()) => failed = true,
                },
                Ok(true) => {}
                Err(error) => {
                    local_failure = Some(error);
                    failed = true;
                }
            }
        }
        if failed {
            let binding = self.subscriptions[slot].definition;
            let stream = binding.map(|binding| binding.stream);
            let retry = binding.is_none_or(|binding| !binding.behavior.disable_on_error);
            if let Some(failure) = &local_failure {
                log_subscription_error(self.subscriptions[slot].name, failure);
            }
            self.unbind_subscription(slot);
            // The durable record keeps the start of the message, which is
            // logged whole above; no client reads it back.
            let durable_failure = local_failure
                .map(|failure| crate::storage::SubscriptionFailure {
                    sqlstate: failure.sqlstate,
                    message: crate::util::StackStr::from_str(failure.message.as_str()),
                })
                .or_else(|| {
                    publisher_failure.map(|failure| crate::storage::SubscriptionFailure {
                        sqlstate: failure.sqlstate,
                        message: crate::util::StackStr::from_str(failure.message.as_str()),
                    })
                });
            if let (Some(stream), Some(failure)) = (stream, durable_failure)
                && let Err(error) = self.engine.fail_subscription(stream, failure)
            {
                log_subscription_error(Some(stream.name()), &error);
            }
            if retry {
                self.subscriptions[slot].retry_at =
                    Some(std::time::Instant::now() + Duration::from_secs(1));
            }
        } else {
            self.sync_subscription_interest(slot)?;
            self.sync_subscription_sql_interest(slot)?;
        }
        Ok(())
    }

    /// Retries parked protocol messages after a transaction released row
    /// locks. Each connection retains its frontend message and simple-query
    /// statement index, so wakeup neither reparses client state nor replays
    /// completed commands.
    fn wake_lock_waiters(&mut self) {
        self.wake_waiters(false);
    }

    /// Retries statements after object reads, commit publication or a
    /// requested checkpoint completes. Readable client sockets do not make a pending object GET
    /// complete, so combining this with lock wakeups would spin the reactor.
    fn wake_io_waiters(&mut self) {
        self.wake_waiters(true);
    }

    fn wake_waiters(&mut self, retry_io_waiters: bool) {
        if self.stopping {
            return;
        }
        if retry_io_waiters {
            self.io_generation = self.io_generation.wrapping_add(1);
        }
        self.engine.observe_cache_capacity();
        for index in 0..self.slots.len() {
            let slot = &self.slots[index];
            let retry_io_waiters = slot.io_generation != self.io_generation;
            if !slot.transport_open()
                || slot.pending_response.is_some()
                || slot.close_requested
                || slot.terminate
                || slot.interrupted.load(Ordering::Acquire)
                || !slot
                    .conn()
                    .parked_retry_ready(&self.engine, retry_io_waiters)
            {
                continue;
            }
            let Some(workspace) = self.query_workspaces.try_acquire(index) else {
                continue;
            };
            self.dispatch_query(
                index,
                workspace,
                QueryDispatchKind::Retry { retry_io_waiters },
            );
        }
    }

    fn deliver_notifications(&mut self) {
        // Discard just the prefix seen here. A worker can append during fanout.
        let count = self.engine.visible_notification_count();
        for notification_index in 0..count {
            let notification = self.engine.notification(notification_index);
            for index in 0..self.slots.len() {
                let slot = &mut self.slots[index];
                if slot.pid == 0
                    || slot.database_oid != Some(notification.database)
                    || slot.close_requested
                    || slot.terminate
                    || !self
                        .engine
                        .is_listening(slot.pid, notification.channel.as_str())
                {
                    continue;
                }
                if !Conn::append_notification_frame(
                    &mut slot.notifications,
                    notification.pid,
                    notification.channel.as_str(),
                    notification.payload.as_str(),
                ) {
                    self.release(index);
                } else {
                    self.deliver_slot_notifications(index);
                }
            }
        }
        self.engine.discard_delivered_notifications(count);
    }

    fn deliver_slot_notifications(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        if !slot.transport_open()
            || slot.close_requested
            || slot.terminate
            || slot.notifications.is_empty()
        {
            return;
        }
        let conn = slot
            .conn
            .as_deref_mut()
            .expect("reactor owns the connection");
        while !slot.notifications.is_empty() {
            let frame = Conn::first_notification_frame(slot.notifications.readable());
            if !conn.queue_notification_frame(frame) {
                self.release(index);
                return;
            }
            slot.notifications.consume(frame.len());
        }
        self.sync_write_interest(index);
    }

    /// Reconciles a slot's registered write interest with whether it now has
    /// buffered output (mirrors the `dispatch` tail after appending bytes out of
    /// band).
    fn sync_write_interest(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        if !slot.transport_open() {
            return;
        }
        let read_desired = slot.conn().wants_read()
            && slot.pending_response.is_none()
            && !slot.close_requested
            && !slot.terminate
            && !self.query_workspaces.waiting_for(index);
        if read_desired != slot.want_read {
            let token = token_for(index as u32, slot.generation);
            match self
                .reactor
                .set_read_interest(slot.conn().stream().as_fd(), token, read_desired)
            {
                Ok(()) => slot.want_read = read_desired,
                Err(e) => {
                    log_io("set read interest", &e);
                    self.release(index);
                    return;
                }
            }
        }
        let desired = slot.conn().wants_write();
        if desired != slot.want_write {
            let token = token_for(index as u32, slot.generation);
            match self
                .reactor
                .set_write_interest(slot.conn().stream().as_fd(), token, desired)
            {
                Ok(()) => slot.want_write = desired,
                Err(e) => {
                    log_io("set write interest", &e);
                    self.release(index);
                }
            }
        }
    }

    fn release(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        slot.close_requested = true;
        if slot.running() {
            slot.interrupted.store(true, Ordering::Release);
            return;
        }
        if self
            .try_reactor_exclusive(|server| server.release_owned(index))
            .is_none()
        {
            let slot = &mut self.slots[index];
            if slot.transport_open() && (slot.want_read || slot.want_write) {
                let token = token_for(index as u32, slot.generation);
                let fd = slot.conn().stream().as_fd();
                let _ = self.reactor.set_read_interest(fd, token, false);
                let _ = self.reactor.set_write_interest(fd, token, false);
                slot.want_read = false;
                slot.want_write = false;
            }
        }
    }

    fn release_owned(&mut self, index: usize) {
        assert!(self.reactor_exclusive);
        let owner = self.slots[index].conn().execution_identity().read_owner();
        self.engine.cancel_read_owner(owner);
        self.engine.forget_statement_reads(owner);
        if self.slots[index].conn().txn.staged_commit().is_some() {
            let handoff = self.query_workspaces.cancel(index);
            let slot = &mut self.slots[index];
            if let Some(stream) = slot.conn_mut().close() {
                if let Err(error) = self.reactor.deregister(stream.as_fd()) {
                    log_io("deregister connection", &error);
                }
                drop(stream);
            }
            slot.want_read = false;
            slot.want_write = false;
            slot.pending_response = None;
            slot.detached_commit = true;
            slot.pid = 0;
            self.wake_query_workspace_handoff(handoff);
            return;
        }
        // Every transport exit reaches this choke point. Roll back here so an
        // I/O-interest failure, notification overflow, or replication close
        // cannot strand transaction state or locks.
        self.engine
            .restore_execution_identity(self.slots[index].conn().execution_identity());
        let workspace_handoff = self.query_workspaces.cancel(index);
        self.with_reactor_workspace(|server| {
            let conn = server.slots[index].conn_mut();
            conn.enter_thread();
            server.engine.rollback_txn(&mut conn.txn, &conn.guc);
            conn.stop_replication(&mut server.engine);
            conn.leave_thread();
        });
        self.engine.drop_connection(self.slots[index].conn().id());
        if let Some(role) = self.slots[index].conn().authenticated_role() {
            self.engine.release_role_connection(role);
        }
        if let Some(database) = self.slots[index].conn().authenticated_database() {
            self.engine.release_database_connection(database);
        }
        self.recycle_slot(index);
        self.wake_query_workspace_handoff(workspace_handoff);
    }

    /// Returns a slot after engine cleanup or a plain startup that never
    /// entered the engine.
    fn recycle_slot(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        if let Some(stream) = slot.conn_mut().close() {
            // Deregister while the socket is open: once it closes, its
            // number may name another owner's file.
            if let Err(error) = self.reactor.deregister(stream.as_fd()) {
                log_io("deregister connection", &error);
            }
            drop(stream);
        }
        slot.generation = slot.generation.wrapping_add(1);
        slot.want_read = false;
        slot.want_write = false;
        slot.pid = 0;
        slot.database = None;
        slot.database_oid = None;
        slot.reload_settings = false;
        slot.terminate = false;
        slot.close_requested = false;
        slot.interrupted.store(false, Ordering::Release);
        slot.notifications.clear();
        slot.pending_response = None;
        slot.detached_commit = false;
        self.free
            .push(index as u32)
            .expect("released slot cannot exceed capacity");
        self.operations_metrics.postgres_closed =
            self.operations_metrics.postgres_closed.saturating_add(1);
    }

    fn finish_detached_commits(&mut self) {
        for index in 0..self.slots.len() {
            if !self.slots[index].detached_commit {
                continue;
            }
            let identity = self.slots[index].conn().execution_identity();
            self.engine.restore_execution_identity(identity);
            let conn = self.slots[index].conn_mut();
            conn.enter_thread();
            let finished = self
                .engine
                .finish_pending_transaction(&mut conn.txn, &conn.guc);
            conn.leave_thread();
            match finished {
                Ok(()) => self.release(index),
                Err(error) if error.sqlstate == crate::sql::eval::sqlstate::INTERNAL_IO_WAIT => {}
                Err(error) => {
                    self.durability_ready = false;
                    crate::logging::error_args(
                        "detached_commit_completion_failed",
                        format_args!("{}: {}", error.sqlstate, error.message.as_str()),
                    );
                }
            }
        }
    }

    fn pump_replication_streams(&mut self) {
        for index in 0..self.slots.len() {
            if !self.slots[index].transport_open() {
                continue;
            }
            let conn = self.slots[index].conn_mut();
            conn.enter_thread();
            let after = conn.pump_replication(&mut self.engine);
            conn.leave_thread();
            match after {
                After::Continue => self.sync_write_interest(index),
                After::Close => self.release(index),
            }
        }
    }

    fn accept_operations_pending(&mut self) {
        loop {
            let accepted = {
                let Some(listener) = &self.operations_listener else {
                    return;
                };
                listener.accept()
            };
            match accepted {
                Ok((stream, _)) => self.admit_operations(stream),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => {
                    log_io("accept operational connection", &error);
                    return;
                }
            }
        }
    }

    fn admit_operations(&mut self, mut stream: TcpStream) {
        if let Err(error) = stream.set_nonblocking(true) {
            log_io("set operational connection nonblocking", &error);
            return;
        }
        if let Err(error) = stream.set_nodelay(true) {
            log_io("set operational connection nodelay", &error);
            return;
        }
        let Some(index) = self.operations_free.pop() else {
            let _ = stream.write(
                b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            self.operations_metrics.http_errors =
                self.operations_metrics.http_errors.saturating_add(1);
            return;
        };
        let slot = &mut self.operations_slots[index as usize];
        slot.request.clear();
        slot.response.clear();
        let stream = slot.stream.insert(stream);
        if let Err(error) = self
            .reactor
            .register_read(stream.as_fd(), Self::operations_token(index as usize))
        {
            log_io("register operational connection", &error);
            self.release_operations(index as usize);
        }
    }

    fn dispatch_operations(&mut self, index: usize, readable: bool, writable: bool) {
        if index >= self.operations_slots.len() || self.operations_slots[index].stream.is_none() {
            return;
        }
        if readable && self.operations_slots[index].response.is_empty() {
            if self.operations_slots[index].writer_probe.is_some() {
                let mut extra = [0u8; 1];
                let read = self.operations_slots[index]
                    .stream
                    .as_mut()
                    .expect("open operational slot")
                    .read(&mut extra);
                match read {
                    Ok(0) => {
                        // A complete HTTP request may half-close its send side.
                        let stream = self.operations_slots[index]
                            .stream
                            .as_ref()
                            .expect("open operational slot");
                        if let Err(error) = self.reactor.set_read_interest(
                            stream.as_fd(),
                            Self::operations_token(index),
                            false,
                        ) {
                            log_io("suspend operational request reads", &error);
                            self.release_operations(index);
                        }
                    }
                    Ok(_) => self.queue_operations_error(index, 400, "unexpected request data\n"),
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(_) => self.release_operations(index),
                }
            } else {
                self.read_operations(index);
            }
        }
        if writable
            && index < self.operations_slots.len()
            && self.operations_slots[index].stream.is_some()
            && !self.operations_slots[index].response.is_empty()
        {
            self.write_operations(index);
        }
    }

    fn read_operations(&mut self, index: usize) {
        let read = {
            let slot = &mut self.operations_slots[index];
            if slot.request.writable().is_empty() {
                self.queue_operations_error(index, 431, "request headers exceed 2048 bytes\n");
                return;
            }
            let stream = slot.stream.as_mut().expect("open operational slot");
            stream.read(slot.request.writable())
        };
        match read {
            Ok(0) => self.release_operations(index),
            Ok(bytes) => {
                self.operations_slots[index].request.advance(bytes);
                match parse_operations_request(self.operations_slots[index].request.readable()) {
                    Ok(Some(endpoint)) => self.answer_operations(index, endpoint),
                    Ok(None) => {
                        if self.operations_slots[index].request.len()
                            == self.operations_slots[index].request.capacity()
                        {
                            self.queue_operations_error(
                                index,
                                431,
                                "request headers exceed 2048 bytes\n",
                            );
                        }
                    }
                    Err(HttpRequestError::Method) => {
                        self.queue_operations_error(index, 405, "only GET is supported\n")
                    }
                    Err(HttpRequestError::Target) => {
                        self.queue_operations_error(index, 404, "unknown operational endpoint\n")
                    }
                    Err(HttpRequestError::Syntax) => {
                        self.queue_operations_error(index, 400, "malformed HTTP request\n")
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                log_io("read operational request", &error);
                self.release_operations(index);
            }
        }
    }

    fn answer_operations(&mut self, index: usize, endpoint: OperationsEndpoint) {
        self.operations_metrics.http_requests =
            self.operations_metrics.http_requests.saturating_add(1);
        if matches!(
            endpoint,
            OperationsEndpoint::Ready | OperationsEndpoint::Metrics
        ) && self.engine.maintenance().checkpoint_enabled()
        {
            self.operations_slots[index].writer_probe = Some(OperationsProbe {
                endpoint,
                ticket: None,
            });
            self.advance_operations_probes();
            return;
        }
        self.answer_operations_after_probe(index, endpoint);
    }

    fn answer_operations_after_probe(&mut self, index: usize, endpoint: OperationsEndpoint) {
        match endpoint {
            OperationsEndpoint::Live => {
                self.queue_operations_response(
                    index,
                    200,
                    "application/json",
                    "{\"status\":\"live\"}\n",
                );
            }
            OperationsEndpoint::Ready => {
                if self.ready() {
                    self.queue_operations_response(
                        index,
                        200,
                        "application/json",
                        "{\"status\":\"ready\"}\n",
                    );
                } else {
                    self.operations_metrics.http_errors =
                        self.operations_metrics.http_errors.saturating_add(1);
                    let body = if !self.credentials_ready {
                        "{\"status\":\"not_ready\",\"reason\":\"object_store_credentials_unavailable\"}\n"
                    } else {
                        "{\"status\":\"not_ready\",\"reason\":\"durable_progress_unavailable\"}\n"
                    };
                    self.queue_operations_response(index, 503, "application/json", body);
                }
            }
            OperationsEndpoint::Metrics => {
                let mut body = crate::util::StackStr::<METRICS_BODY_BYTES>::new();
                self.render_metrics(&mut body);
                if body.is_truncated() {
                    self.queue_operations_error(index, 500, "metrics response exceeded capacity\n");
                } else {
                    self.queue_operations_response(
                        index,
                        200,
                        "text/plain; version=0.0.4; charset=utf-8",
                        body.as_str(),
                    );
                }
            }
            OperationsEndpoint::Capacity => {
                let mut body = crate::util::StackStr::<4096>::new();
                self.render_capacity(&mut body);
                if body.is_truncated() {
                    self.queue_operations_error(
                        index,
                        500,
                        "capacity response exceeded capacity\n",
                    );
                } else {
                    self.queue_operations_response(index, 200, "application/json", body.as_str());
                }
            }
        }
    }

    fn ready(&self) -> bool {
        self.durability_ready && self.ownership_ready && self.credentials_ready
    }

    /// Applies `SIGHUP` or `pg_reload_conf()`: rereads `sql_workers` from
    /// the configuration file and the object-store credential file.
    fn reload_configuration(&mut self) {
        self.reload_sql_workers();
        self.reload_object_store_credentials();
    }

    /// Changes who may claim the next dispatch. A retiring worker finishes
    /// the step it already claimed and an added worker can claim queued work.
    fn reload_sql_workers(&mut self) {
        if self.config_file.is_empty() {
            return;
        }
        match crate::config::reread_worker_settings(self.config_file.as_str(), self.workers.max()) {
            Ok(reload) => {
                if reload.max_sql_workers_changed {
                    crate::logging::info(
                        "configuration_reload",
                        "parameter \"max_sql_workers\" cannot be changed without restarting the server",
                    );
                }
                let previous = self.workers.active();
                self.workers.set_active(reload.sql_workers);
                self.engine.set_sql_workers(reload.sql_workers);
                self.operations_metrics.sql_workers_reload_successes = self
                    .operations_metrics
                    .sql_workers_reload_successes
                    .saturating_add(1);
                if previous != reload.sql_workers {
                    crate::logging::info_args(
                        "sql_workers_changed",
                        format_args!(
                            "sql_workers changed from {previous} to {}",
                            reload.sql_workers
                        ),
                    );
                }
            }
            Err(error) => {
                self.operations_metrics.sql_workers_reload_failures = self
                    .operations_metrics
                    .sql_workers_reload_failures
                    .saturating_add(1);
                crate::logging::error_args(
                    "sql_workers_reload_failed",
                    format_args!("{error}; sql_workers stays {}", self.workers.active()),
                );
            }
        }
    }

    fn reload_object_store_credentials(&mut self) {
        if self.credentials_file.is_empty() {
            return;
        }
        if self.credential_reload_pending {
            self.credential_reload_queued = true;
            return;
        }
        let credentials =
            match crate::object_store::load_credentials_file(self.credentials_file.as_str()) {
                Ok(credentials) => credentials,
                Err(error) => {
                    self.credentials_ready = false;
                    self.operations_metrics.credential_reload_failures = self
                        .operations_metrics
                        .credential_reload_failures
                        .saturating_add(1);
                    crate::logging::error_args(
                        "object_store_credentials_reload_failed",
                        format_args!("{error}"),
                    );
                    return;
                }
            };
        let begun = self
            .engine
            .maintenance()
            .begin_object_store_credential_reload(credentials);
        match begun {
            Ok(()) => self.credential_reload_pending = true,
            Err(_) => self.record_credential_reload_failure(),
        }
    }

    fn advance_object_store_credential_reload(&mut self) {
        if !self.credential_reload_pending {
            return;
        }
        let step = self
            .engine
            .maintenance()
            .advance_object_store_credential_reload();
        match step {
            Ok(crate::checkpoint::CredentialReloadStep::Pending) => {}
            Ok(crate::checkpoint::CredentialReloadStep::Installed) => {
                self.credential_reload_pending = false;
                self.reload_queued_credentials();
                self.credentials_ready = true;
                self.ownership_ready = true;
                self.operations_metrics.credential_reload_successes = self
                    .operations_metrics
                    .credential_reload_successes
                    .saturating_add(1);
                crate::logging::info(
                    "object_store_credentials_reloaded",
                    "object-store credentials validated and installed",
                );
                self.advance_operations_probes();
            }
            Err(_) => {
                self.credential_reload_pending = false;
                self.record_credential_reload_failure();
                self.reload_queued_credentials();
            }
        }
    }

    /// Starts the credential reload that waited for the previous one.
    fn reload_queued_credentials(&mut self) {
        if core::mem::take(&mut self.credential_reload_queued) {
            self.reload_object_store_credentials();
        }
    }

    fn record_credential_reload_failure(&mut self) {
        self.credentials_ready = false;
        self.operations_metrics.credential_reload_failures = self
            .operations_metrics
            .credential_reload_failures
            .saturating_add(1);
        crate::logging::error(
            "object_store_credentials_reload_failed",
            "candidate failed writer-fence validation; installed credentials retained",
        );
    }

    fn advance_operations_probes(&mut self) {
        for index in 0..self.operations_slots.len() {
            let Some(OperationsProbe {
                endpoint,
                ticket: Some(ticket),
            }) = self.operations_slots[index].writer_probe
            else {
                continue;
            };
            let taken = self
                .engine
                .maintenance()
                .writer_probe()
                .expect("reserved writer probe")
                .take(ticket);
            if let Some(result) = taken {
                self.operations_slots[index].writer_probe = None;

                self.ownership_ready = result.is_ok();
                if let Err(error) = result {
                    crate::logging::error_args(
                        "writer_probe_failed",
                        format_args!("{}: {}", error.sqlstate, error.message.as_str()),
                    );
                }
                self.answer_operations_after_probe(index, endpoint);
            }
        }
        for index in 0..self.operations_slots.len() {
            let Some(waiting) = self.operations_slots[index].writer_probe else {
                continue;
            };
            if waiting.ticket.is_some() {
                continue;
            }
            let requested = self
                .engine
                .maintenance()
                .writer_probe()
                .expect("reserved writer probe")
                .request(index);
            match requested {
                Ok(ticket) => {
                    self.operations_slots[index].writer_probe =
                        Some(OperationsProbe { ticket, ..waiting });
                }
                Err(error) => {
                    self.operations_slots[index].writer_probe = None;
                    self.ownership_ready = false;
                    crate::logging::error_args(
                        "writer_probe_failed",
                        format_args!("{}: {}", error.sqlstate, error.message.as_str()),
                    );
                    self.answer_operations_after_probe(index, waiting.endpoint);
                }
            }
        }
    }

    fn cancel_operations_probe(&mut self, index: usize) {
        if let Some(OperationsProbe {
            ticket: Some(ticket),
            ..
        }) = self.operations_slots[index].writer_probe.take()
        {
            self.engine
                .maintenance()
                .writer_probe()
                .expect("reserved writer probe")
                .cancel(ticket);
        }
    }

    fn render_metrics(&mut self, out: &mut crate::util::StackStr<METRICS_BODY_BYTES>) {
        use core::fmt::Write as _;
        let snapshot = self.engine.operational_snapshot();
        let postgres_active = self.capacity_limits.postgres_connections - self.free.len();
        let operations_active =
            self.capacity_limits.operations_connections - self.operations_free.len();
        let ready = u8::from(self.ready());
        let pending = u8::from(snapshot.checkpoint_pending);
        let io = snapshot.block_io;
        let _ = write!(
            out,
            "# HELP pos3ql_up Whether the process event loop is serving requests.\n\
# TYPE pos3ql_up gauge\n\
pos3ql_up 1\n\
# HELP pos3ql_ready Whether the process can acknowledge durable work.\n\
# TYPE pos3ql_ready gauge\n\
pos3ql_ready {ready}\n\
# TYPE pos3ql_lsn gauge\n\
pos3ql_lsn {}\n\
# TYPE pos3ql_postgres_connections gauge\n\
pos3ql_postgres_connections {postgres_active}\n\
# TYPE pos3ql_postgres_connection_capacity gauge\n\
pos3ql_postgres_connection_capacity {}\n\
# TYPE pos3ql_query_workspace_capacity gauge\n\
pos3ql_query_workspace_capacity {}\n\
# TYPE pos3ql_query_workspaces_active gauge\n\
pos3ql_query_workspaces_active {}\n\
# TYPE pos3ql_query_workspace_waiters gauge\n\
pos3ql_query_workspace_waiters {}\n\
# TYPE pos3ql_foreign_session_capacity gauge\n\
pos3ql_foreign_session_capacity {}\n\
# TYPE pos3ql_foreign_sessions_used gauge\n\
pos3ql_foreign_sessions_used {}\n\
# TYPE pos3ql_operational_connections gauge\n\
pos3ql_operational_connections {operations_active}\n\
# TYPE pos3ql_postgres_connections_accepted_total counter\n\
pos3ql_postgres_connections_accepted_total {}\n\
# TYPE pos3ql_postgres_connections_refused_total counter\n\
pos3ql_postgres_connections_refused_total {}\n\
# TYPE pos3ql_postgres_connections_closed_total counter\n\
pos3ql_postgres_connections_closed_total {}\n\
# TYPE pos3ql_operational_http_requests_total counter\n\
pos3ql_operational_http_requests_total {}\n\
# TYPE pos3ql_operational_http_errors_total counter\n\
pos3ql_operational_http_errors_total {}\n\
# TYPE pos3ql_object_store_credential_reload_successes_total counter\n\
pos3ql_object_store_credential_reload_successes_total {}\n\
# TYPE pos3ql_object_store_credential_reload_failures_total counter\n\
pos3ql_object_store_credential_reload_failures_total {}\n\
# TYPE pos3ql_wal_used_bytes gauge\n\
pos3ql_wal_used_bytes {}\n\
# TYPE pos3ql_core_memory_budget_bytes gauge\n\
pos3ql_core_memory_budget_bytes {}\n\
# TYPE pos3ql_tls_memory_budget_bytes gauge\n\
pos3ql_tls_memory_budget_bytes {}\n\
# TYPE pos3ql_wal_capacity_bytes gauge\n\
pos3ql_wal_capacity_bytes {}\n\
# TYPE pos3ql_row_heap_used_bytes gauge\n\
pos3ql_row_heap_used_bytes {}\n\
# TYPE pos3ql_row_heap_capacity_bytes gauge\n\
pos3ql_row_heap_capacity_bytes {}\n\
# TYPE pos3ql_checkpoint_pending gauge\n\
pos3ql_checkpoint_pending {pending}\n\
# TYPE pos3ql_block_cache_hits_total counter\n\
pos3ql_block_cache_hits_total {}\n\
# TYPE pos3ql_block_cache_misses_total counter\n\
pos3ql_block_cache_misses_total {}\n\
# TYPE pos3ql_disk_cache_hits_total counter\n\
pos3ql_disk_cache_hits_total {}\n\
# TYPE pos3ql_disk_cache_misses_total counter\n\
pos3ql_disk_cache_misses_total {}\n\
# TYPE pos3ql_block_object_gets_total counter\n\
pos3ql_block_object_gets_total {}\n\
# TYPE pos3ql_block_object_puts_total counter\n\
pos3ql_block_object_puts_total {}\n\
# TYPE pos3ql_block_object_read_bytes_total counter\n\
pos3ql_block_object_read_bytes_total {}\n\
# TYPE pos3ql_block_object_read_seconds_total counter\n\
pos3ql_block_object_read_seconds_total {:.6}\n\
# TYPE pos3ql_block_object_prefetch_saturated_total counter\n\
pos3ql_block_object_prefetch_saturated_total {}\n",
            snapshot.lsn,
            self.capacity_limits.postgres_connections,
            self.capacity_limits.query_workspace_slots,
            self.query_workspaces.used(),
            self.query_workspaces.waiting(),
            self.capacity_limits.foreign_sessions,
            snapshot.foreign_sessions_used,
            self.operations_metrics.postgres_accepted,
            self.operations_metrics.postgres_refused,
            self.operations_metrics.postgres_closed,
            self.operations_metrics.http_requests,
            self.operations_metrics.http_errors,
            self.operations_metrics.credential_reload_successes,
            self.operations_metrics.credential_reload_failures,
            snapshot.wal_used_bytes,
            self.memory_reserved_bytes,
            self.capacity_limits.tls_budget_bytes,
            snapshot.wal_capacity_bytes,
            snapshot.row_heap_used_bytes,
            snapshot.row_heap_capacity_bytes,
            io.ram_hits,
            io.ram_misses,
            io.disk_hits,
            io.disk_misses,
            io.object_gets,
            io.object_puts,
            io.object_read_bytes,
            io.object_read_micros as f64 / 1_000_000.0,
            io.object_prefetch_saturated,
        );
        self.render_worker_metrics(out);
        let _ = crate::object_store::traffic::render(out);
        let streams = self.engine.result_stream_metrics();
        let _ = write!(
            out,
            "# HELP pos3ql_result_streams_total Large results that resumed row by row as their client read.\n\
# TYPE pos3ql_result_streams_total counter\n\
pos3ql_result_streams_total {}\n\
# HELP pos3ql_result_stream_spooled_total Large results queued in the result spool instead, by reason.\n\
# TYPE pos3ql_result_stream_spooled_total counter\n\
pos3ql_result_stream_spooled_total{{reason=\"shape\"}} {}\n\
pos3ql_result_stream_spooled_total{{reason=\"capacity\"}} {}\n\
pos3ql_result_stream_spooled_total{{reason=\"effects\"}} {}\n",
            streams.opened,
            streams.spooled_shape,
            streams.spooled_capacity,
            streams.spooled_effects,
        );
    }

    fn render_worker_metrics(&self, out: &mut crate::util::StackStr<METRICS_BODY_BYTES>) {
        use core::fmt::Write as _;
        let parked = (0..self.workers.max())
            .filter(|&index| self.workers.sample(index).parked)
            .count();
        let _ = write!(
            out,
            "# HELP pos3ql_sql_workers_max SQL CPU worker threads started (max_sql_workers).\n\
# TYPE pos3ql_sql_workers_max gauge\n\
pos3ql_sql_workers_max {}\n\
# HELP pos3ql_sql_workers SQL CPU workers that take statement steps (sql_workers).\n\
# TYPE pos3ql_sql_workers gauge\n\
pos3ql_sql_workers {}\n\
# HELP pos3ql_sql_workers_parked SQL CPU worker threads waiting for work.\n\
# TYPE pos3ql_sql_workers_parked gauge\n\
pos3ql_sql_workers_parked {parked}\n\
# TYPE pos3ql_sql_workers_reload_successes_total counter\n\
pos3ql_sql_workers_reload_successes_total {}\n\
# TYPE pos3ql_sql_workers_reload_failures_total counter\n\
pos3ql_sql_workers_reload_failures_total {}\n\
# HELP pos3ql_sql_worker_busy_seconds_total Time each SQL worker spent running steps.\n\
# TYPE pos3ql_sql_worker_busy_seconds_total counter\n",
            self.workers.max(),
            self.workers.active(),
            self.operations_metrics.sql_workers_reload_successes,
            self.operations_metrics.sql_workers_reload_failures,
        );
        for index in 0..self.workers.max() {
            let sample = self.workers.sample(index);
            let _ = writeln!(
                out,
                "pos3ql_sql_worker_busy_seconds_total{{worker=\"{index}\"}} {:.6}",
                sample.busy_nanoseconds as f64 / 1_000_000_000.0
            );
        }
        let _ = write!(
            out,
            "# HELP pos3ql_sql_worker_steps_total Statement steps each SQL worker ran.\n\
# TYPE pos3ql_sql_worker_steps_total counter\n"
        );
        for index in 0..self.workers.max() {
            let _ = writeln!(
                out,
                "pos3ql_sql_worker_steps_total{{worker=\"{index}\"}} {}",
                self.workers.sample(index).steps
            );
        }
        let _ = write!(
            out,
            "# HELP pos3ql_sql_worker_shared_steps_total Statement steps each SQL worker ran beside other steps.\n\
# TYPE pos3ql_sql_worker_shared_steps_total counter\n"
        );
        for index in 0..self.workers.max() {
            let _ = writeln!(
                out,
                "pos3ql_sql_worker_shared_steps_total{{worker=\"{index}\"}} {}",
                self.workers.sample(index).shared_steps
            );
        }
    }

    fn render_capacity(&mut self, out: &mut crate::util::StackStr<4096>) {
        use core::fmt::Write as _;
        let snapshot = self.engine.operational_snapshot();
        let limits = self.capacity_limits;
        let postgres_used = limits.postgres_connections - self.free.len();
        let operations_used = limits.operations_connections - self.operations_free.len();
        let _ = writeln!(
            out,
            "{{\"memory\":{{\"core_budget_bytes\":{},\"tls_budget_bytes\":{}}},\"postgres_connections\":{{\"used\":{postgres_used},\"limit\":{}}},\"query_workspace_slots\":{{\"used\":{},\"waiting\":{},\"limit\":{}}},\"foreign_sessions\":{{\"used\":{},\"limit\":{}}},\"operational_connections\":{{\"used\":{operations_used},\"limit\":{}}},\"wal_bytes\":{{\"used\":{},\"limit\":{}}},\"row_heap_bytes\":{{\"used\":{},\"limit\":{}}},\"cache_bytes\":{{\"memory_limit\":{},\"disk_limit\":{}}},\"temporary_spill_bytes\":{{\"limit\":{}}},\"catalog_limits\":{{\"tables\":{},\"indexes\":{},\"databases\":{},\"schemas\":{},\"roles\":{}}},\"prepared_transaction_limit\":{},\"replication_slot_limit\":{},\"subscription_limit\":{},\"object_store\":{},\"credential_rotation\":{}}}",
            self.memory_reserved_bytes,
            limits.tls_budget_bytes,
            limits.postgres_connections,
            self.query_workspaces.used(),
            self.query_workspaces.waiting(),
            limits.query_workspace_slots,
            snapshot.foreign_sessions_used,
            limits.foreign_sessions,
            limits.operations_connections,
            snapshot.wal_used_bytes,
            snapshot.wal_capacity_bytes,
            snapshot.row_heap_used_bytes,
            snapshot.row_heap_capacity_bytes,
            limits.block_cache_bytes,
            limits.disk_cache_bytes,
            limits.temporary_spill_bytes,
            limits.tables,
            limits.indexes,
            limits.databases,
            limits.schemas,
            limits.roles,
            limits.prepared_transactions,
            limits.replication_slots,
            limits.subscriptions,
            limits.object_store,
            limits.credential_rotation,
        );
    }

    fn queue_operations_error(&mut self, index: usize, status: u16, message: &str) {
        self.operations_metrics.http_requests =
            self.operations_metrics.http_requests.saturating_add(1);
        self.operations_metrics.http_errors = self.operations_metrics.http_errors.saturating_add(1);
        self.queue_operations_response(index, status, "text/plain; charset=utf-8", message);
    }

    fn queue_operations_response(
        &mut self,
        index: usize,
        status: u16,
        content_type: &str,
        body: &str,
    ) {
        use core::fmt::Write as _;
        self.cancel_operations_probe(index);
        let reason = match status {
            200 => "OK",
            400 => "Bad Request",
            404 => "Not Found",
            405 => "Method Not Allowed",
            431 => "Request Header Fields Too Large",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            _ => "Error",
        };
        let slot = &mut self.operations_slots[index];
        slot.request.clear();
        slot.response.clear();
        let rendered = write!(
            slot.response,
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        )
        .is_ok();
        if !rendered {
            slot.response.clear();
            let _ = slot.response.append(
                b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
        }
        let fd = slot.stream.as_ref().expect("open operational slot").as_fd();
        let token = Self::operations_token(index);
        if let Err(error) = self
            .reactor
            .set_read_interest(fd, token, false)
            .and_then(|()| self.reactor.set_write_interest(fd, token, true))
        {
            log_io("set operational response interest", &error);
            self.release_operations(index);
        }
    }

    fn write_operations(&mut self, index: usize) {
        let written = {
            let slot = &mut self.operations_slots[index];
            let stream = slot.stream.as_mut().expect("open operational slot");
            stream.write(slot.response.readable())
        };
        match written {
            Ok(0) => self.release_operations(index),
            Ok(bytes) => {
                self.operations_slots[index].response.consume(bytes);
                if self.operations_slots[index].response.is_empty() {
                    self.release_operations(index);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                log_io("write operational response", &error);
                self.release_operations(index);
            }
        }
    }

    fn release_operations(&mut self, index: usize) {
        self.cancel_operations_probe(index);
        let slot = &mut self.operations_slots[index];
        if let Some(stream) = slot.stream.take()
            && let Err(error) = self.reactor.deregister(stream.as_fd())
        {
            log_io("deregister operational connection", &error);
        }
        slot.request.clear();
        slot.response.clear();
        self.operations_free
            .push(index as u32)
            .expect("released operational slot cannot exceed capacity");
    }

    fn operations_slot(&self, token: u64) -> Option<usize> {
        let slot = token.checked_sub(OPERATIONS_TOKEN_BASE)? as usize;
        (slot < self.operations_slots.len()).then_some(slot)
    }

    fn operations_token(slot: usize) -> u64 {
        OPERATIONS_TOKEN_BASE + slot as u64
    }

    /// Whether `token` names a client connection: every token the event
    /// loop does not route elsewhere.
    fn client_token(&self, token: u64) -> bool {
        token != SHUTDOWN_TOKEN
            && token != LISTENER_TOKEN
            && token != OPERATIONS_LISTENER_TOKEN
            && token != WRITER_PROBE_TOKEN
            && self.block_slot(token).is_none()
            && self.background_io_slot(token).is_none()
            && self.subscription_slot(token).is_none()
            && self.operations_slot(token).is_none()
    }

    pub fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.listener.local_addr()
    }

    pub fn operations_local_addr(&self) -> Option<std::io::Result<std::net::SocketAddr>> {
        self.operations_listener
            .as_ref()
            .map(TcpListener::local_addr)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OperationsEndpoint {
    Live,
    Ready,
    Metrics,
    Capacity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HttpRequestError {
    Method,
    Target,
    Syntax,
}

fn parse_operations_request(
    request: &[u8],
) -> Result<Option<OperationsEndpoint>, HttpRequestError> {
    if !request.windows(4).any(|window| window == b"\r\n\r\n") {
        return Ok(None);
    }
    let line_end = request
        .windows(2)
        .position(|window| window == b"\r\n")
        .ok_or(HttpRequestError::Syntax)?;
    let mut fields = request[..line_end].split(|byte| *byte == b' ');
    let method = fields.next().ok_or(HttpRequestError::Syntax)?;
    let target = fields.next().ok_or(HttpRequestError::Syntax)?;
    let version = fields.next().ok_or(HttpRequestError::Syntax)?;
    if fields.next().is_some() || !matches!(version, b"HTTP/1.0" | b"HTTP/1.1") {
        return Err(HttpRequestError::Syntax);
    }
    if method != b"GET" {
        return Err(HttpRequestError::Method);
    }
    match target {
        b"/healthz" | b"/livez" => Ok(Some(OperationsEndpoint::Live)),
        b"/readyz" => Ok(Some(OperationsEndpoint::Ready)),
        b"/metrics" => Ok(Some(OperationsEndpoint::Metrics)),
        b"/capacity" => Ok(Some(OperationsEndpoint::Capacity)),
        _ => Err(HttpRequestError::Target),
    }
}

/// Queue the terminal response while an irreversible publication keeps its owner.
fn terminate_connection_by_administrator(engine: &mut Engine, connection: &mut Conn) -> bool {
    engine.restore_execution_identity(connection.execution_identity());
    if connection.txn.staged_commit().is_none() {
        engine.rollback_txn(&mut connection.txn, &connection.guc);
    }
    connection.terminate_by_administrator()
}

/// Binds a TCP listener whose address can immediately be reused after an
/// ungraceful server exit. This is required for crash recovery: the previous
/// process may leave completed connections in TCP's closing states.
fn bind_listener(address: &str) -> std::io::Result<TcpListener> {
    let mut last_error = None;
    for socket_address in address.to_socket_addrs()? {
        match bind_socket_address(socket_address) {
            Ok(listener) => return Ok(listener),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "listen address resolved to no socket addresses",
        )
    }))
}

fn bind_socket_address(address: SocketAddr) -> std::io::Result<TcpListener> {
    let domain = match address {
        SocketAddr::V4(_) => libc::AF_INET,
        SocketAddr::V6(_) => libc::AF_INET6,
    };
    let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let result = (|| {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let enabled: libc::c_int = 1;
        let option_result = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                (&enabled as *const libc::c_int).cast(),
                std::mem::size_of_val(&enabled) as libc::socklen_t,
            )
        };
        if option_result != 0 {
            return Err(std::io::Error::last_os_error());
        }

        let bind_result = match address {
            SocketAddr::V4(address) => {
                #[cfg(target_os = "linux")]
                let socket_address = libc::sockaddr_in {
                    sin_family: libc::AF_INET as libc::sa_family_t,
                    sin_port: address.port().to_be(),
                    sin_addr: libc::in_addr {
                        s_addr: u32::from_ne_bytes(address.ip().octets()),
                    },
                    sin_zero: [0; 8],
                };
                #[cfg(not(target_os = "linux"))]
                let socket_address = libc::sockaddr_in {
                    sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
                    sin_family: libc::AF_INET as u8,
                    sin_port: address.port().to_be(),
                    sin_addr: libc::in_addr {
                        s_addr: u32::from_ne_bytes(address.ip().octets()),
                    },
                    sin_zero: [0; 8],
                };
                unsafe {
                    libc::bind(
                        fd,
                        (&socket_address as *const libc::sockaddr_in).cast(),
                        std::mem::size_of_val(&socket_address) as libc::socklen_t,
                    )
                }
            }
            SocketAddr::V6(address) => {
                #[cfg(target_os = "linux")]
                let socket_address = libc::sockaddr_in6 {
                    sin6_family: libc::AF_INET6 as libc::sa_family_t,
                    sin6_port: address.port().to_be(),
                    sin6_flowinfo: address.flowinfo(),
                    sin6_addr: libc::in6_addr {
                        s6_addr: address.ip().octets(),
                    },
                    sin6_scope_id: address.scope_id(),
                };
                #[cfg(not(target_os = "linux"))]
                let socket_address = libc::sockaddr_in6 {
                    sin6_len: std::mem::size_of::<libc::sockaddr_in6>() as u8,
                    sin6_family: libc::AF_INET6 as u8,
                    sin6_port: address.port().to_be(),
                    sin6_flowinfo: address.flowinfo(),
                    sin6_addr: libc::in6_addr {
                        s6_addr: address.ip().octets(),
                    },
                    sin6_scope_id: address.scope_id(),
                };
                unsafe {
                    libc::bind(
                        fd,
                        (&socket_address as *const libc::sockaddr_in6).cast(),
                        std::mem::size_of_val(&socket_address) as libc::socklen_t,
                    )
                }
            }
        };
        if bind_result != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if unsafe { libc::listen(fd, libc::SOMAXCONN) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { TcpListener::from_raw_fd(fd) })
    })();
    if result.is_err() {
        unsafe {
            libc::close(fd);
        }
    }
    result
}

/// Allocation-free stderr write for the post-freeze shutdown path.
fn stderr_line(msg: &[u8]) {
    let message = core::str::from_utf8(msg).unwrap_or("invalid UTF-8 log message");
    crate::logging::info("server", message.trim_end());
}

/// The credential file a configuration reload rereads. Local-only durability
/// never reads it, so a reload there must not either: an absent file would
/// mark the server unready.
fn reloadable_credentials_file(
    config: &Config,
) -> crate::util::StackStr<{ crate::object_store::CREDENTIAL_FILE_BYTES }> {
    if config.object_store_on {
        crate::util::StackStr::from_str(&config.object_store_credentials_file)
    } else {
        crate::util::StackStr::new()
    }
}

fn token_for(index: u32, generation: u32) -> u64 {
    (u64::from(generation) << 32) | u64::from(index)
}

/// Post-freeze-safe logging: io::Error's Display allocates (strerror into a
/// String), so only the kind and raw code are printed.
fn log_io(context: &str, e: &std::io::Error) {
    use core::fmt::Write as _;
    let mut message = crate::util::StackStr::<256>::new();
    let _ = writeln!(
        message,
        "{context}: kind={:?} os_error={:?}",
        e.kind(),
        e.raw_os_error()
    );
    crate::logging::error("io", message.as_str().trim_end());
}

fn log_subscription_error(
    name: Option<crate::storage::SqlName>,
    error: &crate::sql::eval::SqlError,
) {
    use core::fmt::Write as _;
    let mut message = crate::util::StackStr::<512>::new();
    let _ = writeln!(
        message,
        "subscription {} apply failed [{}]: {}",
        name.as_ref().map_or("<unknown>", |name| name.as_str()),
        error.sqlstate,
        error.message.as_str()
    );
    crate::logging::error("subscription_apply", message.as_str().trim_end());
}

fn slot_drop_message(
    connect: bool,
    message: core::fmt::Arguments<'_>,
) -> crate::storage::SlotDropFailure {
    use core::fmt::Write as _;
    let mut text = crate::util::StackStr::<512>::new();
    let _ = text.write_fmt(message);
    crate::storage::SlotDropFailure {
        connect,
        message: text,
    }
}

/// libpq's text for a failed slot drop: a failure before the connection was
/// ready is a connection failure, and the server's error is printed with its
/// severity, as `PQerrorMessage` does.
fn slot_drop_client_failure(
    endpoint: crate::pg::replication_client::ConnectionInfo,
    error: &crate::pg::replication_client::ClientError,
    establishing: bool,
) -> crate::storage::SlotDropFailure {
    use crate::pg::replication_client::ClientError;
    use crate::sql::foreign::ConnectFailure;
    use core::fmt::Write as _;
    let mut text = crate::util::StackStr::<512>::new();
    if establishing {
        let failure = match error {
            ClientError::Io(error) => ConnectFailure::Socket(error),
            ClientError::Closed => ConnectFailure::Closed,
            ClientError::Publisher(diagnostic) => ConnectFailure::Server(diagnostic),
            ClientError::Authentication if endpoint.password().is_none() => {
                ConnectFailure::NoPassword
            }
            error => ConnectFailure::Other(error),
        };
        crate::sql::foreign::write_connect_failure(&mut text, endpoint, failure);
    } else {
        match error {
            ClientError::Publisher(diagnostic) => {
                let _ = text.write_str("ERROR:  ");
                crate::sql::foreign::write_server_diagnostic(&mut text, diagnostic);
            }
            ClientError::Closed => {
                let _ = text.write_str(
                    "server closed the connection unexpectedly\n\tThis probably means the server \
                     terminated abnormally\n\tbefore or while processing the request.",
                );
            }
            error => {
                let _ = write!(text, "{error}");
            }
        }
    }
    crate::storage::SlotDropFailure {
        connect: establishing,
        message: text,
    }
}

fn log_subscription_client_error(
    name: Option<crate::storage::SqlName>,
    error: &crate::pg::replication_client::ClientError,
) {
    use core::fmt::Write as _;
    let mut message = crate::util::StackStr::<512>::new();
    match error {
        crate::pg::replication_client::ClientError::Publisher(error) => {
            let _ = writeln!(
                message,
                "subscription {} publisher failed [{}]: {}",
                name.as_ref().map_or("<unknown>", |name| name.as_str()),
                error.sqlstate,
                error.message.as_str()
            );
        }
        crate::pg::replication_client::ClientError::Io(error) => {
            let _ = writeln!(
                message,
                "subscription {} transport failed: kind={:?} os_error={:?}",
                name.as_ref().map_or("<unknown>", |name| name.as_str()),
                error.kind(),
                error.raw_os_error()
            );
        }
        _ => {
            let _ = writeln!(
                message,
                "subscription {} protocol failed: {:?}",
                name.as_ref().map_or("<unknown>", |name| name.as_str()),
                error
            );
        }
    }
    crate::logging::error("subscription_client", message.as_str().trim_end());
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use std::io::Read;
    use std::net::TcpStream;

    /// Held by a test server's thread from before `Server::new` until the
    /// server is dropped: a process runs one server at a time, and tests
    /// running in parallel take turns starting theirs.
    fn one_test_server() -> crate::mem::mutex::MutexGuard<'static, ()> {
        static ONE_SERVER: crate::mem::mutex::Mutex<()> = crate::mem::mutex::Mutex::new(());
        ONE_SERVER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A test's server thread. Dropping it shuts the server down and joins
    /// it, so a failed test still releases the one-server lock instead of
    /// leaving every later test waiting for it.
    struct TestServer(Option<std::thread::JoinHandle<()>>);

    impl Drop for TestServer {
        fn drop(&mut self) {
            let Some(thread) = self.0.take() else {
                return;
            };
            super::on_signal(libc::SIGTERM);
            if let Err(panic) = thread.join()
                && !std::thread::panicking()
            {
                std::panic::resume_unwind(panic);
            }
        }
    }

    use super::{
        HttpRequestError, OPERATIONS_REQUEST_BYTES, OPERATIONS_RESPONSE_BYTES, OperationsEndpoint,
        OperationsSlot, QueryDispatch, QueryWorkspaceLeases, Server, SubscriptionBinding,
        SubscriptionBootstrapStage, SubscriptionBootstrapWork, bind_listener,
        parse_operations_request,
    };

    #[test]
    fn administrator_termination_keeps_staged_publication_and_rolls_back_active_work() {
        use crate::config::{Config, TransactionMode};
        use crate::pg::{conn::Conn, respond::Responder};
        use crate::sql::{Engine, ExecutionIdentity, ExecutionStatus, StatementWait};
        use crate::storage::DatabaseOid;
        use std::net::TcpListener;

        fn execute(engine: &mut Engine, connection: &mut Conn, sql: &str) -> ExecutionStatus {
            connection.arena.reset();
            connection.send.clear();
            let id = connection.id();
            let status = crate::mem::guard::forbid_alloc(|| {
                engine.execute_simple_from(
                    sql,
                    0,
                    &connection.arena,
                    &mut connection.txn,
                    &mut connection.sqlprep,
                    &mut connection.cursors,
                    &connection.guc,
                    &mut Responder::new(&mut connection.send),
                    id,
                    false,
                )
            })
            .unwrap();
            assert!(
                !connection
                    .send
                    .readable()
                    .windows(6)
                    .any(|bytes| bytes == b"ERROR\0"),
                "{sql}: {}",
                String::from_utf8_lossy(connection.send.readable())
            );
            status
        }

        for mode in [TransactionMode::Mvcc, TransactionMode::Locking] {
            let mode_name = match mode {
                TransactionMode::Mvcc => "mvcc",
                TransactionMode::Locking => "locking",
            };
            let namespace = format!(
                "admin-staged-publication-{mode_name}-{}",
                std::process::id()
            );
            let mut config = Config::default_dev();
            config.transaction_mode = mode;
            config.data_dir = std::env::temp_dir()
                .join(&namespace)
                .to_string_lossy()
                .into_owned();
            if std::path::Path::new(&config.data_dir).exists() {
                std::fs::remove_dir_all(&config.data_dir).unwrap();
            }
            config.remove_test_data_dir_on_drop();
            config.max_tables = 4;
            config.max_connections = 3;
            config.memtable_bytes = 1 << 20;
            config.block_cache_bytes = 1 << 20;
            config.work_arena_bytes = 8 << 20;
            config.sql_arena_bytes = 1 << 20;
            config.catalog_history_bytes = 1 << 20;
            config.txn_rows = 64;
            config.max_ddl_per_transaction = 16;
            config.routine_input_slots = 8;
            config.row_overlay_slots = 64;
            config.wal_bytes = 1 << 20;
            config.wal_buffer_bytes = 1 << 16;
            config.wal_upload_buffer_bytes = 1 << 16;
            config.object_store_on = true;
            config.object_store_sim = false;
            config.object_store_bucket = namespace;
            config.wal_upload = true;
            config.wal_upload_sync = true;
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
            let object_server = crate::sql::HttpObjectServer::start(&mut config);
            let mut budget = crate::sql::test_engine_budget(&config, 64 << 20);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut target = Conn::new(&config, &mut budget).unwrap();
            let mut observer = Conn::new(&config, &mut budget).unwrap();
            let mut verifier = Conn::new(&config, &mut budget).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client
                .set_read_timeout(Some(crate::test_wait::hang()))
                .unwrap();
            let (stream, _) = listener.accept().unwrap();
            stream.set_nonblocking(true).unwrap();
            target.open(stream, 71).unwrap();
            let observer_client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (stream, _) = listener.accept().unwrap();
            stream.set_nonblocking(true).unwrap();
            observer.open(stream, 72).unwrap();
            let verifier_client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (stream, _) = listener.accept().unwrap();
            stream.set_nonblocking(true).unwrap();
            verifier.open(stream, 73).unwrap();
            assert_eq!(
                execute(
                    &mut engine,
                    &mut target,
                    "CREATE TABLE administrator_publication_rows(id integer)"
                ),
                ExecutionStatus::Complete
            );
            engine.commit_wal().unwrap();
            engine.enable_async_durability();
            assert!(matches!(
                execute(
                    &mut engine,
                    &mut target,
                    "INSERT INTO administrator_publication_rows VALUES(1)"
                ),
                ExecutionStatus::Blocked {
                    wait: StatementWait::ObjectIo,
                    ..
                }
            ));
            let staged = target.txn.staged_commit().expect("publication is pending");
            engine.restore_execution_identity(ExecutionIdentity::new(72, DatabaseOid::POSTGRES));
            assert!(crate::mem::guard::forbid_alloc(|| {
                super::terminate_connection_by_administrator(&mut engine, &mut target)
            }));
            assert_eq!(engine.execution_identity(), target.execution_identity());
            assert!(target.is_terminating());
            assert!(target.txn.staged_commit().is_some_and(
                |current| current.lsn == staged.lsn && current.target == staged.target
            ));
            assert!(engine.fatal_commit_failure().is_none());
            assert_eq!(
                crate::mem::guard::forbid_alloc(|| target.on_writable()),
                crate::pg::conn::After::Continue
            );
            let mut response = Vec::new();
            client.read_to_end(&mut response).unwrap();
            assert!(response.windows(6).any(|bytes| bytes == b"FATAL\0"));
            assert!(response.windows(5).any(|bytes| bytes == b"57P01"));
            assert!(
                target.txn.staged_commit().is_some(),
                "flushing Fatal cannot discard the receipt"
            );
            engine.commit_wal().unwrap();
            crate::mem::guard::forbid_alloc(|| {
                engine.finish_pending_transaction(&mut target.txn, &target.guc)
            })
            .unwrap();
            assert!(target.txn.staged_commit().is_none());
            assert!(engine.fatal_commit_failure().is_none());
            assert_eq!(
                execute(
                    &mut engine,
                    &mut verifier,
                    "SELECT count(*) FROM administrator_publication_rows"
                ),
                ExecutionStatus::Complete
            );
            let one = b"D\0\0\0\x0b\0\x01\0\0\0\x011";
            assert!(
                verifier
                    .send
                    .readable()
                    .windows(one.len())
                    .any(|bytes| bytes == one)
            );
            assert_eq!(
                execute(
                    &mut engine,
                    &mut observer,
                    "BEGIN; INSERT INTO administrator_publication_rows VALUES(2)"
                ),
                ExecutionStatus::Complete
            );
            assert!(observer.txn.is_active());
            assert!(observer.txn.staged_commit().is_none());
            assert!(crate::mem::guard::forbid_alloc(|| {
                super::terminate_connection_by_administrator(&mut engine, &mut observer)
            }));
            assert!(!observer.txn.is_active());
            assert!(engine.fatal_commit_failure().is_none());
            assert_eq!(
                execute(
                    &mut engine,
                    &mut verifier,
                    "SELECT count(*) FROM administrator_publication_rows"
                ),
                ExecutionStatus::Complete
            );
            assert!(
                verifier
                    .send
                    .readable()
                    .windows(one.len())
                    .any(|bytes| bytes == one)
            );
            drop((
                observer_client,
                verifier_client,
                client,
                target,
                observer,
                verifier,
                engine,
            ));
            drop(object_server);
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        }
    }

    #[test]
    fn extreme_server_resource_budgets_propagate_exhaustion_without_allocation() {
        for resource in 0..10 {
            let mut config = crate::config::Config::default_dev();
            match resource {
                0 => config.subscription_relation_capacity = usize::MAX,
                1 => config.subscription_arena_bytes = usize::MAX,
                2 => config.subscription_receive_bytes = usize::MAX,
                3 => config.subscription_send_bytes = usize::MAX,
                4 => config.max_subscriptions = usize::MAX,
                5 => config.copy_line_bytes = usize::MAX,
                6 => config.query_workspace_slots = usize::MAX,
                7 => {
                    config.operations_listen_addr = "127.0.0.1:0".to_string();
                    config.operations_max_connections = usize::MAX;
                }
                8 => {
                    config.object_store_on = true;
                    config.object_store_get_slots = usize::MAX;
                }
                9 => {
                    config.object_store_on = true;
                    config.object_store_put_slots = usize::MAX;
                }
                _ => unreachable!(),
            }
            crate::mem::guard::forbid_alloc(|| {
                assert_eq!(
                    Server::budget_bytes(&config),
                    usize::MAX,
                    "server resource {resource}"
                );
                if resource < 6 {
                    assert_eq!(Server::extra_budget_bytes(&config), usize::MAX);
                }
                if resource == 4 {
                    assert_eq!(Server::extra_tls_pool_bytes(&config), usize::MAX);
                }
                assert_eq!(crate::io::Reactor::budget_bytes(usize::MAX), usize::MAX);
                assert_eq!(
                    crate::pg::replication_client::ReplicationClient::budget_bytes(
                        usize::MAX,
                        0,
                        0
                    ),
                    usize::MAX
                );
            });
        }
    }

    #[test]
    fn cleanup_download_overlap_storage_failure_survives_local_work_and_skipped_turns() {
        use crate::sql::CheckpointBeat;
        use std::time::{Duration, Instant};

        let now = Instant::now();
        let mut schedule = super::CheckpointSchedule::default();
        let mut ready = true;
        schedule.observe(CheckpointBeat::StorageFailure, now, &mut ready);
        assert!(!ready);
        schedule.observe(CheckpointBeat::WaitingForReads, now, &mut ready);
        assert!(!ready);
        assert!(!schedule.due(now));
        assert_eq!(schedule.timeout(true, false, now), None);
        assert_eq!(
            schedule.timeout(true, true, now),
            Some(Duration::from_secs(1))
        );
        schedule.observe(CheckpointBeat::Advanced, now, &mut ready);
        assert!(!ready, "local progress cannot confirm durable publication");
        assert!(schedule.due(now));
        schedule.observe(CheckpointBeat::Durable, now, &mut ready);
        assert!(ready);
    }

    #[test]
    fn cleanup_download_overlap_idle_failure_retries_without_a_started_checkpoint() {
        use crate::sql::CheckpointBeat;
        use std::time::{Duration, Instant};

        let now = Instant::now();
        let mut schedule = super::CheckpointSchedule::default();
        let mut ready = true;
        assert_eq!(schedule.timeout(false, true, now), None);
        assert!(!schedule.should_run(false, now));
        schedule.observe(CheckpointBeat::StorageFailure, now, &mut ready);
        crate::mem::guard::forbid_alloc(|| {
            assert_eq!(
                schedule.timeout(false, true, now),
                Some(Duration::from_secs(1))
            );
            assert_eq!(schedule.timeout(false, false, now), None);
            assert!(!schedule.should_run(false, now));
            let deadline = now + Duration::from_secs(1);
            assert!(schedule.should_run(false, deadline));
            schedule.observe(CheckpointBeat::WaitingForReads, deadline, &mut ready);
            assert_eq!(schedule.timeout(false, false, deadline), None);
            assert_eq!(
                schedule.timeout(false, true, deadline),
                Some(Duration::ZERO)
            );
            schedule.observe(CheckpointBeat::Idle, deadline, &mut ready);
            assert_eq!(schedule.timeout(false, true, deadline), None);
            assert!(!schedule.should_run(false, deadline));
            assert!(!ready, "an empty retry does not acknowledge a publication");
        });
    }

    #[test]
    fn cleanup_download_overlap_retry_deadline_applies_during_continuous_traffic() {
        use crate::sql::CheckpointBeat;
        use std::time::{Duration, Instant};

        let now = Instant::now();
        let mut schedule = super::CheckpointSchedule::default();
        let mut ready = true;
        schedule.observe(CheckpointBeat::StorageFailure, now, &mut ready);
        crate::mem::guard::forbid_alloc(|| {
            for milliseconds in 0..1000 {
                let event_at = now + Duration::from_millis(milliseconds);
                assert!(!schedule.due(event_at));
                assert_eq!(
                    schedule.timeout(true, true, event_at),
                    Some(Duration::from_millis(1000 - milliseconds))
                );
            }
            let retry = now + Duration::from_secs(1);
            assert!(schedule.due(retry));
            schedule.observe(CheckpointBeat::Advanced, retry, &mut ready);
            assert_eq!(schedule.timeout(true, true, retry), Some(Duration::ZERO));
            assert_eq!(schedule.timeout(true, false, retry), None);
        });
        assert!(!ready);
    }

    #[test]
    fn cleanup_download_overlap_local_failure_keeps_publication_acknowledgement() {
        use crate::sql::CheckpointBeat;
        use std::time::{Duration, Instant};

        let now = Instant::now();
        let mut schedule = super::CheckpointSchedule::default();
        for initial in [false, true] {
            let mut ready = initial;
            schedule.observe(CheckpointBeat::LocalFailure, now, &mut ready);
            assert_eq!(ready, initial);
            assert_eq!(
                schedule.timeout(true, true, now),
                Some(Duration::from_secs(1))
            );
            schedule.observe(CheckpointBeat::DurableWithLocalFailure, now, &mut ready);
            assert!(ready);
            assert!(!schedule.due(now));
            schedule.observe(CheckpointBeat::Advanced, now, &mut ready);
            assert!(ready);
            assert!(schedule.due(now));
        }
    }

    fn discovery_row<'a>(
        publication: &'a [u8],
        schema: &'a [u8],
        table: &'a [u8],
        columns: &'a [u8],
        filter: Option<&'a [u8]>,
    ) -> crate::pg::replication_client::SqlDataRow<'a> {
        crate::pg::replication_client::SqlDataRow::for_test(&[
            Some(publication),
            Some(schema),
            Some(table),
            Some(columns),
            filter,
        ])
    }

    fn bootstrap_work(budget: &mut crate::mem::budget::Budget) -> SubscriptionBootstrapWork {
        SubscriptionBootstrapWork {
            stage: SubscriptionBootstrapStage::Idle,
            snapshot: None,
            tables: crate::mem::fixed_vec::FixedVec::new(budget, "test_subscription_tables", 2)
                .unwrap(),
            table: 0,
            copy_setup: None,
            line: crate::mem::buffer::FixedBuf::new(budget, "test_subscription_copy", 256).unwrap(),
            binary_header_pending: false,
            binary_end_seen: false,
            copied_rows: 0,
        }
    }

    #[test]
    fn subscription_bootstrap_requires_matching_columns_and_ors_filters() {
        let mut budget = crate::mem::budget::Budget::new(1 << 20);
        let mut work = bootstrap_work(&mut budget);
        work.absorb_discovery_row(discovery_row(
            b"left_changes",
            b"public",
            b"items",
            b"{id,left_value}",
            Some(b"id > 0"),
        ))
        .unwrap();
        work.absorb_discovery_row(discovery_row(
            b"right_changes",
            b"public",
            b"items",
            b"{id,left_value}",
            Some(b"id < 0"),
        ))
        .unwrap();

        assert_eq!(work.tables.len(), 1);
        let table = work.tables[0];
        assert_eq!(table.column_count, 2);
        assert_eq!(table.columns[0].as_str(), "id");
        assert_eq!(table.columns[1].as_str(), "left_value");
        assert_eq!(table.filter.as_str(), "(id > 0) OR (id < 0)");
        assert!(!table.filter_all);

        work.absorb_discovery_row(discovery_row(
            b"all_rows",
            b"public",
            b"items",
            b"{id,left_value}",
            None,
        ))
        .unwrap();
        let table = work.tables[0];
        assert!(table.filter_all);
        assert!(table.filter.as_str().is_empty());
    }

    #[test]
    fn subscription_bootstrap_rejects_duplicate_remote_columns() {
        let mut budget = crate::mem::budget::Budget::new(1 << 20);
        let mut work = bootstrap_work(&mut budget);
        assert!(
            work.absorb_discovery_row(discovery_row(
                b"changes", b"public", b"items", b"{id,id}", None,
            ))
            .is_err()
        );
    }

    #[test]
    fn subscription_bootstrap_rejects_different_publication_column_lists() {
        let mut budget = crate::mem::budget::Budget::new(1 << 20);
        let mut work = bootstrap_work(&mut budget);
        work.absorb_discovery_row(discovery_row(
            b"left_changes",
            b"public",
            b"items",
            b"{id,left_value}",
            None,
        ))
        .unwrap();
        assert!(
            work.absorb_discovery_row(discovery_row(
                b"right_changes",
                b"public",
                b"items",
                b"{id,right_value}",
                None,
            ))
            .is_err()
        );
    }

    #[test]
    fn subscription_name_array_rejects_duplicate_remote_columns() {
        assert!(super::subscription_name_array(b"{id,id}").is_err());
        assert!(super::subscription_name_array(b"{id,\"id\"}").is_err());
    }

    #[test]
    fn subscription_binding_reconnects_only_for_stream_definition_changes() {
        let endpoint = crate::pg::replication_client::ConnectionInfo::parse(
            "host=127.0.0.1 port=5432 user=repl dbname=publisher application_name=apply sslmode=disable",
        )
        .unwrap();
        let mut publications =
            [crate::storage::SqlName::EMPTY; crate::storage::MAX_SUBSCRIPTION_PUBLICATIONS];
        publications[0] = crate::storage::SqlName::parse("sales").unwrap();
        let runtime = crate::sql::SubscriptionRuntime {
            stream: crate::storage::SubscriptionStream::for_test(
                crate::storage::SqlName::parse("apply").unwrap(),
                7,
            ),
            endpoint: crate::pg::replication_client::SubscriptionEndpoint::resolve(
                endpoint,
                crate::storage::SqlName::parse("apply").unwrap(),
            ),
            publications,
            publication_count: 1,
            slot: Some(crate::storage::SqlName::parse("publisher_slot").unwrap()),
            manage_slot_behavior: false,
            bootstrap_slot: Some(crate::storage::SqlName::parse("publisher_slot").unwrap()),
            drop_bootstrap_slot: false,
            confirmed_lsn: 12,
            bootstrap: crate::storage::SubscriptionBootstrap::Ready,
            enabled: true,
            behavior: crate::storage::SubscriptionBehavior::POSTGRESQL_18_DEFAULT,
        };
        let binding = SubscriptionBinding::from(runtime);
        let mut advanced = runtime;
        advanced.confirmed_lsn = 13;
        assert!(binding == SubscriptionBinding::from(advanced));
        let mut replaced = runtime;
        replaced.stream = crate::storage::SubscriptionStream::for_test(
            crate::storage::SqlName::parse("apply").unwrap(),
            8,
        );
        assert!(binding != SubscriptionBinding::from(replaced));
        let mut altered = runtime;
        altered.publications[0] = crate::storage::SqlName::parse("inventory").unwrap();
        assert!(binding != SubscriptionBinding::from(altered));
    }

    #[test]
    fn only_object_store_durability_rereads_its_credential_file() {
        let mut config = crate::config::Config::default_dev();
        config.object_store_credentials_file = "/nonexistent/object-store.credentials".into();
        config.object_store_on = false;
        assert!(super::reloadable_credentials_file(&config).is_empty());
        config.object_store_on = true;
        assert_eq!(
            super::reloadable_credentials_file(&config).as_str(),
            "/nonexistent/object-store.credentials"
        );
    }

    /// A minimal simple-query protocol client for server tests.
    struct TestClient {
        stream: TcpStream,
        backend_key: [u8; 8],
        notifications: Vec<(String, String)>,
        /// The messages of every notice and warning received, in order.
        notices: Vec<String>,
    }

    type QueryRows = Vec<Vec<Option<String>>>;

    impl TestClient {
        fn connect(address: std::net::SocketAddr) -> Self {
            Self::connect_with(address, b"")
        }

        /// Connects with `parameters` (NUL-terminated name and value pairs)
        /// added to the startup packet.
        fn connect_with(address: std::net::SocketAddr, parameters: &[u8]) -> Self {
            Self::connect_to_database(address, "postgres", parameters)
        }

        fn connect_to_database(
            address: std::net::SocketAddr,
            database: &str,
            parameters: &[u8],
        ) -> Self {
            use std::io::Write;
            let mut stream = TcpStream::connect(address).unwrap();
            stream
                .set_read_timeout(Some(crate::test_wait::hang()))
                .unwrap();
            let mut body = Vec::new();
            body.extend_from_slice(&196_608u32.to_be_bytes());
            body.extend_from_slice(b"user\0postgres\0database\0");
            body.extend_from_slice(database.as_bytes());
            body.push(0);
            body.extend_from_slice(parameters);
            body.push(0);
            let mut startup = ((body.len() + 4) as u32).to_be_bytes().to_vec();
            startup.extend_from_slice(&body);
            stream.write_all(&startup).unwrap();
            let mut client = Self {
                stream,
                backend_key: [0; 8],
                notifications: Vec::new(),
                notices: Vec::new(),
            };
            client.read_until_ready().unwrap();
            client
        }

        fn message(&mut self) -> (u8, Vec<u8>) {
            let mut header = [0u8; 5];
            self.stream.read_exact(&mut header).unwrap();
            let length = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
            let mut payload = vec![0u8; length - 4];
            self.stream.read_exact(&mut payload).unwrap();
            (header[0], payload)
        }

        fn error_fields(payload: &[u8]) -> (String, String) {
            let mut code = String::new();
            let mut message = String::new();
            for field in payload.split(|byte| *byte == 0) {
                match field.first() {
                    Some(b'C') => code = String::from_utf8_lossy(&field[1..]).into(),
                    Some(b'M') => message = String::from_utf8_lossy(&field[1..]).into(),
                    _ => {}
                }
            }
            (code, message)
        }

        /// The rows of a simple query, or its error's SQLSTATE and message.
        fn read_until_ready(&mut self) -> Result<QueryRows, (String, String)> {
            let mut rows = Vec::new();
            let mut error = None;
            loop {
                let (kind, payload) = self.message();
                match kind {
                    b'D' => {
                        let columns = u16::from_be_bytes([payload[0], payload[1]]);
                        let mut at = 2;
                        let mut row = Vec::new();
                        for _ in 0..columns {
                            let length =
                                i32::from_be_bytes(payload[at..at + 4].try_into().unwrap());
                            at += 4;
                            if length < 0 {
                                row.push(None);
                            } else {
                                let end = at + length as usize;
                                row.push(Some(
                                    String::from_utf8(payload[at..end].to_vec()).unwrap(),
                                ));
                                at = end;
                            }
                        }
                        rows.push(row);
                    }
                    b'E' => error = Some(Self::error_fields(&payload)),
                    b'K' => self.backend_key.copy_from_slice(&payload),
                    b'A' => {
                        let mut fields = payload[4..].split(|byte| *byte == 0);
                        self.notifications.push((
                            String::from_utf8_lossy(fields.next().unwrap()).into_owned(),
                            String::from_utf8_lossy(fields.next().unwrap()).into_owned(),
                        ));
                    }
                    b'N' => {
                        let message = payload
                            .split(|byte| *byte == 0)
                            .find_map(|field| field.strip_prefix(b"M"))
                            .unwrap();
                        self.notices
                            .push(String::from_utf8_lossy(message).into_owned());
                    }
                    b'Z' => return error.map_or(Ok(rows), Err),
                    _ => {}
                }
            }
        }

        fn send_query(&mut self, sql: &str) {
            use std::io::Write;
            let mut message = vec![b'Q'];
            message.extend_from_slice(&((sql.len() + 5) as u32).to_be_bytes());
            message.extend_from_slice(sql.as_bytes());
            message.push(0);
            self.stream.write_all(&message).unwrap();
        }

        fn query(&mut self, sql: &str) -> Result<QueryRows, (String, String)> {
            self.send_query(sql);
            self.read_until_ready()
        }

        fn cancel_request(&self, address: std::net::SocketAddr) {
            use std::io::Write;
            let mut socket = TcpStream::connect(address).unwrap();
            let mut packet = [0; 16];
            packet[..4].copy_from_slice(&16_i32.to_be_bytes());
            packet[4..8].copy_from_slice(&80_877_102_i32.to_be_bytes());
            packet[8..].copy_from_slice(&self.backend_key);
            socket.write_all(&packet[..8]).unwrap();
            socket.write_all(&packet[8..]).unwrap();
        }

        fn backend_pid(&self) -> i32 {
            i32::from_be_bytes(self.backend_key[..4].try_into().unwrap())
        }

        fn value(&mut self, sql: &str) -> String {
            let rows = self
                .query(sql)
                .unwrap_or_else(|error| panic!("{sql}: {error:?}"));
            rows[0][0].clone().unwrap()
        }

        /// Runs `COPY ... FROM STDIN`, sending `data` in CopyData messages
        /// of at most `chunk` bytes, then CopyDone. The extended protocol
        /// sends Parse, Bind, Execute and Flush, and Sync after CopyDone.
        fn copy_in(
            &mut self,
            sql: &str,
            data: &[u8],
            chunk: usize,
            extended: bool,
        ) -> Result<QueryRows, (String, String)> {
            self.begin_copy_in(sql, extended);
            self.send_copy_input(data, chunk, extended);
            self.read_until_ready()
        }

        fn begin_copy_in(&mut self, sql: &str, extended: bool) {
            self.send_copy_command(sql, extended);
            self.read_copy_in_response(sql, extended);
        }

        fn send_copy_command(&mut self, sql: &str, extended: bool) {
            use std::io::Write;
            fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
                let mut message = vec![kind];
                message.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
                message.extend_from_slice(body);
                message
            }
            let mut message = Vec::new();
            if extended {
                let mut parse = b"\0".to_vec();
                parse.extend_from_slice(sql.as_bytes());
                parse.extend_from_slice(b"\0\0\0");
                message.extend(frame(b'P', &parse));
                message.extend(frame(b'B', b"\0\0\0\0\0\0\0\0"));
                message.extend(frame(b'E', b"\0\0\0\0\0"));
                message.extend(frame(b'H', b""));
            } else {
                let mut query = sql.as_bytes().to_vec();
                query.push(0);
                message.extend(frame(b'Q', &query));
            }
            self.stream.write_all(&message).unwrap();
        }

        fn read_copy_in_response(&mut self, sql: &str, extended: bool) {
            loop {
                let (kind, payload) = self.message();
                match kind {
                    b'G' => break,
                    b'N' => {
                        let message = payload
                            .split(|byte| *byte == 0)
                            .find_map(|field| field.strip_prefix(b"M"))
                            .unwrap();
                        self.notices
                            .push(String::from_utf8_lossy(message).into_owned());
                    }
                    b'1' | b'2' if extended => {}
                    b'E' => {
                        let (code, message) = Self::error_fields(&payload);
                        panic!("{sql}: {code} {message}");
                    }
                    kind => panic!("{sql}: unexpected message {}", kind as char),
                }
            }
        }

        fn send_copy_input(&mut self, data: &[u8], chunk: usize, extended: bool) {
            use std::io::Write;
            let mut messages = Vec::new();
            for part in data.chunks(chunk) {
                messages.push(b'd');
                messages.extend_from_slice(&((part.len() + 4) as u32).to_be_bytes());
                messages.extend_from_slice(part);
            }
            messages.extend_from_slice(b"c\0\0\0\x04");
            if extended {
                messages.extend_from_slice(b"S\0\0\0\x04");
            }
            self.stream.write_all(&messages).unwrap();
        }

        /// Runs `sql` through the extended protocol, unnamed statement and
        /// portal, text results: Parse, Bind, Describe, Execute, Sync.
        fn extended(&mut self, sql: &str) -> Result<QueryRows, (String, String)> {
            use std::io::Write;
            fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
                let mut message = vec![kind];
                message.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
                message.extend_from_slice(body);
                message
            }
            let mut parse = b"\0".to_vec();
            parse.extend_from_slice(sql.as_bytes());
            parse.extend_from_slice(b"\0\0\0");
            let mut messages = frame(b'P', &parse);
            messages.extend(frame(b'B', b"\0\0\0\0\0\0\0\0"));
            messages.extend(frame(b'D', b"P\0"));
            messages.extend(frame(b'E', b"\0\0\0\0\0"));
            messages.extend(frame(b'S', b""));
            self.stream.write_all(&messages).unwrap();
            self.read_until_ready()
        }
    }

    fn fetch_metrics(address: std::net::SocketAddr) -> String {
        use std::io::Write;
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(crate::test_wait::hang()))
            .unwrap();
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: test\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    fn metric(metrics: &str, name: &str) -> f64 {
        metrics
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .unwrap_or_else(|| panic!("{name} missing from {metrics}"))
            .parse()
            .unwrap()
    }

    fn exclusive_worker_steps(address: std::net::SocketAddr) -> f64 {
        let metrics = fetch_metrics(address);
        let workers = metric(&metrics, "pos3ql_sql_workers_max") as usize;
        (0..workers)
            .map(|worker| {
                metric(
                    &metrics,
                    &format!("pos3ql_sql_worker_steps_total{{worker=\"{worker}\"}}"),
                ) - metric(
                    &metrics,
                    &format!("pos3ql_sql_worker_shared_steps_total{{worker=\"{worker}\"}}"),
                )
            })
            .sum()
    }

    /// Clients run reads, writes, sequences and transactions on several SQL
    /// workers while `pg_reload_conf()` moves `sql_workers` between 1 and 4.
    /// Every write and sequence value happens exactly once.
    #[test]
    fn sql_workers_run_every_step_once_while_reloads_change_their_number() {
        let name = format!("pos3ql-sql-workers-{}", std::process::id());
        let config_path = std::env::temp_dir().join(format!("{name}.conf"));
        let write_workers = |workers: &str| {
            std::fs::write(
                &config_path,
                format!("max_sql_workers = 4\nsql_workers = {workers}\n"),
            )
            .unwrap();
        };
        write_workers("2");
        let config_file = config_path.to_str().unwrap().to_owned();
        let (sender, receiver) = std::sync::mpsc::channel();
        let server = std::thread::Builder::new()
            .stack_size(crate::sql::exec::QUERY_STACK_BYTES)
            .spawn(move || {
                let _one_server = one_test_server();
                let mut config = crate::config::Config::default_dev();
                config.data_dir = std::env::temp_dir()
                    .join(&name)
                    .to_str()
                    .unwrap()
                    .to_owned();
                let _ = std::fs::remove_dir_all(&config.data_dir);
                config.listen_addr = "127.0.0.1:0".into();
                config.operations_listen_addr = "127.0.0.1:0".into();
                config.max_connections = 8;
                config.query_workspace_slots = 4;
                config.max_sql_workers = 4;
                config.sql_workers = 2;
                config.config_file = config_file;
                config.memtable_bytes = 8 << 20;
                config.temporary_spill_bytes = 0;
                config.max_tables = 16;
                config.work_arena_bytes = 8 << 20;
                config.sql_arena_bytes = 4 << 20;
                config.wal_bytes = 16 << 20;
                config.wal_buffer_bytes = 1 << 20;
                config.remove_test_data_dir_on_drop();
                let plan = config.memory_plan(
                    Server::budget_bytes(&config),
                    crate::sql::Engine::extra_budget_bytes(&config),
                );
                let mut budget = crate::mem::Budget::new(plan.total());
                let mut server = Server::new(&config, &mut budget).unwrap();
                sender
                    .send((
                        server.local_addr().unwrap(),
                        server.operations_local_addr().unwrap().unwrap(),
                    ))
                    .unwrap();
                server.run().unwrap();
            })
            .unwrap();
        let server = TestServer(Some(server));
        let (address, operations) = receiver.recv().unwrap();
        let mut control = TestClient::connect(address);
        control.query("CREATE SEQUENCE ids").unwrap();
        assert_eq!(control.value("SHOW sql_workers"), "2");
        assert_eq!(control.value("SHOW max_sql_workers"), "4");
        assert_eq!(
            control.query("SET sql_workers = 3").unwrap_err(),
            (
                "55P02".to_owned(),
                "parameter \"sql_workers\" cannot be changed now".to_owned()
            )
        );
        assert_eq!(
            control.query("SET max_sql_workers = 3").unwrap_err(),
            (
                "55P02".to_owned(),
                "parameter \"max_sql_workers\" cannot be changed without restarting the server"
                    .to_owned()
            )
        );
        assert_eq!(
            control.value(
                "SELECT context || ' ' || setting FROM pg_settings WHERE name = 'sql_workers'"
            ),
            "sighup 2"
        );
        assert_eq!(
            control.value(
                "SELECT string_agg(concat_ws(' ', name, context, vartype, min_val, max_val, boot_val), ', ' ORDER BY name) FROM pg_settings WHERE name LIKE '%sql_workers'"
            ),
            "max_sql_workers postmaster integer 1 64 1, sql_workers sighup integer 1 64 1"
        );

        const CLIENTS: usize = 4;
        const ROUNDS: usize = 40;
        let clients: Vec<_> = (0..CLIENTS)
            .map(|client| {
                std::thread::spawn(move || {
                    let mut connection = TestClient::connect(address);
                    connection
                        .query(&format!(
                            "CREATE TABLE audit{client} (round int PRIMARY KEY, id bigint)"
                        ))
                        .unwrap();
                    let mut ids = Vec::new();
                    for round in 0..ROUNDS {
                        let id = connection.value(&format!(
                            "INSERT INTO audit{client} VALUES ({round}, nextval('ids')) RETURNING id"
                        ));
                        ids.push(id.parse::<i64>().unwrap());
                        connection.query("BEGIN").unwrap();
                        connection
                            .query(&format!(
                                "UPDATE audit{client} SET id = id WHERE round = {round}"
                            ))
                            .unwrap();
                        connection.query("COMMIT").unwrap();
                        assert_eq!(
                            connection.value(&format!("SELECT count(*) FROM audit{client}")),
                            (round + 1).to_string()
                        );
                    }
                    let stored: Vec<i64> = connection
                        .query(&format!("SELECT id FROM audit{client} ORDER BY round"))
                        .unwrap()
                        .into_iter()
                        .map(|row| row[0].as_ref().unwrap().parse().unwrap())
                        .collect();
                    assert_eq!(stored, ids, "every confirmed write is kept once");
                    ids
                })
            })
            .collect();
        let mut reloads = 0;
        let mut changes = ["4", "1", "3", "9", "2"].iter().cycle();
        let mut failures = 0;
        let mut expected = "2";
        while clients.iter().any(|client| !client.is_finished()) {
            let workers = changes.next().unwrap();
            write_workers(workers);
            assert_eq!(control.value("SELECT pg_reload_conf()"), "t");
            reloads += 1;
            if *workers == "9" {
                failures += 1;
            } else {
                expected = workers;
            }
            assert_eq!(control.value("SHOW sql_workers"), expected);
        }
        let mut ids: Vec<i64> = clients
            .into_iter()
            .flat_map(|client| client.join().unwrap())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(
            ids.len(),
            CLIENTS * ROUNDS,
            "each sequence value is used once"
        );
        assert_eq!(
            control.value("SELECT last_value FROM ids"),
            (CLIENTS * ROUNDS).to_string()
        );

        let metrics = fetch_metrics(operations);
        assert_eq!(metric(&metrics, "pos3ql_sql_workers_max"), 4.0);
        assert_eq!(
            metric(&metrics, "pos3ql_sql_workers"),
            expected.parse::<f64>().unwrap()
        );
        assert_eq!(
            metric(&metrics, "pos3ql_sql_workers_reload_successes_total"),
            f64::from(reloads - failures)
        );
        assert_eq!(
            metric(&metrics, "pos3ql_sql_workers_reload_failures_total"),
            f64::from(failures)
        );
        let steps: f64 = (0..4)
            .map(|worker| {
                metric(
                    &metrics,
                    &format!("pos3ql_sql_worker_steps_total{{worker=\"{worker}\"}}"),
                )
            })
            .sum();
        assert!(
            steps >= (CLIENTS * ROUNDS * 5) as f64,
            "every client step ran on a worker: {metrics}"
        );
        drop(control);
        drop(server);
        let _ = std::fs::remove_file(&config_path);
    }

    /// A server with four active SQL workers on loopback ports: its thread,
    /// SQL address and operations address. `on_signal(SIGTERM)` stops it.
    /// `configure` adjusts the configuration; when it turns the object store
    /// on, an in-process HTTP object server serves the bucket.
    fn start_four_worker_server(
        test: &str,
        configure: impl FnOnce(&mut crate::config::Config) + Send + 'static,
    ) -> (TestServer, std::net::SocketAddr, std::net::SocketAddr) {
        let name = format!("pos3ql-{test}-{}", std::process::id());
        let (sender, receiver) = std::sync::mpsc::channel();
        let server = std::thread::Builder::new()
            .stack_size(crate::sql::exec::QUERY_STACK_BYTES)
            .spawn(move || {
                let _one_server = one_test_server();
                let mut config = crate::config::Config::default_dev();
                config.data_dir = std::env::temp_dir()
                    .join(&name)
                    .to_str()
                    .unwrap()
                    .to_owned();
                let _ = std::fs::remove_dir_all(&config.data_dir);
                config.listen_addr = "127.0.0.1:0".into();
                config.operations_listen_addr = "127.0.0.1:0".into();
                config.max_connections = 8;
                config.query_workspace_slots = 6;
                config.max_sql_workers = 4;
                config.sql_workers = 4;
                config.memtable_bytes = 8 << 20;
                config.temporary_spill_bytes = 0;
                config.max_tables = 16;
                config.work_arena_bytes = 8 << 20;
                config.sql_arena_bytes = 4 << 20;
                config.wal_bytes = 16 << 20;
                config.wal_buffer_bytes = 1 << 20;
                config.remove_test_data_dir_on_drop();
                configure(&mut config);
                let _object_server = config.object_store_on.then(|| {
                    config.object_store_bucket = name.clone();
                    crate::object_store::sim::drop_namespace(&config.object_store_bucket);
                    crate::sql::HttpObjectServer::start(&mut config)
                });
                let plan = config.memory_plan(
                    Server::budget_bytes(&config),
                    crate::sql::Engine::extra_budget_bytes(&config),
                );
                let mut budget = crate::mem::Budget::new(plan.total());
                let mut server = Server::new(&config, &mut budget).unwrap();
                sender
                    .send((
                        server.local_addr().unwrap(),
                        server.operations_local_addr().unwrap().unwrap(),
                    ))
                    .unwrap();
                server.run().unwrap();
            })
            .unwrap();
        let (address, operations) = receiver.recv().unwrap();
        (TestServer(Some(server)), address, operations)
    }

    #[test]
    fn reactor_serves_clients_and_cancels_an_owned_dispatch() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        struct ReleaseHold;
        impl Drop for ReleaseHold {
            fn drop(&mut self) {
                super::TEST_HELD_DISPATCH.store(0, Ordering::Release);
            }
        }
        let config_path = std::env::temp_dir().join(format!(
            "pos3ql-reactor-handoff-{}.conf",
            std::process::id(),
        ));
        let worker_config = config_path.to_str().unwrap().to_owned();
        let write_workers = |count| {
            std::fs::write(
                &config_path,
                format!("max_sql_workers = 4\nsql_workers = {count}\n"),
            )
            .unwrap();
        };
        write_workers(4);
        let (server, address, operations) = start_four_worker_server("reactor-handoff", |config| {
            config.config_file = worker_config;
        });
        let mut blocked = TestClient::connect(address);
        let mut control = TestClient::connect(address);
        control
            .query("CREATE TABLE reactor_audit (value int)")
            .unwrap();
        control.query("CREATE DATABASE reactor_other").unwrap();
        let mut other_database = TestClient::connect_to_database(address, "reactor_other", b"");
        blocked.query("LISTEN reactor_handoff").unwrap();
        other_database.query("LISTEN reactor_handoff").unwrap();
        let await_dispatch = |pid: i32| {
            let deadline = crate::test_wait::deadline();
            while super::TEST_HELD_DISPATCH.load(Ordering::Acquire) != -pid {
                assert!(
                    std::time::Instant::now() < deadline,
                    "worker did not take the dispatch"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let hold = |client: &mut TestClient, sql: &str| {
            let pid = client.backend_pid();
            assert_ne!(pid, 0);
            let release = ReleaseHold;
            super::TEST_HELD_DISPATCH.store(pid, Ordering::Release);
            client.send_query(sql);
            await_dispatch(pid);
            release
        };

        let release = hold(&mut blocked, "INSERT INTO reactor_audit VALUES (1)");
        let mut newcomer = TestClient::connect(address);
        assert_eq!(newcomer.value("SELECT 42"), "42");
        let _ = exclusive_worker_steps(operations);
        newcomer
            .query("INSERT INTO reactor_audit VALUES (2)")
            .unwrap();
        newcomer
            .query("NOTIFY reactor_handoff, 'during dispatch'")
            .unwrap();
        blocked.cancel_request(address);
        assert_eq!(blocked.read_until_ready().unwrap_err().0, "57014");
        drop(release);

        assert_eq!(blocked.value("SELECT count(*) FROM reactor_audit"), "1");
        assert_eq!(
            blocked.notifications,
            [("reactor_handoff".into(), "during dispatch".into())]
        );
        assert_eq!(
            other_database.value("SELECT current_database()"),
            "reactor_other"
        );
        assert!(other_database.notifications.is_empty());

        blocked
            .query("BEGIN; CREATE TEMP TABLE reactor_owned (value int)")
            .unwrap();
        let release = hold(&mut blocked, "SELECT 1");
        write_workers(3);
        super::on_reload_signal(libc::SIGHUP);
        let deadline = crate::test_wait::deadline();
        while metric(&fetch_metrics(operations), "pos3ql_sql_workers") != 3.0 {
            assert!(
                std::time::Instant::now() < deadline,
                "reload waited for the exclusive worker"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        blocked.cancel_request(address);
        assert_eq!(blocked.read_until_ready().unwrap_err().0, "57014");
        drop(release);
        blocked.query("ROLLBACK").unwrap();

        let pid = blocked.backend_pid();
        control
            .query("SELECT pg_advisory_lock(82541); SELECT pg_advisory_lock(82542)")
            .unwrap();
        blocked.query("BEGIN").unwrap();
        blocked.send_query("SELECT pg_advisory_lock(82541)");
        await_lock_waiters(&mut control, 1);
        // Unlocking the other key wakes the wait graph while 82541 stays held.
        // Cancel before the retried statement reaches its lock acquisition.
        let release = ReleaseHold;
        super::TEST_HELD_DISPATCH.store(pid, Ordering::Release);
        // The retry may already own the gate. Read the unlock reply after
        // sending cancellation.
        control.send_query("SELECT pg_advisory_unlock(82542)");
        await_dispatch(pid);
        blocked.cancel_request(address);
        assert_eq!(blocked.read_until_ready().unwrap_err().0, "57014");
        drop(release);
        assert_eq!(
            control.read_until_ready().unwrap(),
            [vec![Some(String::from("t"))]]
        );
        assert_eq!(
            control.value(&format!("SELECT pg_blocking_pids({pid})")),
            "{}"
        );
        blocked.query("ROLLBACK").unwrap();
        assert_eq!(control.value("SELECT pg_advisory_unlock(82541)"), "t");

        let release = hold(&mut blocked, "SELECT 1");
        assert_eq!(
            control.value(&format!("SELECT pg_terminate_backend({pid})")),
            "t"
        );
        loop {
            let (kind, payload) = blocked.message();
            if kind == b'E' {
                assert_eq!(TestClient::error_fields(&payload).0, "57P01");
                break;
            }
        }
        drop(release);
        drop(blocked);
        assert_eq!(control.value("SELECT sum(value) FROM reactor_audit"), "2");

        let release = hold(&mut newcomer, "SELECT 1");
        drop(newcomer);
        assert_eq!(control.value("SELECT 43"), "43");
        drop(release);

        let release = hold(&mut control, "SELECT 1");
        drop(server);
        drop(release);
        let _ = std::fs::remove_file(config_path);
    }

    /// Waits until `count` sessions wait on a lock, as `pg_stat_activity`
    /// reports them.
    fn await_lock_waiters(control: &mut TestClient, count: usize) {
        for _ in 0..2000 {
            if control.value("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock'")
                == count.to_string()
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("{count} sessions never waited on a lock");
    }

    fn await_blocker(control: &mut TestClient, waiter: &TestClient, blocker: &TestClient) {
        let waiter = waiter.backend_pid();
        let blocker = blocker.backend_pid();
        let query = format!("SELECT pg_blocking_pids({waiter})");
        let expected = format!("{{{blocker}}}");
        let deadline = crate::test_wait::deadline();
        loop {
            let actual = control.value(&query);
            if actual == expected {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "backend {waiter} never waited for backend {blocker}; last blockers {actual}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Writers on several SQL workers keep PostgreSQL 18's results: a
    /// second inserter of a key waits for the first and then fails with
    /// 23505, an update waits behind `FOR UPDATE` and re-checks the new row
    /// version in READ COMMITTED, REPEATABLE READ fails with 40001, crossed
    /// row locks end in 40P01 for one of the two, a foreign key's parent
    /// delete and child insert wait for each other and end in 23503, and
    /// concurrent writes, commits, foreign-key checks and a trigger's insert
    /// are all kept without an exclusive step.
    #[test]
    fn writers_on_several_workers_wait_recheck_and_detect_deadlocks() {
        let (server, address, operations) = start_four_worker_server("writer-conflicts", |_| {});
        let mut control = TestClient::connect(address);
        control
            .query("CREATE TABLE accounts (id int PRIMARY KEY, v int)")
            .unwrap();
        control
            .query("INSERT INTO accounts SELECT g, 0 FROM generate_series(1, 11) g")
            .unwrap();
        control
            .query("CREATE TABLE keys (k int PRIMARY KEY)")
            .unwrap();
        control
            .query("CREATE TABLE events (id serial PRIMARY KEY, writer int)")
            .unwrap();
        control.query("CREATE TABLE audit (event int)").unwrap();
        control
            .query(
                "CREATE FUNCTION audit_event() RETURNS trigger LANGUAGE plpgsql AS \
                 $$BEGIN INSERT INTO audit VALUES (NEW.id); RETURN NEW; END$$",
            )
            .unwrap();
        control
            .query(
                "CREATE TRIGGER events_audit AFTER INSERT ON events \
                 FOR EACH ROW EXECUTE FUNCTION audit_event()",
            )
            .unwrap();
        control
            .query("CREATE TABLE ledger (n int, account int REFERENCES accounts)")
            .unwrap();
        let mut first = TestClient::connect(address);
        let mut second = TestClient::connect(address);

        // Keep polling in a single transaction to avoid publication wakeups.
        // Each read committed query still sees the writers' latest commits.
        control
            .query("BEGIN ISOLATION LEVEL READ COMMITTED")
            .unwrap();

        // A second inserter of an uncommitted key waits, then fails once
        // the first commits.
        first.query("BEGIN").unwrap();
        first.query("INSERT INTO keys VALUES (1)").unwrap();
        // Start the socket read's hang detector once the blocker resolves.
        second.send_query("INSERT INTO keys VALUES (1)");
        await_blocker(&mut control, &second, &first);
        first.query("COMMIT").unwrap();
        assert_eq!(
            second.read_until_ready().unwrap_err(),
            (
                "23505".to_owned(),
                "duplicate key value violates unique constraint \"keys_pkey\"".to_owned()
            )
        );
        // When the first rolls back instead, the waiter's insert succeeds.
        first.query("BEGIN").unwrap();
        first.query("INSERT INTO keys VALUES (2)").unwrap();
        second.send_query("INSERT INTO keys VALUES (2)");
        await_blocker(&mut control, &second, &first);
        first.query("ROLLBACK").unwrap();
        second.read_until_ready().unwrap();

        // An update waits behind FOR UPDATE and, in READ COMMITTED, applies
        // to the row version the lock holder committed.
        first.query("BEGIN").unwrap();
        first
            .query("SELECT v FROM accounts WHERE id = 1 FOR UPDATE")
            .unwrap();
        second.send_query("UPDATE accounts SET v = v + 1 WHERE id = 1");
        await_blocker(&mut control, &second, &first);
        first
            .query("UPDATE accounts SET v = 10 WHERE id = 1")
            .unwrap();
        first.query("COMMIT").unwrap();
        second.read_until_ready().unwrap();
        assert_eq!(control.value("SELECT v FROM accounts WHERE id = 1"), "11");

        // REPEATABLE READ cannot update a row changed after its snapshot.
        second
            .query("BEGIN ISOLATION LEVEL REPEATABLE READ")
            .unwrap();
        assert_eq!(second.value("SELECT v FROM accounts WHERE id = 2"), "0");
        first
            .query("UPDATE accounts SET v = 5 WHERE id = 2")
            .unwrap();
        assert_eq!(
            second
                .query("UPDATE accounts SET v = v + 1 WHERE id = 2")
                .unwrap_err(),
            (
                "40001".to_owned(),
                "could not serialize access due to concurrent update".to_owned()
            )
        );
        second.query("ROLLBACK").unwrap();

        // Crossed row locks: exactly one transaction fails with 40P01 and
        // the other completes.
        first.query("BEGIN").unwrap();
        second.query("BEGIN").unwrap();
        first
            .query("UPDATE accounts SET v = v + 1 WHERE id = 3")
            .unwrap();
        second
            .query("UPDATE accounts SET v = v + 1 WHERE id = 4")
            .unwrap();
        first.send_query("UPDATE accounts SET v = v + 1 WHERE id = 4");
        await_blocker(&mut control, &first, &second);
        let other = second.query("UPDATE accounts SET v = v + 1 WHERE id = 3");
        match other {
            Err((state, _)) => {
                assert_eq!(state, "40P01");
                second.query("ROLLBACK").unwrap();
                first.read_until_ready().unwrap();
                first.query("COMMIT").unwrap();
            }
            Ok(_) => {
                assert_eq!(first.read_until_ready().unwrap_err().0, "40P01");
                first.query("ROLLBACK").unwrap();
                second.query("COMMIT").unwrap();
            }
        }
        // The survivor changed both rows once; the victim changed neither.
        assert_eq!(
            control.value(
                "SELECT string_agg(v::text, ',' ORDER BY id) FROM accounts WHERE id IN (3, 4)"
            ),
            "1,1"
        );

        // A child row's foreign-key check holds a key share lock on its
        // parent: the parent's delete waits, then fails with 23503 once the
        // child commits, and succeeds once it rolls back.
        let parent_delete = |control: &mut TestClient,
                             first: &mut TestClient,
                             second: &mut TestClient,
                             account: u32,
                             commit: bool| {
            first.query("BEGIN").unwrap();
            first
                .query(&format!("INSERT INTO ledger VALUES (0, {account})"))
                .unwrap();
            second.send_query(&format!("DELETE FROM accounts WHERE id = {account}"));
            await_blocker(control, second, first);
            first
                .query(if commit { "COMMIT" } else { "ROLLBACK" })
                .unwrap();
            second.read_until_ready()
        };
        let outcome = parent_delete(&mut control, &mut first, &mut second, 9, true);
        assert_eq!(
            outcome.unwrap_err(),
            (
                "23503".to_owned(),
                "update or delete on table \"accounts\" violates foreign key constraint \
                 \"ledger_account_fkey\" on table \"ledger\""
                    .to_owned()
            )
        );
        parent_delete(&mut control, &mut first, &mut second, 10, false).unwrap();
        // A child insert waits for the parent's uncommitted delete, then
        // fails with 23503 once it commits, and succeeds once it rolls back.
        let child_insert = |control: &mut TestClient,
                            first: &mut TestClient,
                            second: &mut TestClient,
                            account: u32,
                            commit: bool| {
            first.query("BEGIN").unwrap();
            first
                .query(&format!("DELETE FROM ledger WHERE account = {account}"))
                .unwrap();
            first
                .query(&format!("DELETE FROM accounts WHERE id = {account}"))
                .unwrap();
            second.send_query(&format!("INSERT INTO ledger VALUES (0, {account})"));
            await_blocker(control, second, first);
            first
                .query(if commit { "COMMIT" } else { "ROLLBACK" })
                .unwrap();
            second.read_until_ready()
        };
        let outcome = child_insert(&mut control, &mut first, &mut second, 9, true);
        assert_eq!(
            outcome.unwrap_err(),
            (
                "23503".to_owned(),
                "insert or update on table \"ledger\" violates foreign key constraint \
                 \"ledger_account_fkey\""
                    .to_owned()
            )
        );
        child_insert(&mut control, &mut first, &mut second, 11, false).unwrap();
        assert_eq!(
            control.value(
                "SELECT (SELECT string_agg(id::text, ',') FROM accounts WHERE id > 8) || ' ' || \
                 (SELECT string_agg(account::text, ',') FROM ledger)"
            ),
            "11 11"
        );
        control.query("COMMIT").unwrap();
        drop((first, second));

        // Concurrent increments of one row and of separate rows, in
        // autocommit and in transaction blocks, serial keys, foreign-key
        // checks and a trigger's insert are all kept, and the writing
        // statements, their checks, triggers and commits run in shared steps
        // beside each other: none takes an exclusive step.
        let worker_steps = |name: &str| -> f64 {
            let metrics = fetch_metrics(operations);
            (0..4)
                .map(|worker| {
                    metric(
                        &metrics,
                        &format!("pos3ql_sql_worker_{name}_total{{worker=\"{worker}\"}}"),
                    )
                })
                .sum()
        };
        const WRITERS: usize = 4;
        const ROUNDS: usize = 25;
        let connections: Vec<_> = (0..WRITERS).map(|_| TestClient::connect(address)).collect();
        let shared_before = worker_steps("shared_steps");
        let steps_before = worker_steps("steps");
        let writers: Vec<_> = connections
            .into_iter()
            .enumerate()
            .map(|(writer, mut connection)| {
                std::thread::spawn(move || {
                    for round in 0..ROUNDS {
                        connection
                            .query("UPDATE accounts SET v = v + 1 WHERE id = 5")
                            .unwrap();
                        // A serial key takes its value beside other writers, a
                        // trigger inserts an audit row, and a foreign key's
                        // check locks its parent row, all in shared steps.
                        connection
                            .query(&format!("INSERT INTO events (writer) VALUES ({writer})"))
                            .unwrap();
                        connection
                            .query(&format!("INSERT INTO ledger VALUES ({round}, 5)"))
                            .unwrap();
                        connection.query("BEGIN").unwrap();
                        connection
                            .query(&format!(
                                "UPDATE accounts SET v = v + 1 WHERE id = {}",
                                6 + writer % 3
                            ))
                            .unwrap();
                        connection
                            .query(&format!(
                                "INSERT INTO keys VALUES ({})",
                                100 + writer * ROUNDS + round
                            ))
                            .unwrap();
                        connection.query("COMMIT").unwrap();
                    }
                    connection
                })
            })
            .collect();
        let connections: Vec<_> = writers
            .into_iter()
            .map(|writer| writer.join().unwrap())
            .collect();
        // Each round's seven statements and their commits ran shared.
        let shared = worker_steps("shared_steps") - shared_before;
        let exclusive = worker_steps("steps") - steps_before - shared;
        assert!(
            shared >= (WRITERS * ROUNDS * 7) as f64 && exclusive == 0.0,
            "writers ran {shared} shared and {exclusive} exclusive steps"
        );
        drop(connections);
        assert_eq!(
            control.value("SELECT v FROM accounts WHERE id = 5"),
            (WRITERS * ROUNDS).to_string()
        );
        assert_eq!(
            control.value("SELECT sum(v) FROM accounts WHERE id BETWEEN 6 AND 8"),
            (WRITERS * ROUNDS).to_string()
        );
        assert_eq!(
            control.value("SELECT count(*) FROM keys WHERE k >= 100"),
            (WRITERS * ROUNDS).to_string()
        );
        assert_eq!(
            control.value("SELECT count(DISTINCT id) || ' ' || max(id) FROM events"),
            format!("{0} {0}", WRITERS * ROUNDS)
        );
        assert_eq!(
            control.value("SELECT count(*) FROM ledger WHERE account = 5"),
            (WRITERS * ROUNDS).to_string()
        );
        assert_eq!(
            control.value("SELECT count(DISTINCT event) || ' ' || max(event) FROM audit"),
            format!("{0} {0}", WRITERS * ROUNDS)
        );
        assert_eq!(
            control
                .query("INSERT INTO ledger VALUES (0, 99)")
                .unwrap_err()
                .0,
            "23503"
        );
        drop(control);
        drop(server);
    }

    /// Readers share the SQL workers while a writer commits beside them: each
    /// reader sees the writer's committed rows grow, never a partial one;
    /// volatile and user-defined calls rerun exclusively and stay exact.
    #[test]
    fn shared_steps_read_beside_each_other_and_writers_stay_exact() {
        let (server, address, operations) = start_four_worker_server("shared-steps", |_| {});
        let mut control = TestClient::connect(address);
        control
            .query("CREATE TABLE facts (id int PRIMARY KEY, grp int, v bigint)")
            .unwrap();
        control
            .query("INSERT INTO facts SELECT g, g % 7, g * 3 FROM generate_series(1, 2000) g")
            .unwrap();
        control
            .query(
                "CREATE FUNCTION doubled(bigint) RETURNS bigint LANGUAGE plpgsql \
                 AS $$ BEGIN RETURN $1 * 2; END $$",
            )
            .unwrap();
        control
            .query("CREATE TABLE log (n int PRIMARY KEY)")
            .unwrap();

        const READERS: usize = 4;
        const ROUNDS: usize = 30;
        const WRITES: usize = 60;
        let writer = std::thread::spawn(move || {
            let mut connection = TestClient::connect(address);
            for n in 0..WRITES {
                connection
                    .query(&format!("INSERT INTO log VALUES ({n}), ({})", n + WRITES))
                    .unwrap();
            }
        });
        let readers: Vec<_> = (0..READERS)
            .map(|reader| {
                std::thread::spawn(move || {
                    let mut connection = TestClient::connect(address);
                    let mut seen = 0;
                    for round in 0..ROUNDS {
                        assert_eq!(
                            connection.value(
                                "SELECT sum(f.v) FROM facts f JOIN facts g USING (id) WHERE g.grp < 7"
                            ),
                            (3 * 2000 * 2001 / 2).to_string()
                        );
                        // The writer commits two rows at a time.
                        let logged: usize = connection
                            .value("SELECT count(*) FROM log")
                            .parse()
                            .unwrap();
                        assert!(logged.is_multiple_of(2) && logged >= seen, "{logged} after {seen}");
                        seen = logged;
                        // A read-only block runs and commits in shared steps;
                        // its snapshot holds while the writer commits.
                        connection
                            .query("BEGIN ISOLATION LEVEL REPEATABLE READ")
                            .unwrap();
                        let first = connection.value("SELECT count(*) FROM log");
                        std::thread::yield_now();
                        assert_eq!(connection.value("SELECT count(*) FROM log"), first);
                        connection.query("COMMIT").unwrap();
                        if round % 5 == reader % 5 {
                            assert_eq!(
                                connection.value("SELECT doubled(v) FROM facts WHERE id = 10"),
                                "60"
                            );
                            assert_eq!(connection.value("SELECT random() < 1"), "t");
                        }
                    }
                })
            })
            .collect();
        writer.join().unwrap();
        for reader in readers {
            reader.join().unwrap();
        }
        assert_eq!(
            control.value("SELECT count(*) FROM log"),
            (2 * WRITES).to_string()
        );
        let metrics = fetch_metrics(operations);
        let shared: f64 = (0..4)
            .map(|worker| {
                metric(
                    &metrics,
                    &format!("pos3ql_sql_worker_shared_steps_total{{worker=\"{worker}\"}}"),
                )
            })
            .sum();
        assert!(
            shared >= (READERS * ROUNDS) as f64,
            "readers ran in shared steps: {metrics}"
        );
        drop(control);
        drop(server);
    }

    #[test]
    fn settings_and_savepoints_keep_transactions_on_shared_workers() {
        use crate::config::{Config, TransactionMode};

        type Configure = fn(&mut Config);
        type Run = fn(&mut TestClient, &str) -> Result<QueryRows, (String, String)>;
        let modes: [(&str, Configure); 2] = [
            ("shared-savepoints-mvcc", |_| {}),
            ("shared-savepoints-locking", |config| {
                config.transaction_mode = TransactionMode::Locking;
            }),
        ];
        for (name, configure) in modes {
            let (server, address, operations) = start_four_worker_server(name, configure);
            let mut session = TestClient::connect(address);
            let mut peer = TestClient::connect(address);
            peer.query("CREATE TABLE changes (id int PRIMARY KEY)")
                .unwrap();
            let default_work_mem = peer.value("SHOW work_mem");
            let before = exclusive_worker_steps(operations);
            let protocols: [Run; 2] = [TestClient::query, TestClient::extended];
            for (id, execute) in protocols.into_iter().enumerate() {
                let insert = format!("INSERT INTO changes VALUES ({id})");
                for sql in [
                    "BEGIN",
                    "SET SESSION TRANSACTION READ ONLY, READ WRITE",
                    "SET work_mem = '8MB'",
                    "SAVEPOINT outer_point",
                    &insert,
                    "SET LOCAL work_mem = '16MB'",
                    "SET LOCAL SESSION CHARACTERISTICS AS TRANSACTION DEFERRABLE",
                    "SAVEPOINT inner_point",
                    "RELEASE SAVEPOINT inner_point",
                ] {
                    execute(&mut session, sql).unwrap_or_else(|error| panic!("{sql}: {error:?}"));
                }
                assert_eq!(session.value("SHOW work_mem"), "16MB");
                assert_eq!(session.value("SHOW default_transaction_deferrable"), "on");
                assert_eq!(session.value("SHOW transaction_deferrable"), "off");
                assert_eq!(peer.value("SHOW work_mem"), default_work_mem);
                assert_eq!(execute(&mut session, &insert).unwrap_err().0, "23505");
                execute(&mut session, "ROLLBACK TO SAVEPOINT outer_point").unwrap();
                assert_eq!(session.value("SHOW work_mem"), "8MB");
                assert_eq!(session.value("SHOW default_transaction_deferrable"), "off");
                peer.query(&insert).unwrap();
                execute(&mut session, "RELEASE SAVEPOINT outer_point").unwrap();
                execute(&mut session, "RESET work_mem").unwrap();
                execute(
                    &mut session,
                    &format!("INSERT INTO changes VALUES ({})", id + 2),
                )
                .unwrap();
                execute(&mut session, "COMMIT").unwrap();
                assert_eq!(session.value("SHOW work_mem"), default_work_mem);
            }
            assert_eq!(peer.value("SELECT count(*) FROM changes"), "4");
            assert_eq!(exclusive_worker_steps(operations), before, "{name}");
            drop(session);
            drop(peer);
            drop(server);
        }
    }

    #[test]
    fn copy_input_shares_workers_and_replays_the_waiting_row_only() {
        use crate::config::{Config, TransactionMode};

        type Configure = fn(&mut Config);
        let modes: [(&str, bool, Configure); 2] = [
            ("shared-copy-mvcc", false, |_| {}),
            ("shared-copy-locking", true, |config| {
                config.transaction_mode = TransactionMode::Locking;
            }),
        ];
        for (name, locking, configure) in modes {
            let (server, address, operations) = start_four_worker_server(name, configure);
            let mut observer = TestClient::connect(address);
            let mut blocker = TestClient::connect(address);
            let mut loader = TestClient::connect(address);
            observer
                .query("CREATE TABLE load_rows (id int PRIMARY KEY, payload text)")
                .unwrap();
            let before = exclusive_worker_steps(operations);
            for (base, extended) in [(0, false), (10, true)] {
                blocker
                    .query(&format!(
                        "BEGIN; INSERT INTO load_rows VALUES ({}, 'held')",
                        base + 2
                    ))
                    .unwrap();
                let command = "COPY load_rows FROM STDIN";
                loader.send_copy_command(command, extended);
                if locking {
                    // This mode protects writes with an exclusive table lock.
                    await_lock_waiters(&mut observer, 1);
                    assert_eq!(observer.value("SELECT 42"), "42");
                    blocker.query("ROLLBACK").unwrap();
                }
                loader.read_copy_in_response(command, extended);
                let input = format!(
                    "{}\tfirst\n{}\twaited\n{}\tlast",
                    base + 1,
                    base + 2,
                    base + 3
                );
                loader.send_copy_input(input.as_bytes(), input.len(), extended);
                if !locking {
                    await_lock_waiters(&mut observer, 1);
                    assert_eq!(observer.value("SELECT 42"), "42");
                    blocker.query("ROLLBACK").unwrap();
                }
                loader.read_until_ready().unwrap();
                let rows = observer
                    .query(&format!(
                        "SELECT payload FROM load_rows WHERE id BETWEEN {} AND {} ORDER BY id",
                        base + 1,
                        base + 3
                    ))
                    .unwrap();
                assert_eq!(
                    rows,
                    ["first", "waited", "last"].map(|value| vec![Some(value.to_owned())])
                );
            }

            loader.query("BEGIN; SAVEPOINT before_copy").unwrap();
            assert_eq!(
                loader
                    .copy_in(
                        "COPY load_rows FROM STDIN",
                        b"20\tundo\ninvalid\tbad\n",
                        4,
                        true
                    )
                    .unwrap_err()
                    .0,
                "22P02"
            );
            loader.query("ROLLBACK TO before_copy; COMMIT").unwrap();
            assert_eq!(
                observer.value("SELECT count(*) FROM load_rows WHERE id = 20"),
                "0"
            );

            loader
                .copy_in(
                    "COPY load_rows FROM STDIN WITH (FORMAT csv, HEADER MATCH)",
                    b"id,payload\n21,\"split\nline\"\n",
                    3,
                    false,
                )
                .unwrap();
            let mut binary = b"PGCOPY\n\xff\r\n\0".to_vec();
            binary.extend_from_slice(&[0; 8]);
            binary.extend_from_slice(&2_i16.to_be_bytes());
            binary.extend_from_slice(&4_i32.to_be_bytes());
            binary.extend_from_slice(&22_i32.to_be_bytes());
            binary.extend_from_slice(&6_i32.to_be_bytes());
            binary.extend_from_slice(b"binary");
            binary.extend_from_slice(&(-1_i16).to_be_bytes());
            loader
                .copy_in(
                    "COPY load_rows FROM STDIN (FORMAT binary)",
                    &binary,
                    3,
                    true,
                )
                .unwrap();
            assert_eq!(
                observer.value("SELECT payload FROM load_rows WHERE id = 21"),
                "split\nline"
            );
            assert_eq!(
                observer.value("SELECT payload FROM load_rows WHERE id = 22"),
                "binary"
            );
            assert_eq!(exclusive_worker_steps(operations), before, "{name}");

            if !locking {
                loader
                    .query(
                        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                    )
                    .unwrap();
                loader
                    .copy_in("COPY load_rows FROM STDIN", b"30\tserial", 4, false)
                    .unwrap();
                assert_eq!(
                    observer.value("SELECT payload FROM load_rows WHERE id = 30"),
                    "serial"
                );
                assert!(exclusive_worker_steps(operations) > before);
            }
            drop(loader);
            drop(blocker);
            drop(observer);
            drop(server);
        }
    }

    #[test]
    fn partitioned_copy_shares_workers_across_a_waiting_leaf() {
        use crate::config::{Config, TransactionMode};

        type Configure = fn(&mut Config);
        let modes: [(&str, Configure); 2] = [
            ("partition-copy-mvcc", |_| {}),
            ("partition-copy-locking", |config| {
                config.transaction_mode = TransactionMode::Locking;
            }),
        ];
        for (name, configure) in modes {
            let (_server, address, operations) = start_four_worker_server(name, configure);
            let mut observer = TestClient::connect(address);
            let mut blocker = TestClient::connect(address);
            let mut loader = TestClient::connect(address);
            observer
                .query(
                    "CREATE TABLE copy_tree (id int, payload text) PARTITION BY RANGE (id); \
                     CREATE TABLE copy_low PARTITION OF copy_tree FOR VALUES FROM (0) TO (100); \
                     ALTER TABLE copy_low ADD PRIMARY KEY (id); \
                     CREATE TABLE copy_branch PARTITION OF copy_tree \
                       FOR VALUES FROM (100) TO (200) PARTITION BY LIST (id); \
                     CREATE TABLE copy_high (payload text, id int PRIMARY KEY); \
                     ALTER TABLE copy_branch ATTACH PARTITION copy_high DEFAULT",
                )
                .unwrap();
            let before = exclusive_worker_steps(operations);
            for (base, extended) in [(0, false), (10, true)] {
                loader.begin_copy_in("COPY copy_tree (payload, id) FROM STDIN", extended);
                blocker
                    .query(&format!(
                        "BEGIN; INSERT INTO copy_high VALUES ('held', {})",
                        base + 102
                    ))
                    .unwrap();
                let input = format!(
                    "first\t{}\nwaited\t{}\nlast\t{}",
                    base + 1,
                    base + 102,
                    base + 3
                );
                loader.send_copy_input(input.as_bytes(), 5, extended);
                await_lock_waiters(&mut observer, 1);
                assert_eq!(observer.value("SELECT 42"), "42");
                blocker.query("ROLLBACK").unwrap();
                loader.read_until_ready().unwrap();
                assert_eq!(
                    observer
                        .query(&format!(
                            "SELECT payload FROM copy_tree WHERE id IN ({}, {}, {}) ORDER BY id",
                            base + 1,
                            base + 3,
                            base + 102
                        ))
                        .unwrap(),
                    ["first", "last", "waited"].map(|value| vec![Some(value.to_owned())])
                );
            }
            assert_eq!(observer.value("SELECT count(*) FROM copy_low"), "4");
            assert_eq!(observer.value("SELECT count(*) FROM copy_high"), "2");
            assert_eq!(exclusive_worker_steps(operations), before, "{name}");
        }
    }

    #[test]
    fn partitioned_copy_fires_inherited_triggers_after_flushing_earlier_rows() {
        let (_server, address, operations) =
            start_four_worker_server("partition-copy-trigger", |_| {});
        let mut observer = TestClient::connect(address);
        let mut loader = TestClient::connect(address);
        observer
            .query(
                "CREATE TABLE copy_tree (id int, payload text) PARTITION BY RANGE (id); \
                 CREATE TABLE copy_plain PARTITION OF copy_tree FOR VALUES FROM (0) TO (10); \
                 ALTER TABLE copy_plain ADD PRIMARY KEY (id); \
                 CREATE TABLE copy_branch PARTITION OF copy_tree \
                   FOR VALUES FROM (10) TO (20) PARTITION BY LIST (id); \
                 CREATE TABLE copy_triggered PARTITION OF copy_branch DEFAULT; \
                 CREATE TABLE copy_audit (id int); \
                 CREATE FUNCTION audit_copy_row() RETURNS trigger LANGUAGE plpgsql AS \
                   'BEGIN IF NEW.id = 18 THEN RAISE EXCEPTION ''trigger ran before flush''; END IF; \
                    INSERT INTO copy_audit VALUES (NEW.id); RETURN NEW; END'; \
                 CREATE TRIGGER copy_leaf_audit BEFORE INSERT ON copy_branch \
                   FOR EACH ROW EXECUTE FUNCTION audit_copy_row()",
            )
            .unwrap();
        let before = exclusive_worker_steps(operations);
        loader.begin_copy_in("COPY copy_tree FROM STDIN", true);
        assert_eq!(exclusive_worker_steps(operations), before);
        loader.send_copy_input(b"1\tfirst\n11\taudited\n2\tlast", 32, true);
        loader.read_until_ready().unwrap();
        assert_eq!(exclusive_worker_steps(operations), before);
        assert_eq!(observer.value("SELECT count(*) FROM copy_tree"), "3");
        assert_eq!(
            observer
                .query("SELECT id FROM copy_audit ORDER BY id")
                .unwrap(),
            [vec![Some("11".to_owned())]]
        );

        let error = loader
            .copy_in(
                "COPY copy_tree FROM STDIN",
                b"1\tduplicate\n18\tmust not fire\n",
                64,
                false,
            )
            .unwrap_err();
        assert_eq!(error.0, "23505", "{error:?}");
        assert!(error.1.contains("copy_plain_pkey"), "{error:?}");
        assert_eq!(observer.value("SELECT count(*) FROM copy_tree"), "3");

        loader
            .copy_in("COPY copy_triggered FROM STDIN", b"12\tdirect\n", 3, true)
            .unwrap();
        assert_eq!(
            observer
                .query("SELECT id FROM copy_audit ORDER BY id")
                .unwrap(),
            [vec![Some("11".to_owned())], vec![Some("12".to_owned())]]
        );
        assert_eq!(exclusive_worker_steps(operations), before);
    }

    #[test]
    fn copy_keeps_completed_insert_triggers_when_an_after_trigger_waits() {
        let (_server, address, operations) = start_four_worker_server("copy-trigger-wait", |_| {});
        let mut observer = TestClient::connect(address);
        let mut blocker = TestClient::connect(address);
        let mut loader = TestClient::connect(address);
        observer
            .query(
                "CREATE TABLE copy_target (id int PRIMARY KEY, payload int); \
                 CREATE TABLE copy_lookup (value int); INSERT INTO copy_lookup VALUES (10); \
                 CREATE TABLE copy_gate (id int PRIMARY KEY, n int); \
                 INSERT INTO copy_gate VALUES (1, 0); \
                 CREATE TABLE copy_audit (stage int, id int, observed int); \
                 CREATE FUNCTION copy_before_statement() RETURNS trigger LANGUAGE plpgsql AS \
                   'BEGIN INSERT INTO copy_audit VALUES (0, 0, 0); RETURN NULL; END'; \
                 CREATE FUNCTION copy_before_row() RETURNS trigger LANGUAGE plpgsql AS \
                   'BEGIN NEW.payload := NEW.payload + 1; RETURN NEW; END'; \
                 CREATE FUNCTION copy_after_row() RETURNS trigger LANGUAGE plpgsql AS \
                   'BEGIN IF NEW.id = 2 THEN UPDATE copy_gate SET n = n + 1 WHERE id = 1; END IF; \
                    INSERT INTO copy_audit SELECT 1, NEW.id, value FROM copy_lookup; \
                    EXECUTE ''INSERT INTO copy_audit SELECT 2, $1, value FROM copy_lookup'' USING NEW.id; \
                    RETURN NULL; END'; \
                 CREATE FUNCTION copy_after_statement() RETURNS trigger LANGUAGE plpgsql AS \
                   'BEGIN INSERT INTO copy_audit SELECT 3, count(*)::int, sum(payload)::int \
                    FROM copied; RETURN NULL; END'; \
                 CREATE TRIGGER copy_bs BEFORE INSERT ON copy_target \
                   FOR EACH STATEMENT EXECUTE FUNCTION copy_before_statement(); \
                 CREATE TRIGGER copy_br BEFORE INSERT ON copy_target \
                   FOR EACH ROW EXECUTE FUNCTION copy_before_row(); \
                 CREATE TRIGGER copy_ar AFTER INSERT ON copy_target \
                   FOR EACH ROW EXECUTE FUNCTION copy_after_row(); \
                 CREATE TRIGGER copy_as AFTER INSERT ON copy_target REFERENCING NEW TABLE AS copied \
                   FOR EACH STATEMENT EXECUTE FUNCTION copy_after_statement()",
            )
            .unwrap();
        let before = exclusive_worker_steps(operations);
        for (isolation, second_value) in [("READ COMMITTED", "20"), ("REPEATABLE READ", "10")] {
            observer
                .query(
                    "DELETE FROM copy_target; DELETE FROM copy_audit; \
                     UPDATE copy_lookup SET value = 10; UPDATE copy_gate SET n = 0",
                )
                .unwrap();
            blocker
                .query("BEGIN; SELECT id FROM copy_gate WHERE id = 1 FOR UPDATE")
                .unwrap();
            loader
                .query(&format!("BEGIN ISOLATION LEVEL {isolation}"))
                .unwrap();
            loader.begin_copy_in("COPY copy_target FROM STDIN", true);
            loader.send_copy_input(b"1\t10\n2\t20\n", 3, true);
            await_lock_waiters(&mut observer, 1);
            observer.query("UPDATE copy_lookup SET value = 20").unwrap();
            blocker.query("ROLLBACK").unwrap();
            loader.read_until_ready().unwrap();
            loader.query("COMMIT").unwrap();
            assert_eq!(observer.value("SELECT n FROM copy_gate"), "1");
            assert_eq!(
                observer
                    .query("SELECT stage, id, observed FROM copy_audit ORDER BY stage, id")
                    .unwrap(),
                [
                    ["0", "0", "0"],
                    ["1", "1", "10"],
                    ["1", "2", second_value],
                    ["2", "1", "10"],
                    ["2", "2", second_value],
                    ["3", "2", "32"],
                ]
                .map(|row| row.map(|value| Some(value.to_owned())).to_vec()),
                "{isolation}"
            );
        }
        assert_eq!(exclusive_worker_steps(operations), before);
    }

    #[test]
    fn copy_view_resumes_after_statement_triggers_without_replaying_them() {
        let (_server, address, _) = start_four_worker_server("copy-view-trigger-wait", |_| {});
        let mut observer = TestClient::connect(address);
        let mut blocker = TestClient::connect(address);
        let mut loader = TestClient::connect(address);
        observer
            .query(
                "CREATE TABLE copy_rows (id int PRIMARY KEY); \
                 CREATE VIEW copy_input AS SELECT id FROM copy_rows; \
                 CREATE TABLE copy_gate (id int PRIMARY KEY, n int); \
                 INSERT INTO copy_gate VALUES (1, 0); \
                 CREATE SEQUENCE copy_firings; \
                 CREATE FUNCTION copy_row() RETURNS trigger LANGUAGE plpgsql AS \
                   'BEGIN INSERT INTO copy_rows VALUES (NEW.id); RETURN NULL; END'; \
                 CREATE FUNCTION copy_record_firing() RETURNS trigger LANGUAGE plpgsql AS \
                   'BEGIN PERFORM nextval(''copy_firings''); RETURN NULL; END'; \
                 CREATE FUNCTION copy_wait_and_count() RETURNS trigger LANGUAGE plpgsql AS \
                   'BEGIN PERFORM nextval(''copy_firings''); \
                    UPDATE copy_gate SET n = n + 1 WHERE id = 1; RETURN NULL; END'; \
                 CREATE TRIGGER copy_row INSTEAD OF INSERT ON copy_input \
                   FOR EACH ROW EXECUTE FUNCTION copy_row(); \
                 CREATE TRIGGER first_after AFTER INSERT ON copy_input \
                   FOR EACH STATEMENT EXECUTE FUNCTION copy_record_firing(); \
                 CREATE TRIGGER second_after AFTER INSERT ON copy_input \
                   FOR EACH STATEMENT EXECUTE FUNCTION copy_wait_and_count()",
            )
            .unwrap();
        blocker
            .query("BEGIN; SELECT id FROM copy_gate WHERE id = 1 FOR UPDATE")
            .unwrap();
        loader.begin_copy_in("COPY copy_input FROM STDIN", false);
        loader.send_copy_input(b"1\n2\n", 2, false);
        await_lock_waiters(&mut observer, 1);
        assert_eq!(observer.value("SELECT last_value FROM copy_firings"), "2");
        assert_eq!(observer.value("SELECT count(*) FROM copy_rows"), "0");

        blocker.query("ROLLBACK").unwrap();
        loader.read_until_ready().unwrap();
        assert_eq!(observer.value("SELECT count(*) FROM copy_rows"), "2");
        assert_eq!(observer.value("SELECT n FROM copy_gate"), "1");
        assert_eq!(observer.value("SELECT last_value FROM copy_firings"), "2");
    }

    #[test]
    fn foreign_copy_buffers_on_shared_workers_before_sending_each_window() {
        use std::io::Write;

        let (port, commands) = crate::sql::foreign::test_server::scripted_server();
        let (_server, address, operations) =
            start_four_worker_server("copy-foreign-window", |_| {});
        let mut observer = TestClient::connect(address);
        let mut loader = TestClient::connect(address);
        observer
            .query(&format!(
                "CREATE EXTENSION postgres_fdw; CREATE SEQUENCE copy_parsed; \
                 CREATE SERVER copy_remote FOREIGN DATA WRAPPER postgres_fdw \
                   OPTIONS (host '127.0.0.1', port '{port}', dbname 'remote', sslmode 'disable'); \
                 CREATE USER MAPPING FOR CURRENT_USER SERVER copy_remote OPTIONS (user 'remote'); \
                 CREATE TABLE copy_mixed (id int, token bigint DEFAULT nextval('copy_parsed')) \
                   PARTITION BY RANGE (id); \
                 CREATE FOREIGN TABLE copy_foreign PARTITION OF copy_mixed \
                   FOR VALUES FROM (0) TO (2000) SERVER copy_remote OPTIONS (batch_size '1000'); \
                 CREATE TABLE copy_local PARTITION OF copy_mixed FOR VALUES FROM (2000) TO (3000); \
                 CREATE FUNCTION keep_copy_row() RETURNS trigger LANGUAGE plpgsql AS \
                   'BEGIN RETURN NEW; END'; \
                 CREATE TRIGGER copy_local_keep BEFORE INSERT ON copy_local \
                   FOR EACH ROW EXECUTE FUNCTION keep_copy_row()"
            ))
            .unwrap();

        let before = exclusive_worker_steps(operations);
        loader.begin_copy_in("COPY copy_mixed (id) FROM STDIN", false);
        // A nonterminal CopyData message leaves the remote window queued.
        loader.stream.write_all(b"d\0\0\0\x08\x31\n\x32\n").unwrap();
        for _ in 0..2000 {
            if observer.value("SELECT last_value FROM copy_parsed") == "2" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(observer.value("SELECT last_value FROM copy_parsed"), "2");
        assert!(commands.lock().unwrap().is_empty());
        assert_eq!(exclusive_worker_steps(operations), before);
        loader.send_copy_input(b"2001\n3", 3, false);
        loader.read_until_ready().unwrap();
        assert!(exclusive_worker_steps(operations) > before);
        assert_eq!(observer.value("SELECT last_value FROM copy_parsed"), "4");
        assert_eq!(observer.value("SELECT token FROM copy_local"), "3");

        // Filling a foreign window parks before consuming the threshold
        // row. The next row must get a fresh sequence value after that retry.
        let input = (1..=1001).map(|id| format!("{id}\n")).collect::<String>();
        loader
            .copy_in(
                "COPY copy_foreign (id) FROM STDIN",
                input.as_bytes(),
                53,
                true,
            )
            .unwrap();
        assert_eq!(observer.value("SELECT last_value FROM copy_parsed"), "1005");
        let log = commands.lock().unwrap();
        let batch_sizes = log
            .iter()
            .flatten()
            .filter(|command| command.starts_with("INSERT "))
            .map(|command| command.matches("($").count())
            .collect::<Vec<_>>();
        assert_eq!(batch_sizes, [2, 1, 1000, 1]);
    }

    #[test]
    fn copy_foreign_keys_share_workers_until_their_constraint_boundary() {
        use crate::config::{Config, TransactionMode};

        type Configure = fn(&mut Config);
        let modes: [(&str, bool, Configure); 2] = [
            ("copy-fk-mvcc", false, |_| {}),
            ("copy-fk-locking", true, |config| {
                config.transaction_mode = TransactionMode::Locking;
            }),
        ];
        for (name, locking, configure) in modes {
            let (_server, address, operations) = start_four_worker_server(name, configure);
            let mut observer = TestClient::connect(address);
            let mut blocker = TestClient::connect(address);
            let mut loader = TestClient::connect(address);
            observer
                .query(
                    "CREATE TABLE copy_parent (id int PRIMARY KEY); \
                     INSERT INTO copy_parent VALUES (1), (2), (3); \
                     CREATE TABLE copy_child (id int, parent int REFERENCES copy_parent) \
                       PARTITION BY RANGE (id); \
                     CREATE TABLE copy_child_low PARTITION OF copy_child \
                       FOR VALUES FROM (0) TO (10); \
                     CREATE TABLE copy_child_high PARTITION OF copy_child \
                       FOR VALUES FROM (10) TO (20); \
                     CREATE TABLE copy_deferred_parent (id int PRIMARY KEY); \
                     CREATE TABLE copy_deferred (id int PRIMARY KEY, parent int \
                       REFERENCES copy_deferred_parent DEFERRABLE INITIALLY DEFERRED)",
                )
                .unwrap();
            let before = exclusive_worker_steps(operations);
            for (base, extended) in [(0, false), (10, true)] {
                blocker
                    .query("BEGIN; SELECT id FROM copy_parent WHERE id = 2 FOR UPDATE")
                    .unwrap();
                loader.begin_copy_in("COPY copy_child FROM STDIN", extended);
                let input = format!("{}\t1\n{}\t2", base + 1, base + 2);
                loader.send_copy_input(input.as_bytes(), 3, extended);
                await_lock_waiters(&mut observer, 1);
                assert_eq!(observer.value("SELECT 42"), "42");
                blocker.query("ROLLBACK").unwrap();
                loader.read_until_ready().unwrap();
                let invalid = format!("{},1\n{},99\n", base + 3, base + 4);
                assert_eq!(
                    loader
                        .copy_in(
                            "COPY copy_child FROM STDIN (FORMAT csv, ON_ERROR ignore)",
                            invalid.as_bytes(),
                            3,
                            extended,
                        )
                        .unwrap_err()
                        .0,
                    "23503"
                );
            }
            if !locking {
                // Both rows use the same constraint. The second check must
                // keep its snapshot when the first check runs again.
                blocker
                    .query(
                        "BEGIN; DELETE FROM copy_parent WHERE id = 3; \
                         INSERT INTO copy_parent VALUES (3)",
                    )
                    .unwrap();
                loader.begin_copy_in("COPY copy_child FROM STDIN", false);
                loader.send_copy_input(b"5\t1\n6\t3\n", 3, false);
                await_lock_waiters(&mut observer, 1);
                blocker.query("COMMIT").unwrap();
                assert_eq!(loader.read_until_ready().unwrap_err().0, "23503");
            }
            assert_eq!(observer.value("SELECT count(*) FROM copy_child"), "4");
            assert_eq!(exclusive_worker_steps(operations), before, "{name}");

            loader.query("BEGIN").unwrap();
            loader
                .copy_in("COPY copy_deferred FROM STDIN", b"1\t10\n", 2, false)
                .unwrap();
            loader
                .copy_in("COPY copy_deferred FROM STDIN", b"2\t11", 2, true)
                .unwrap();
            assert_eq!(exclusive_worker_steps(operations), before, "{name}");
            loader
                .query("INSERT INTO copy_deferred_parent VALUES (10), (11); COMMIT")
                .unwrap();
            for extended in [false, true] {
                assert_eq!(
                    loader
                        .copy_in("COPY copy_deferred FROM STDIN", b"3\t99\n", 3, extended)
                        .unwrap_err()
                        .0,
                    "23503"
                );
            }
            assert_eq!(observer.value("SELECT count(*) FROM copy_deferred"), "2");
        }
    }

    #[test]
    fn copy_exclusion_checks_wait_for_pending_inserts_and_deletes() {
        let (_server, address, operations) = start_four_worker_server("copy-exclusion", |_| {});
        let mut observer = TestClient::connect(address);
        let mut blocker = TestClient::connect(address);
        let mut loader = TestClient::connect(address);
        let mut unique_loader = TestClient::connect(address);
        observer
            .query(
                "CREATE TABLE copy_booking (slot int4range, active bool, \
                   CONSTRAINT no_overlap EXCLUDE USING gist (slot WITH &&) WHERE (active)); \
                 CREATE TABLE copy_reused_key (id int PRIMARY KEY); \
                 INSERT INTO copy_reused_key VALUES (1); \
                 CREATE TABLE copy_deferred_booking (slot int4range, \
                   EXCLUDE USING gist (slot WITH &&) DEFERRABLE INITIALLY DEFERRED)",
            )
            .unwrap();
        let before = exclusive_worker_steps(operations);
        for (finish, extended) in [("ROLLBACK", false), ("COMMIT", true)] {
            blocker
                .query("BEGIN; INSERT INTO copy_booking VALUES ('[1,5)', true)")
                .unwrap();
            loader.begin_copy_in("COPY copy_booking FROM STDIN", extended);
            loader.send_copy_input(b"[3,7)\ttrue\n[3,7)\tfalse", 4, extended);
            await_lock_waiters(&mut observer, 1);
            assert_eq!(observer.value("SELECT 42"), "42");
            blocker.query(finish).unwrap();
            if extended {
                assert_eq!(loader.read_until_ready().unwrap_err().0, "23P01");
            } else {
                loader.read_until_ready().unwrap();
                observer.query("DELETE FROM copy_booking").unwrap();
            }
        }
        blocker
            .query("BEGIN; DELETE FROM copy_booking WHERE active; DELETE FROM copy_reused_key")
            .unwrap();
        loader.begin_copy_in("COPY copy_booking FROM STDIN", false);
        loader.send_copy_input(b"[3,7)\ttrue\n", 3, false);
        await_lock_waiters(&mut observer, 1);
        unique_loader.begin_copy_in("COPY copy_reused_key FROM STDIN", true);
        unique_loader.send_copy_input(b"1\n", 1, true);
        await_lock_waiters(&mut observer, 2);
        blocker.query("COMMIT").unwrap();
        loader.read_until_ready().unwrap();
        unique_loader.read_until_ready().unwrap();
        assert_eq!(observer.value("SELECT slot FROM copy_booking"), "[3,7)");
        assert_eq!(observer.value("SELECT id FROM copy_reused_key"), "1");

        blocker
            .query("BEGIN; INSERT INTO copy_deferred_booking VALUES ('[1,5)')")
            .unwrap();
        loader.query("BEGIN").unwrap();
        loader
            .copy_in("COPY copy_deferred_booking FROM STDIN", b"[3,7)\n", 3, true)
            .unwrap();
        assert_eq!(exclusive_worker_steps(operations), before);
        blocker.query("COMMIT").unwrap();
        assert_eq!(loader.query("COMMIT").unwrap_err().0, "23P01");
        assert_eq!(
            observer.value("SELECT slot FROM copy_deferred_booking"),
            "[1,5)"
        );
    }

    #[test]
    fn copy_computed_indexes_replay_key_effects_across_a_wait() {
        let (_server, address, operations) = start_four_worker_server("copy-index-keys", |_| {});
        let mut observer = TestClient::connect(address);
        let mut blocker = TestClient::connect(address);
        let mut loader = TestClient::connect(address);
        observer
            .query(
                "CREATE SEQUENCE copy_key_calls; \
                 CREATE FUNCTION copy_observed_key(n int) RETURNS int LANGUAGE sql IMMUTABLE AS \
                   'SELECT n + 0 * nextval(''public.copy_key_calls'')::int'; \
                 CREATE TABLE copy_indexed (id int, active bool) PARTITION BY RANGE (id); \
                 CREATE TABLE copy_indexed_leaf PARTITION OF copy_indexed \
                   FOR VALUES FROM (-100) TO (100); \
                 CREATE INDEX copy_observed ON copy_indexed_leaf (copy_observed_key(id)) \
                   WHERE active; \
                 CREATE UNIQUE INDEX copy_active_key ON copy_indexed_leaf (abs(id)) WHERE active; \
                 CREATE TABLE copy_index_error (id int); \
                 CREATE INDEX copy_division ON copy_index_error ((10 / id))",
            )
            .unwrap();
        let before = exclusive_worker_steps(operations);
        for (base, calls, binary) in [(0i32, 0, false), (10, 4, true)] {
            blocker
                .query(&format!(
                    "BEGIN; INSERT INTO copy_indexed VALUES ({}, true)",
                    base + 2
                ))
                .unwrap();
            let rows = [
                (base + 1, true),
                (-(base + 2), true),
                (base + 2, false),
                (base + 3, true),
            ];
            if binary {
                let mut data = b"PGCOPY\n\xff\r\n\0".to_vec();
                data.extend_from_slice(&[0; 8]);
                for (id, active) in rows {
                    data.extend_from_slice(&2i16.to_be_bytes());
                    data.extend_from_slice(&4i32.to_be_bytes());
                    data.extend_from_slice(&id.to_be_bytes());
                    data.extend_from_slice(&1i32.to_be_bytes());
                    data.push(u8::from(active));
                }
                data.extend_from_slice(&(-1i16).to_be_bytes());
                loader.begin_copy_in("COPY copy_indexed FROM STDIN (FORMAT binary)", true);
                loader.send_copy_input(&data, 5, true);
            } else {
                let data = rows
                    .map(|(id, active)| format!("{id}\t{active}"))
                    .join("\n");
                loader.begin_copy_in("COPY copy_indexed FROM STDIN", false);
                loader.send_copy_input(data.as_bytes(), 5, false);
            }
            await_lock_waiters(&mut observer, 1);
            assert_eq!(
                observer.value("SELECT last_value FROM copy_key_calls"),
                (calls + 3).to_string()
            );
            blocker.query("ROLLBACK").unwrap();
            loader.read_until_ready().unwrap();
            assert_eq!(
                observer.value("SELECT last_value FROM copy_key_calls"),
                (calls + 4).to_string()
            );
        }
        assert_eq!(observer.value("SELECT count(*) FROM copy_indexed"), "8");
        assert_eq!(
            observer.value("SELECT count(*) FROM copy_indexed WHERE active"),
            "6"
        );
        for (sql, input, state) in [
            (
                "COPY copy_index_error FROM STDIN",
                &b"0\ninvalid\n"[..],
                "22P02",
            ),
            (
                "COPY copy_index_error FROM STDIN (ON_ERROR ignore)",
                &b"0\n"[..],
                "22012",
            ),
        ] {
            assert_eq!(loader.copy_in(sql, input, 3, true).unwrap_err().0, state);
        }
        assert_eq!(observer.value("SELECT count(*) FROM copy_index_error"), "0");
        assert_eq!(exclusive_worker_steps(operations), before);
    }

    #[test]
    fn copy_named_types_follow_input_rules_and_report_hard_errors() {
        let (_server, address, operations) = start_four_worker_server("copy-named-input", |_| {});
        let mut observer = TestClient::connect(address);
        let mut loader = TestClient::connect(address);
        observer
            .query(
                "CREATE DOMAIN copy_positive AS int CHECK (10 / VALUE > 0); \
                 CREATE TYPE copy_state AS ENUM ('ready', 'sent'); \
                 CREATE TYPE copy_item AS (code int, state copy_state); \
                 CREATE TABLE copy_named (id int, amount copy_positive, item copy_item); \
                 CREATE INDEX copy_named_amount ON copy_named ((amount * 2)) WHERE id > 0; \
                 CREATE FUNCTION copy_assignment(text) RETURNS int LANGUAGE sql IMMUTABLE \
                   AS 'SELECT 99'; \
                 CREATE CAST (text AS int) WITH FUNCTION copy_assignment(text) AS ASSIGNMENT",
            )
            .unwrap();
        assert_eq!(observer.value("SELECT '2'::text::int"), "99");
        let before = exclusive_worker_steps(operations);
        let sql = "COPY copy_named FROM STDIN (ON_ERROR ignore)";
        loader
            .copy_in(
                sql,
                b"1\t2\t(7,ready)\n2\t-2\t(8,sent)\n3\t3\t(9,sent)",
                5,
                false,
            )
            .unwrap();
        assert_eq!(
            loader
                .copy_in(sql, b"4\t2\t(10,ready)\n5\t0\t(11,sent)\n", 4, true)
                .unwrap_err()
                .0,
            "22012"
        );
        assert_eq!(
            observer
                .query("SELECT id, amount, item FROM copy_named ORDER BY id")
                .unwrap(),
            [["1", "2", "(7,ready)"], ["3", "3", "(9,sent)"]]
                .map(|row| row.map(|value| Some(value.to_owned())).to_vec())
        );
        assert_eq!(exclusive_worker_steps(operations), before);
    }

    #[test]
    fn copy_temporary_and_unlogged_tables_share_workers() {
        let (_server, address, operations) =
            start_four_worker_server("copy-local-relations", |_| {});
        let mut loader = TestClient::connect(address);
        let mut observer = TestClient::connect(address);
        loader
            .query(
                "CREATE TEMP TABLE copy_temp (id int) ON COMMIT DELETE ROWS; \
                 CREATE UNLOGGED TABLE copy_unlogged (id int PRIMARY KEY)",
            )
            .unwrap();
        let before = exclusive_worker_steps(operations);
        loader.query("BEGIN").unwrap();
        loader
            .copy_in("COPY copy_temp FROM STDIN", b"1\n2\n", 2, false)
            .unwrap();
        assert_eq!(loader.value("SELECT count(*) FROM copy_temp"), "2");
        loader.query("COMMIT").unwrap();
        assert_eq!(loader.value("SELECT count(*) FROM copy_temp"), "0");
        loader
            .copy_in("COPY copy_unlogged FROM STDIN", b"3\n4", 2, true)
            .unwrap();
        assert_eq!(observer.value("SELECT count(*) FROM copy_unlogged"), "2");
        assert_eq!(exclusive_worker_steps(operations), before);
    }

    #[test]
    fn copy_expressions_share_workers_and_replay_sequence_defaults() {
        use crate::config::{Config, TransactionMode};

        type Configure = fn(&mut Config);
        let modes: [(&str, bool, Configure); 2] = [
            ("copy-expressions-mvcc", false, |_| {}),
            ("copy-expressions-locking", true, |config| {
                config.transaction_mode = TransactionMode::Locking;
            }),
        ];
        for (name, locking, configure) in modes {
            let (_server, address, operations) = start_four_worker_server(name, configure);
            let mut observer = TestClient::connect(address);
            let mut blocker = TestClient::connect(address);
            let mut loader = TestClient::connect(address);
            observer
                .query(
                    "CREATE SEQUENCE copy_tokens START WITH 100; \
                     CREATE TABLE copy_values (id int PRIMARY KEY, payload text DEFAULT 'kept', \
                       token bigint DEFAULT nextval('copy_tokens'), \
                       marker bigint GENERATED BY DEFAULT AS IDENTITY (START WITH 10), \
                       doubled int GENERATED ALWAYS AS (id * 2) STORED, \
                       CHECK (length(payload) > 0))",
                )
                .unwrap();
            let before = exclusive_worker_steps(operations);
            for (base, offset, extended) in [(0, 0, false), (10, 4, true)] {
                blocker
                    .query(&format!(
                        "BEGIN; INSERT INTO copy_values (id, payload, token, marker) \
                         VALUES ({}, 'held', 0, 0)",
                        base + 2
                    ))
                    .unwrap();
                let command = "COPY copy_values (id, payload) FROM STDIN \
                               (FORMAT csv, DEFAULT 'DEFAULT') WHERE payload <> 'skip'";
                loader.send_copy_command(command, extended);
                if locking {
                    await_lock_waiters(&mut observer, 1);
                    assert_eq!(observer.value("SELECT 42"), "42");
                    blocker.query("ROLLBACK").unwrap();
                }
                loader.read_copy_in_response(command, extended);
                let input = format!(
                    "{},DEFAULT\n{},waited\n{},skip\n{},last",
                    base + 1,
                    base + 2,
                    base + 3,
                    base + 4
                );
                loader.send_copy_input(input.as_bytes(), 5, extended);
                if !locking {
                    await_lock_waiters(&mut observer, 1);
                    assert_eq!(observer.value("SELECT 42"), "42");
                    blocker.query("ROLLBACK").unwrap();
                }
                loader.read_until_ready().unwrap();
                let rows = observer
                    .query(&format!(
                        "SELECT payload, token, marker, doubled FROM copy_values \
                         WHERE id BETWEEN {} AND {} ORDER BY id",
                        base + 1,
                        base + 4
                    ))
                    .unwrap();
                assert_eq!(
                    rows,
                    [("kept", 0, 1), ("waited", 1, 2), ("last", 3, 4)].map(
                        |(value, consumed, id)| vec![
                            Some(value.to_owned()),
                            Some((100 + offset + consumed).to_string()),
                            Some((10 + offset + consumed).to_string()),
                            Some(((base + id) * 2).to_string())
                        ]
                    )
                );
            }
            assert_eq!(
                loader
                    .copy_in(
                        "COPY copy_values (id, payload) FROM STDIN (FORMAT csv, ON_ERROR ignore)",
                        b"21,ok\n22,\"\"\n",
                        4,
                        true,
                    )
                    .unwrap_err()
                    .0,
                "23514"
            );
            assert_eq!(observer.value("SELECT count(*) FROM copy_values"), "6");
            assert_eq!(exclusive_worker_steps(operations), before, "{name}");
        }
    }

    #[test]
    fn copy_expression_calls_promote_before_effects() {
        let (_server, address, operations) =
            start_four_worker_server("copy-expression-effects", |_| {});
        let mut observer = TestClient::connect(address);
        let mut loader = TestClient::connect(address);
        observer
            .query(
                "CREATE EXTENSION postgres_fdw; CREATE SEQUENCE copy_tokens; \
                 CREATE TABLE copy_values (id int PRIMARY KEY, \
                                           token bigint DEFAULT nextval('copy_tokens')); \
                 CREATE TABLE copy_audit (id int); \
                 CREATE FUNCTION audit_copy_value(value int) RETURNS boolean LANGUAGE plpgsql AS \
                   'BEGIN INSERT INTO copy_audit VALUES (value); RETURN true; END'",
            )
            .unwrap();
        for (first, predicate) in [
            (
                1,
                "CASE WHEN id = 2 THEN audit_copy_value(id) ELSE true END",
            ),
            (4, "CASE WHEN id = 5 THEN random() >= 0 ELSE true END"),
            (
                7,
                "CASE WHEN id = 8 THEN NOT postgres_fdw_disconnect_all() ELSE true END",
            ),
        ] {
            let before = exclusive_worker_steps(operations);
            let copy = format!("COPY copy_values (id) FROM STDIN WHERE {predicate}");
            loader.begin_copy_in(&copy, true);
            assert_eq!(exclusive_worker_steps(operations), before);
            let data = format!("{first}\n{}\n{}\n", first + 1, first + 2);
            loader.send_copy_input(data.as_bytes(), data.len(), true);
            loader.read_until_ready().unwrap();
            assert!(exclusive_worker_steps(operations) > before);
        }
        assert_eq!(
            observer.query("SELECT id FROM copy_audit").unwrap(),
            [vec![Some("2".to_owned())]]
        );
        assert_eq!(
            observer
                .query("SELECT id, token FROM copy_values ORDER BY id")
                .unwrap(),
            ["1", "2", "3", "4", "5", "6", "7", "8", "9"]
                .map(|value| vec![Some(value.to_owned()), Some(value.to_owned())])
        );
    }

    #[test]
    fn shared_session_identity_keeps_permissions_and_savepoint_state() {
        let (server, address, operations) = start_four_worker_server("shared-identity", |_| {});
        let mut client = TestClient::connect(address);
        let mut peer = TestClient::connect(address);
        peer.query(
            "CREATE ROLE worker_login; CREATE ROLE worker_reader; CREATE ROLE worker_denied; \
             GRANT worker_reader TO worker_login WITH INHERIT FALSE, SET TRUE; \
             CREATE TABLE protected (value int); INSERT INTO protected VALUES (73); \
             GRANT SELECT ON protected TO worker_reader",
        )
        .unwrap();
        let before = exclusive_worker_steps(operations);
        let identity = "SELECT current_user::text || ':' || session_user::text";

        type Query = fn(&mut TestClient, &str) -> Result<QueryRows, (String, String)>;
        let protocols: [Query; 2] = [TestClient::query, TestClient::extended];
        for execute in protocols {
            for statement in [
                "BEGIN",
                "SET SESSION AUTHORIZATION worker_login",
                "SAVEPOINT before_role",
                "SET LOCAL ROLE worker_reader",
            ] {
                execute(&mut client, statement)
                    .unwrap_or_else(|error| panic!("{statement}: {error:?}"));
            }
            assert_eq!(client.value(identity), "worker_reader:worker_login");
            assert_eq!(
                execute(&mut client, "SHOW ROLE").unwrap(),
                vec![vec![Some("worker_reader".to_owned())]]
            );
            assert_eq!(
                execute(&mut client, "SHOW SESSION AUTHORIZATION").unwrap(),
                vec![vec![Some("worker_login".to_owned())]]
            );
            let settings =
                "SELECT current_setting('role') || ':' || current_setting('session_authorization')";
            assert_eq!(client.value(settings), "worker_reader:worker_login");
            assert_eq!(peer.value(settings), "none:postgres");
            assert_eq!(peer.value(identity), "postgres:postgres");
            assert_eq!(client.value("SELECT value FROM protected"), "73");
            let denied = execute(&mut client, "SET ROLE worker_denied").unwrap_err();
            assert_eq!(denied.0, "42501");
            execute(&mut client, "ROLLBACK TO SAVEPOINT before_role").unwrap();
            assert_eq!(client.value(identity), "worker_login:worker_login");
            assert_eq!(client.value(settings), "none:worker_login");
            execute(&mut client, "SET ROLE worker_reader").unwrap();
            execute(&mut client, "RESET ROLE").unwrap();
            assert_eq!(client.value(identity), "worker_login:worker_login");
            let denied = execute(&mut client, "SELECT value FROM protected").unwrap_err();
            assert_eq!(denied.0, "42501");
            execute(&mut client, "ROLLBACK TO SAVEPOINT before_role").unwrap();
            execute(&mut client, "RESET SESSION AUTHORIZATION").unwrap();
            assert_eq!(client.value(identity), "postgres:postgres");
            assert_eq!(client.value(settings), "none:postgres");
            execute(&mut client, "COMMIT").unwrap();

            execute(&mut client, "SET ROLE postgres").unwrap();
            execute(&mut client, "RESET ALL").unwrap();
            assert_eq!(client.value(settings), "postgres:postgres");
            execute(&mut client, "RESET ROLE").unwrap();
            assert_eq!(client.value(settings), "none:postgres");

            for reset in ["RESET ROLE", "SET ROLE NONE"] {
                execute(&mut client, "BEGIN").unwrap();
                execute(&mut client, "SET LOCAL SESSION AUTHORIZATION worker_login").unwrap();
                execute(&mut client, reset).unwrap();
                assert_eq!(client.value(identity), "worker_login:worker_login");
                execute(&mut client, "COMMIT").unwrap();
                assert_eq!(client.value(identity), "postgres:postgres");
            }
        }
        assert_eq!(exclusive_worker_steps(operations), before);
        drop(client);
        drop(peer);
        drop(server);
    }

    #[test]
    fn identity_settings_keep_assigned_names_after_role_renames() {
        let (server, address, _) = start_four_worker_server("identity-rename", |_| {});
        let mut client = TestClient::connect(address);
        let mut peer = TestClient::connect(address);
        peer.query("CREATE ROLE rename_selection; CREATE ROLE rename_authorization")
            .unwrap();
        client.query("SET ROLE rename_selection").unwrap();
        peer.query("ALTER ROLE rename_selection RENAME TO new_selection")
            .unwrap();
        assert_eq!(
            client.value("SELECT current_setting('role') || ':' || current_user::text"),
            "rename_selection:new_selection"
        );
        client
            .extended("SET SESSION AUTHORIZATION rename_authorization")
            .unwrap();
        peer.query("ALTER ROLE rename_authorization RENAME TO new_authorization")
            .unwrap();
        assert_eq!(
            client.value("SHOW SESSION AUTHORIZATION"),
            "rename_authorization"
        );
        assert_eq!(
            client.value(
                "SELECT current_setting('session_authorization') || ':' || session_user::text"
            ),
            "rename_authorization:new_authorization"
        );
        client.extended("RESET SESSION AUTHORIZATION").unwrap();
        assert_eq!(client.value("SHOW SESSION AUTHORIZATION"), "postgres");
        drop(client);
        drop(peer);
        drop(server);
    }

    #[test]
    fn shared_snapshot_import_keeps_exported_rows_after_expiration() {
        let (server, address, operations) = start_four_worker_server("shared-snapshot", |_| {});
        let mut writer = TestClient::connect(address);
        writer
            .query("CREATE TABLE snapshot_rows (id int); INSERT INTO snapshot_rows VALUES (1)")
            .unwrap();
        let mut simple = TestClient::connect(address);
        let mut extended = TestClient::connect(address);
        let mut exporter = TestClient::connect_with(address, b"replication\0database\0");
        let exported = exporter
            .query("CREATE_REPLICATION_SLOT worker_snapshot LOGICAL pgoutput EXPORT_SNAPSHOT")
            .unwrap();
        let snapshot = exported[0][2].as_ref().unwrap().replace('\'', "''");
        let begin = "BEGIN ISOLATION LEVEL REPEATABLE READ";
        let import = format!("SET TRANSACTION SNAPSHOT '{snapshot}'");
        let read = "SELECT id FROM snapshot_rows";
        let mut implicit = TestClient::connect(address);
        let before = exclusive_worker_steps(operations);
        simple.query(begin).unwrap();
        extended.extended(begin).unwrap();
        simple.query(&import).unwrap();
        extended.extended(&import).unwrap();
        writer.query("UPDATE snapshot_rows SET id = 2").unwrap();
        implicit
            .query("SET default_transaction_isolation = 'repeatable read'")
            .unwrap();
        assert_eq!(
            implicit.value(&format!(
                "SET SESSION TRANSACTION SNAPSHOT '{snapshot}'; {read}"
            )),
            "1"
        );
        assert_eq!(implicit.value(read), "2");
        assert_eq!(exclusive_worker_steps(operations), before);

        exporter.query("IDENTIFY_SYSTEM").unwrap();
        let before = exclusive_worker_steps(operations);
        assert_eq!(simple.value(read), "1");
        assert_eq!(
            extended.extended(read).unwrap(),
            vec![vec![Some("1".to_owned())]]
        );
        assert_eq!(writer.value(read), "2");
        simple.query("COMMIT").unwrap();
        extended.extended("COMMIT").unwrap();
        extended.extended(begin).unwrap();
        assert_eq!(extended.extended(&import).unwrap_err().0, "42704");
        extended.extended("ROLLBACK").unwrap();
        assert_eq!(exclusive_worker_steps(operations), before);
        drop(simple);
        drop(extended);
        drop(implicit);
        drop(exporter);
        drop(writer);
        drop(server);
    }

    /// Commits wait for a free `commit_queue_slots` slot instead of
    /// failing: more sessions than slots commit at once on four workers
    /// while publication goes to object storage, and every commit succeeds
    /// exactly once, as PostgreSQL's commits do.
    #[test]
    fn commits_wait_for_a_free_commit_queue_slot() {
        let (server, address, _operations) = start_four_worker_server("commit-slots", |config| {
            config.commit_queue_slots = 1;
            config.object_store_on = true;
            config.wal_upload = true;
            config.wal_upload_sync = true;
            config.wal_upload_buffer_bytes = 1 << 20;
        });
        let mut control = TestClient::connect(address);
        control
            .query("CREATE TABLE ledger (client int, n int, PRIMARY KEY (client, n))")
            .unwrap();
        const CLIENTS: usize = 6;
        const COMMITS: usize = 40;
        let clients: Vec<_> = (0..CLIENTS)
            .map(|client| {
                std::thread::spawn(move || {
                    let mut session = TestClient::connect(address);
                    for n in 0..COMMITS {
                        let statement = if n % 2 == 0 {
                            format!("INSERT INTO ledger VALUES ({client}, {n})")
                        } else {
                            format!("BEGIN; INSERT INTO ledger VALUES ({client}, {n}); COMMIT")
                        };
                        session
                            .query(&statement)
                            .unwrap_or_else(|error| panic!("{statement}: {error:?}"));
                    }
                })
            })
            .collect();
        for client in clients {
            client.join().unwrap();
        }
        assert_eq!(
            control.value("SELECT count(*) FROM ledger"),
            (CLIENTS * COMMITS).to_string()
        );
        drop(control);
        drop(server);
    }

    /// A statement that resets protocol state (`DISCARD PLANS` from
    /// PL/pgSQL) and then parks on a row lock carries the reset with its
    /// connection: the step ends cleanly, another session's steps run on
    /// the handle meanwhile, and the resumed statement applies it.
    #[test]
    fn parked_protocol_reset_moves_with_its_connection() {
        let (server, address, _operations) = start_four_worker_server("parked-reset", |_| {});
        let mut control = TestClient::connect(address);
        control
            .query("CREATE TABLE gate (id int PRIMARY KEY, v int); INSERT INTO gate VALUES (1, 0)")
            .unwrap();
        let mut waiter = TestClient::connect(address);
        waiter
            .query("PREPARE kept AS SELECT v FROM gate WHERE id = 1")
            .unwrap();
        control
            .query("BEGIN; UPDATE gate SET v = 1 WHERE id = 1")
            .unwrap();
        let blocked = std::thread::spawn(move || {
            let result = waiter.query(
                "DO $$ BEGIN EXECUTE 'DISCARD PLANS'; \
                 UPDATE gate SET v = v + 10 WHERE id = 1; END $$",
            );
            (waiter, result)
        });
        let mut observer = TestClient::connect(address);
        await_lock_waiters(&mut observer, 1);
        for _ in 0..20 {
            assert_eq!(observer.value("SELECT count(*) FROM gate"), "1");
        }
        control.query("COMMIT").unwrap();
        let (mut waiter, result) = blocked.join().unwrap();
        result.unwrap();
        assert_eq!(waiter.value("EXECUTE kept"), "11");
        drop(waiter);
        drop(observer);
        drop(control);
        drop(server);
    }

    /// Logical replication output runs on the reactor between batches, on a
    /// borrowed query workspace: a walsender streams a commit made on the
    /// SQL workers as pgoutput Begin, Relation, Insert and Commit.
    #[test]
    fn logical_replication_streams_from_the_reactor() {
        use std::io::Write;
        let (server, address, _operations) = start_four_worker_server("replication-output", |_| {});
        let mut control = TestClient::connect(address);
        control
            .query("CREATE TABLE changes (id int PRIMARY KEY); CREATE PUBLICATION changes_pub FOR TABLE changes")
            .unwrap();
        let mut walsender = TestClient::connect_with(address, b"replication\0database\0");
        walsender
            .query("CREATE_REPLICATION_SLOT changes LOGICAL pgoutput")
            .unwrap();
        let start = "START_REPLICATION SLOT changes LOGICAL 0/0 \
                     (proto_version '1', publication_names 'changes_pub')";
        let mut message = vec![b'Q'];
        message.extend_from_slice(&((start.len() + 5) as u32).to_be_bytes());
        message.extend_from_slice(start.as_bytes());
        message.push(0);
        walsender.stream.write_all(&message).unwrap();
        loop {
            let (kind, payload) = walsender.message();
            assert_ne!(kind, b'E', "{}", String::from_utf8_lossy(&payload));
            if kind == b'W' {
                break;
            }
        }
        control.query("INSERT INTO changes VALUES (1)").unwrap();
        let mut decoded = Vec::new();
        while decoded.last() != Some(&b'C') {
            let (kind, payload) = walsender.message();
            assert_eq!(kind, b'd', "{}", String::from_utf8_lossy(&payload));
            // XLogData: 'w', start, end and send time, then one pgoutput message.
            if payload[0] == b'w' {
                decoded.push(payload[25]);
            }
        }
        assert_eq!(decoded, b"BRIC");
        drop(walsender);
        drop(control);
        drop(server);
    }

    /// CREATE SUBSCRIPTION connects to its publisher from the reactor; the
    /// failed connection's outcome wakes the waiting statement, which
    /// reports it, after the reactor has returned its borrowed workspace.
    #[test]
    fn subscription_connect_failures_wake_their_statement() {
        let (server, address, _operations) = start_four_worker_server("sub-refused", |_| {});
        let refused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = refused.local_addr().unwrap().port();
        drop(refused);
        let mut session = TestClient::connect(address);
        for round in 0..3 {
            let error = session
                .extended(&format!(
                    "CREATE SUBSCRIPTION refused_{round} CONNECTION \
                     'host=127.0.0.1 port={port} user=postgres dbname=postgres sslmode=disable' \
                     PUBLICATION nothing"
                ))
                .unwrap_err();
            assert!(error.0.starts_with("08"), "round {round}: {error:?}");
            assert_eq!(session.value("SELECT 1"), "1");
        }
        drop(session);
        drop(server);
    }

    /// Statements start beside commits that install: a reader or block that
    /// selects its snapshot while another transaction's commit installs
    /// waits for it, through both protocols, and never sees the wait.
    #[test]
    fn statements_wait_for_installing_commits() {
        let (server, address, _operations) = start_four_worker_server("install-wait", |config| {
            config.max_prepared_transactions = 8;
        });
        let mut control = TestClient::connect(address);
        control
            .query(
                "CREATE SEQUENCE install_ids; \
                 CREATE TABLE install_rows (client int, row int, id bigint); \
                 CREATE TABLE install_counts (client int PRIMARY KEY, transactions int); \
                 INSERT INTO install_counts SELECT g, 0 FROM generate_series(0, 5) g",
            )
            .unwrap();
        let clients: Vec<_> = (0..6)
            .map(|client| {
                std::thread::spawn(move || {
                    let mut session = TestClient::connect(address);
                    let mut run = |sql: &str| {
                        session
                            .extended(sql)
                            .unwrap_or_else(|error| panic!("client {client}: {sql}: {error:?}"))
                    };
                    let mut acknowledged = 0;
                    for row in 0..60 {
                        let insert = format!(
                            "INSERT INTO install_rows VALUES ({client}, {row}, \
                             nextval('install_ids')) RETURNING id"
                        );
                        match (row + client) % 5 {
                            0 | 1 => {
                                run(&insert);
                            }
                            2 => {
                                run("BEGIN");
                                run(&format!(
                                    "UPDATE install_counts SET transactions = transactions + 1 \
                                     WHERE client = {client}"
                                ));
                                run(&insert);
                                if row % 2 == 0 {
                                    run(&format!("PREPARE TRANSACTION 'install_{client}_{row}'"));
                                    run(&format!("COMMIT PREPARED 'install_{client}_{row}'"));
                                } else {
                                    run("COMMIT");
                                }
                            }
                            3 => {
                                let rows = run(&format!(
                                    "SELECT count(*) FROM install_rows WHERE client = {client}"
                                ));
                                assert_eq!(rows[0][0].as_deref(), Some(&*acknowledged.to_string()));
                                continue;
                            }
                            _ => {
                                run("BEGIN ISOLATION LEVEL REPEATABLE READ");
                                run("DECLARE scan CURSOR FOR SELECT g FROM generate_series(1, 300) g");
                                assert_eq!(run("FETCH 200 FROM scan").len(), 200);
                                assert_eq!(run("FETCH 200 FROM scan").len(), 100);
                                run("COMMIT");
                                continue;
                            }
                        }
                        acknowledged += 1;
                    }
                })
            })
            .collect();
        for client in clients {
            client.join().unwrap();
        }
        assert_eq!(
            control.value("SELECT count(*) = count(DISTINCT id) FROM install_rows"),
            "t"
        );
        drop(control);
        drop(server);
    }

    /// A row trigger fired by a writing statement on a SQL worker runs, in
    /// the statement's shared step, PL/pgSQL whose domain literal's check
    /// calls a volatile function, which needs the exclusive step: the body
    /// parks at that statement, resumes there exclusively without repeating
    /// its earlier effects, and completes as in PostgreSQL 18, with the
    /// memtable in memory and forced to spill (fixture
    /// `265_trigger_input_visibility.sql`). Each run uses a new
    /// session: PL/pgSQL coerces the literal and checks the domain when it
    /// first plans the statement, so a session checks it once.
    #[test]
    fn trigger_bodies_wait_for_the_exclusive_step() {
        fn plain(_: &mut crate::config::Config) {}
        fn spill(config: &mut crate::config::Config) {
            config.object_store_on = true;
            config.memtable_bytes = 256 << 10;
        }
        let setup = [
            "CREATE TABLE trigger_input_rows(id integer PRIMARY KEY)",
            "CREATE TABLE trigger_input_audit(stage text, visible integer, value integer)",
            "CREATE SEQUENCE trigger_input_ticks",
            "CREATE FUNCTION trigger_input_check(v integer) RETURNS boolean \
             LANGUAGE plpgsql VOLATILE AS $$ \
             BEGIN \
                 INSERT INTO trigger_input_audit VALUES \
                     ('check', (SELECT count(*) FROM trigger_input_rows), v); \
                 RETURN v > 0 AND (SELECT count(*) FROM trigger_input_rows) = 1; \
             END $$",
            "CREATE DOMAIN trigger_input_positive AS integer CHECK(trigger_input_check(VALUE))",
            "CREATE FUNCTION trigger_input_after() RETURNS trigger LANGUAGE plpgsql VOLATILE AS $$ \
             DECLARE marker text := repeat('a', 8192); \
             BEGIN \
                 PERFORM nextval('trigger_input_ticks'); \
                 INSERT INTO trigger_input_audit VALUES \
                     ('before', (SELECT count(*) FROM trigger_input_rows), 0); \
                 FOR counter IN 1..1 LOOP \
                     marker := marker || counter::text; \
                     PERFORM '{1}'::trigger_input_positive[]; \
                     INSERT INTO trigger_input_audit VALUES \
                         ('after', (SELECT count(*) FROM trigger_input_rows), length(marker)); \
                 END LOOP; \
                 RETURN NEW; \
             END $$",
            "CREATE TRIGGER trigger_input_after AFTER INSERT ON trigger_input_rows \
             FOR EACH ROW EXECUTE FUNCTION trigger_input_after()",
        ];
        let check = "SELECT (SELECT count(*) FROM trigger_input_rows), \
                     (SELECT count(*) FROM trigger_input_audit), \
                     (SELECT count(*) FROM trigger_input_audit WHERE stage = 'before'), \
                     (SELECT count(*) FROM trigger_input_audit WHERE stage = 'check'), \
                     (SELECT count(*) FROM trigger_input_audit WHERE stage = 'after'), \
                     (SELECT min(visible) FROM trigger_input_audit), \
                     (SELECT value FROM trigger_input_audit WHERE stage = 'after'), \
                     nextval('trigger_input_ticks')";
        let expected: Vec<Option<String>> = ["1", "3", "1", "1", "1", "1", "8193", "2"]
            .into_iter()
            .map(|value| Some(value.to_owned()))
            .collect();
        type Run = fn(&mut TestClient, &str) -> Result<QueryRows, (String, String)>;
        type Configure = fn(&mut crate::config::Config);
        let configurations: [(&str, Configure); 2] =
            [("trigger-wait", plain), ("trigger-wait-spill", spill)];
        for (name, configure) in configurations {
            let (server, address, operations) = start_four_worker_server(name, configure);
            let worker_steps = |name: &str| -> f64 {
                let metrics = fetch_metrics(operations);
                (0..4)
                    .map(|worker| {
                        metric(
                            &metrics,
                            &format!("pos3ql_sql_worker_{name}_total{{worker=\"{worker}\"}}"),
                        )
                    })
                    .sum()
            };
            let mut control = TestClient::connect(address);
            for statement in setup {
                control.query(statement).unwrap();
            }
            let runs: [(&str, Run); 2] = [
                ("simple", TestClient::query),
                ("extended", TestClient::extended),
            ];
            for (protocol, run) in runs {
                control
                    .query(
                        "TRUNCATE trigger_input_rows, trigger_input_audit; \
                         ALTER SEQUENCE trigger_input_ticks RESTART",
                    )
                    .unwrap();
                let mut session = TestClient::connect(address);
                let shared_before = worker_steps("shared_steps");
                let steps_before = worker_steps("steps");
                run(&mut session, "INSERT INTO trigger_input_rows VALUES (1)")
                    .unwrap_or_else(|error| panic!("{name} {protocol}: {error:?}"));
                // The insert and its body ran shared up to the domain check,
                // and only the rest of the body ran exclusively.
                let shared = worker_steps("shared_steps") - shared_before;
                let exclusive = worker_steps("steps") - steps_before - shared;
                assert!(
                    shared >= 1.0 && exclusive == 1.0,
                    "{name} {protocol}: {shared} shared and {exclusive} exclusive steps"
                );
                assert_eq!(
                    session.query(check).unwrap(),
                    std::slice::from_ref(&expected),
                    "{name} {protocol}"
                );
            }
            drop(control);
            drop(server);
        }
    }

    /// A trigger body's domain literal, in a `PERFORM` or an assignment,
    /// takes a sequence value in its check before the check's volatile
    /// function waits for the exclusive step: the resumed binding reuses that
    /// value instead of taking another, so the values match PostgreSQL
    /// 18.7's `before:1,check:2,check:3,after:4`.
    #[test]
    fn trigger_body_waits_reuse_sequence_values() {
        let setup = [
            "CREATE TABLE seq_rows(id integer PRIMARY KEY)",
            "CREATE TABLE seq_audit(stage text, tick bigint)",
            "CREATE SEQUENCE seq_checks",
            "CREATE FUNCTION seq_check(v integer) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ \
             BEGIN INSERT INTO seq_audit VALUES ('check', currval('seq_checks')); \
             RETURN v > 0; END $$",
            "CREATE DOMAIN seq_positive AS integer \
             CHECK (nextval('seq_checks') > 0 AND seq_check(VALUE))",
            "CREATE FUNCTION seq_after() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN END $$",
            "CREATE TRIGGER seq_after AFTER INSERT ON seq_rows \
             FOR EACH ROW EXECUTE FUNCTION seq_after()",
        ];
        let check = "SELECT string_agg(stage || ':' || tick, ',' ORDER BY tick, stage), \
                     (SELECT last_value FROM seq_checks) FROM seq_audit";
        let expected = vec![
            Some("before:1,check:2,check:3,after:4".to_owned()),
            Some("4".to_owned()),
        ];
        type Run = fn(&mut TestClient, &str) -> Result<QueryRows, (String, String)>;
        let (server, address, _operations) = start_four_worker_server("trigger-seq", |_| {});
        let mut control = TestClient::connect(address);
        for statement in setup {
            control.query(statement).unwrap();
        }
        let bodies = [
            ("perform", "PERFORM '{1,2}'::seq_positive[];"),
            ("assignment", "checked := '{1,2}'::seq_positive[];"),
        ];
        let runs: [(&str, Run); 2] = [
            ("simple", TestClient::query),
            ("extended", TestClient::extended),
        ];
        for (form, statement) in bodies {
            control
                .query(&format!(
                    "CREATE OR REPLACE FUNCTION seq_after() RETURNS trigger \
                     LANGUAGE plpgsql AS $$ \
                     DECLARE checked seq_positive[]; \
                     BEGIN \
                         INSERT INTO seq_audit VALUES ('before', nextval('seq_checks')); \
                         {statement} \
                         INSERT INTO seq_audit VALUES ('after', nextval('seq_checks')); \
                         RETURN NEW; \
                     END $$"
                ))
                .unwrap();
            for (protocol, run) in runs {
                control
                    .query("TRUNCATE seq_rows, seq_audit; ALTER SEQUENCE seq_checks RESTART")
                    .unwrap();
                // A new session plans the literal, so its check runs again.
                let mut session = TestClient::connect(address);
                run(&mut session, "INSERT INTO seq_rows VALUES (1)")
                    .unwrap_or_else(|error| panic!("{form} {protocol}: {error:?}"));
                assert_eq!(
                    session.query(check).unwrap(),
                    std::slice::from_ref(&expected),
                    "{form} {protocol}"
                );
            }
        }
        drop(control);
        drop(server);
    }

    /// Referential actions fire the child's statement and row triggers on
    /// SQL workers exactly as PostgreSQL 18.7 does
    /// (`274_referential_action_queries.sql`): each cascade's BEFORE
    /// STATEMENT trigger runs its body, with the memtable in memory and
    /// forced to spill, on both protocols.
    #[test]
    fn referential_actions_fire_child_statement_triggers() {
        fn plain(_: &mut crate::config::Config) {}
        fn spill(config: &mut crate::config::Config) {
            config.object_store_on = true;
            config.memtable_bytes = 256 << 10;
        }
        let trace = "CREATE FUNCTION trace() RETURNS trigger LANGUAGE plpgsql AS $$ \
             DECLARE n int; \
             BEGIN \
               IF tg_level = 'STATEMENT' THEN \
                 IF tg_when = 'AFTER' AND tg_op = 'DELETE' THEN \
                   EXECUTE 'SELECT count(*) FROM old_rows' INTO n; \
                 ELSIF tg_when = 'AFTER' AND tg_op = 'UPDATE' THEN \
                   EXECUTE 'SELECT count(*) FROM new_rows' INTO n; \
                 END IF; \
                 RAISE NOTICE '% % % % rows=%', tg_table_name, tg_when, tg_level, tg_op, n; \
                 RETURN NULL; \
               END IF; \
               RAISE NOTICE '% % % % % -> %', tg_table_name, tg_when, tg_level, tg_op, old, new; \
               IF tg_op = 'DELETE' THEN RETURN old; END IF; \
               RETURN new; \
             END $$";
        let tables = [
            "DROP TABLE IF EXISTS c, p",
            "CREATE TABLE p(id int PRIMARY KEY)",
            "CREATE TABLE c(id int, pid int REFERENCES p ON DELETE CASCADE ON UPDATE SET NULL)",
            "CREATE TRIGGER c_bs BEFORE DELETE OR UPDATE ON c \
             FOR EACH STATEMENT EXECUTE FUNCTION trace()",
            "CREATE TRIGGER c_br BEFORE DELETE OR UPDATE ON c \
             FOR EACH ROW EXECUTE FUNCTION trace()",
            "CREATE TRIGGER c_ar AFTER DELETE OR UPDATE ON c \
             FOR EACH ROW EXECUTE FUNCTION trace()",
            "CREATE TRIGGER c_as AFTER DELETE ON c REFERENCING OLD TABLE AS old_rows \
             FOR EACH STATEMENT EXECUTE FUNCTION trace()",
            "CREATE TRIGGER c_asu AFTER UPDATE ON c REFERENCING NEW TABLE AS new_rows \
             FOR EACH STATEMENT EXECUTE FUNCTION trace()",
            "CREATE TRIGGER p_as AFTER DELETE ON p REFERENCING OLD TABLE AS old_rows \
             FOR EACH STATEMENT EXECUTE FUNCTION trace()",
            "CREATE TRIGGER p_ar AFTER DELETE ON p FOR EACH ROW EXECUTE FUNCTION trace()",
            "INSERT INTO p VALUES (1), (2), (3), (4)",
            "INSERT INTO c VALUES (10, 1), (11, 1), (20, 2), (30, 3), (40, 4)",
        ];
        // The notices PostgreSQL 18.7 sends for each statement.
        let statements: [(&str, &[&str]); 3] = [
            (
                "DELETE FROM p WHERE id <= 2",
                &[
                    "c BEFORE STATEMENT DELETE rows=<NULL>",
                    "c BEFORE ROW DELETE (10,1) -> <NULL>",
                    "c BEFORE ROW DELETE (11,1) -> <NULL>",
                    "p AFTER ROW DELETE (1) -> <NULL>",
                    "c BEFORE ROW DELETE (20,2) -> <NULL>",
                    "p AFTER ROW DELETE (2) -> <NULL>",
                    "p AFTER STATEMENT DELETE rows=2",
                    "c AFTER ROW DELETE (10,1) -> <NULL>",
                    "c AFTER ROW DELETE (11,1) -> <NULL>",
                    "c AFTER ROW DELETE (20,2) -> <NULL>",
                    "c AFTER STATEMENT DELETE rows=3",
                ],
            ),
            (
                "UPDATE p SET id = id + 10 WHERE id >= 3",
                &[
                    "c BEFORE STATEMENT UPDATE rows=<NULL>",
                    "c BEFORE ROW UPDATE (30,3) -> (30,)",
                    "c BEFORE ROW UPDATE (40,4) -> (40,)",
                    "c AFTER ROW UPDATE (30,3) -> (30,)",
                    "c AFTER ROW UPDATE (40,4) -> (40,)",
                    "c AFTER STATEMENT UPDATE rows=2",
                ],
            ),
            (
                "DELETE FROM p WHERE id = 13",
                &[
                    "c BEFORE STATEMENT DELETE rows=<NULL>",
                    "p AFTER ROW DELETE (13) -> <NULL>",
                    "p AFTER STATEMENT DELETE rows=1",
                    "c AFTER STATEMENT DELETE rows=0",
                ],
            ),
        ];
        type Run = fn(&mut TestClient, &str) -> Result<QueryRows, (String, String)>;
        type Configure = fn(&mut crate::config::Config);
        let configurations: [(&str, Configure); 2] =
            [("ri-triggers", plain), ("ri-triggers-spill", spill)];
        for (name, configure) in configurations {
            let (server, address, _operations) = start_four_worker_server(name, configure);
            let mut control = TestClient::connect(address);
            control.query(trace).unwrap();
            let runs: [(&str, Run); 2] = [
                ("simple", TestClient::query),
                ("extended", TestClient::extended),
            ];
            for (protocol, run) in runs {
                for statement in tables {
                    control.query(statement).unwrap();
                }
                let mut session = TestClient::connect(address);
                for (statement, expected) in statements {
                    session.notices.clear();
                    run(&mut session, statement)
                        .unwrap_or_else(|error| panic!("{name} {protocol} {statement}: {error:?}"));
                    assert_eq!(session.notices, expected, "{name} {protocol} {statement}");
                }
                assert_eq!(
                    session
                        .query("SELECT string_agg(id || ':' || coalesce(pid::text, ''), ',' ORDER BY id) FROM c")
                        .unwrap(),
                    [vec![Some("30:,40:".to_owned())]],
                    "{name} {protocol}"
                );
            }
            drop(control);
            drop(server);
        }
    }

    /// A referential action's BEFORE STATEMENT trigger whose body waits
    /// for the exclusive step before its first statement (a volatile
    /// `DECLARE` default) and again inside it still runs its whole body once,
    /// and so does its BEFORE ROW trigger, which waits after the statement
    /// trigger ran, as in PostgreSQL 18.7: the statement trigger counts as
    /// fired only once its body has run.
    #[test]
    fn waiting_referential_statement_triggers_run_once() {
        let setup = [
            "CREATE FUNCTION bs() RETURNS trigger LANGUAGE plpgsql AS $$ \
             DECLARE r float := random(); \
             BEGIN \
               RAISE NOTICE 'bs % % start', tg_table_name, tg_op; \
               PERFORM random(); \
               RAISE NOTICE 'bs % % end', tg_table_name, tg_op; \
               RETURN NULL; \
             END $$",
            "CREATE FUNCTION br() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN \
               RAISE NOTICE 'br % % start', tg_op, old.id; \
               PERFORM random(); \
               RAISE NOTICE 'br % % end', tg_op, old.id; \
               IF tg_op = 'DELETE' THEN RETURN old; END IF; \
               RETURN new; \
             END $$",
        ];
        let tables = [
            "DROP TABLE IF EXISTS c2, p2",
            "CREATE TABLE p2(id int PRIMARY KEY)",
            "CREATE TABLE c2(id int, pid int REFERENCES p2 ON DELETE CASCADE \
             ON UPDATE SET NULL)",
            "CREATE TRIGGER c2_br BEFORE DELETE OR UPDATE ON c2 \
             FOR EACH ROW EXECUTE FUNCTION br()",
            "CREATE TRIGGER c2_bs BEFORE DELETE OR UPDATE ON c2 \
             FOR EACH STATEMENT EXECUTE FUNCTION bs()",
            "INSERT INTO p2 VALUES (1), (2)",
            "INSERT INTO c2 VALUES (10, 1), (20, 2)",
        ];
        let statements: [(&str, &[&str]); 2] = [
            (
                "DELETE FROM p2 WHERE id = 1",
                &[
                    "bs c2 DELETE start",
                    "bs c2 DELETE end",
                    "br DELETE 10 start",
                    "br DELETE 10 end",
                ],
            ),
            (
                "UPDATE p2 SET id = 12 WHERE id = 2",
                &[
                    "bs c2 UPDATE start",
                    "bs c2 UPDATE end",
                    "br UPDATE 20 start",
                    "br UPDATE 20 end",
                ],
            ),
        ];
        type Run = fn(&mut TestClient, &str) -> Result<QueryRows, (String, String)>;
        let (server, address, _operations) = start_four_worker_server("ri-wait", |_| {});
        let mut control = TestClient::connect(address);
        for statement in setup {
            control.query(statement).unwrap();
        }
        let runs: [(&str, Run); 2] = [
            ("simple", TestClient::query),
            ("extended", TestClient::extended),
        ];
        for (protocol, run) in runs {
            for statement in tables {
                control.query(statement).unwrap();
            }
            let mut session = TestClient::connect(address);
            for (statement, expected) in statements {
                session.notices.clear();
                run(&mut session, statement)
                    .unwrap_or_else(|error| panic!("{protocol} {statement}: {error:?}"));
                assert_eq!(session.notices, expected, "{protocol} {statement}");
            }
            assert_eq!(
                session
                    .query(
                        "SELECT string_agg(id || ':' || coalesce(pid::text, ''), ',' \
                         ORDER BY id) FROM c2"
                    )
                    .unwrap(),
                [vec![Some("20:".to_owned())]],
                "{protocol}"
            );
        }
        drop(control);
        drop(server);
    }

    /// A parent change through an updatable view, or on a table with rules
    /// for other events, runs its ON DELETE and ON UPDATE CASCADE actions at
    /// statement end, over both protocols, as PostgreSQL 18.7 does.
    #[test]
    fn referential_actions_run_through_views_and_rule_tables() {
        let (server, address, _operations) = start_four_worker_server("view-rule-actions", |_| {});
        type Run = fn(&mut TestClient, &str) -> Result<QueryRows, (String, String)>;
        let runs: [(&str, Run); 2] = [
            ("simple", TestClient::query),
            ("extended", TestClient::extended),
        ];
        for (protocol, run) in runs {
            let mut session = TestClient::connect(address);
            for statement in [
                "DROP TABLE IF EXISTS c, p CASCADE",
                "CREATE TABLE p(id integer PRIMARY KEY)",
                "CREATE TABLE c(id integer PRIMARY KEY, parent integer REFERENCES p \
                 ON DELETE CASCADE ON UPDATE CASCADE)",
                "INSERT INTO p SELECT generate_series(1, 6)",
                "INSERT INTO c SELECT g, g FROM generate_series(1, 6) g",
                "CREATE VIEW v AS SELECT * FROM p",
                "DELETE FROM v WHERE id = 1",
                "UPDATE v SET id = 102 WHERE id = 2",
                "CREATE RULE r AS ON INSERT TO p DO ALSO NOTIFY x",
                "DELETE FROM p WHERE id = 3",
                "UPDATE p SET id = 104 WHERE id = 4",
                "DROP RULE r ON p",
                "CREATE RULE r AS ON DELETE TO p DO ALSO NOTIFY x",
                "UPDATE p SET id = 105 WHERE id = 5",
            ] {
                if let Err(error) = run(&mut session, statement) {
                    panic!("{protocol} {statement}: {error:?}");
                }
            }
            assert_eq!(
                session.value("SELECT string_agg(id || ':' || parent, ',' ORDER BY id) FROM c"),
                "2:102,4:104,5:105,6:6",
                "{protocol}"
            );
        }
        drop(server);
    }

    /// The child's BEFORE and AFTER, statement and row triggers of ON
    /// DELETE and ON UPDATE CASCADE, SET NULL and SET DEFAULT each call a
    /// volatile PL/pgSQL function that raises a notice and writes a row. The
    /// parent changes come from plain statements, PL/pgSQL and SQL functions,
    /// a data-modifying `WITH` query, `MERGE` and an explicit transaction: on
    /// SQL workers, with the memtable in memory and forced to spill, every
    /// notice, logged row and child change matches PostgreSQL 18.7.
    #[test]
    fn referential_action_triggers_call_routines() {
        fn plain(_: &mut crate::config::Config) {}
        fn spill(config: &mut crate::config::Config) {
            config.object_store_on = true;
            config.memtable_bytes = 256 << 10;
        }
        let functions = [
            "CREATE FUNCTION ri_note(note text) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ \
             BEGIN \
               RAISE NOTICE 'note %', note; \
               INSERT INTO ri_log(note) VALUES (note); \
               RETURN 1; \
             END $$",
            "CREATE FUNCTION ri_trace() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN \
               PERFORM ri_note(tg_table_name || ' ' || tg_when || ' ' || tg_level || ' ' \
                 || tg_op || CASE WHEN tg_level = 'ROW' \
                   THEN ' ' || coalesce(old::text, '-') || ' -> ' || coalesce(new::text, '-') \
                   ELSE '' END); \
               IF tg_level = 'STATEMENT' THEN RETURN NULL; END IF; \
               IF tg_op = 'DELETE' THEN RETURN old; END IF; \
               RETURN new; \
             END $$",
            "CREATE FUNCTION ri_delete(k int) RETURNS int LANGUAGE plpgsql AS $$ \
             BEGIN DELETE FROM rp WHERE id = k; RETURN k; END $$",
        ];
        let tables = [
            "DROP TABLE IF EXISTS rc_cascade, rc_null, rc_default, rp, ri_log",
            "CREATE TABLE ri_log(n serial, note text)",
            "CREATE TABLE rp(id int PRIMARY KEY)",
            "CREATE TABLE rc_cascade(id int, \
             pid int REFERENCES rp ON DELETE CASCADE ON UPDATE CASCADE)",
            "CREATE TABLE rc_null(id int, \
             pid int REFERENCES rp ON DELETE SET NULL ON UPDATE SET NULL)",
            "CREATE TABLE rc_default(id int, \
             pid int DEFAULT 0 REFERENCES rp ON DELETE SET DEFAULT ON UPDATE SET DEFAULT)",
            "CREATE OR REPLACE FUNCTION ri_delete_sql(k int) RETURNS int LANGUAGE sql AS $$ \
             DELETE FROM rp WHERE id = k RETURNING id $$",
            "CREATE TRIGGER t1_bs BEFORE DELETE OR UPDATE ON rc_cascade \
             FOR EACH STATEMENT EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t2_br BEFORE DELETE OR UPDATE ON rc_cascade \
             FOR EACH ROW EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t3_ar AFTER DELETE OR UPDATE ON rc_cascade \
             FOR EACH ROW EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t4_as AFTER DELETE OR UPDATE ON rc_cascade \
             FOR EACH STATEMENT EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t1_bs BEFORE DELETE OR UPDATE ON rc_null \
             FOR EACH STATEMENT EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t2_br BEFORE DELETE OR UPDATE ON rc_null \
             FOR EACH ROW EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t3_ar AFTER DELETE OR UPDATE ON rc_null \
             FOR EACH ROW EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t4_as AFTER DELETE OR UPDATE ON rc_null \
             FOR EACH STATEMENT EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t1_bs BEFORE DELETE OR UPDATE ON rc_default \
             FOR EACH STATEMENT EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t2_br BEFORE DELETE OR UPDATE ON rc_default \
             FOR EACH ROW EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t3_ar AFTER DELETE OR UPDATE ON rc_default \
             FOR EACH ROW EXECUTE FUNCTION ri_trace()",
            "CREATE TRIGGER t4_as AFTER DELETE OR UPDATE ON rc_default \
             FOR EACH STATEMENT EXECUTE FUNCTION ri_trace()",
            "INSERT INTO rp VALUES (0), (1), (2), (3), (4), (6), (7), (8)",
            "INSERT INTO rc_cascade VALUES (10, 1), (20, 2), (30, 3), (40, 4), (60, 6), (70, 7), \
             (80, 8)",
            "INSERT INTO rc_null VALUES (11, 1), (21, 2)",
            "INSERT INTO rc_default VALUES (12, 1), (22, 2)",
        ];
        // The notices PostgreSQL 18.7 sends for each statement.
        let statements: [(&str, &[&str]); 9] = [
            (
                "UPDATE rp SET id = 5 WHERE id = 1",
                &[
                    "note rc_cascade BEFORE STATEMENT UPDATE",
                    "note rc_cascade BEFORE ROW UPDATE (10,1) -> (10,5)",
                    "note rc_null BEFORE STATEMENT UPDATE",
                    "note rc_null BEFORE ROW UPDATE (11,1) -> (11,)",
                    "note rc_default BEFORE STATEMENT UPDATE",
                    "note rc_default BEFORE ROW UPDATE (12,1) -> (12,0)",
                    "note rc_cascade AFTER ROW UPDATE (10,1) -> (10,5)",
                    "note rc_cascade AFTER STATEMENT UPDATE",
                    "note rc_null AFTER ROW UPDATE (11,1) -> (11,)",
                    "note rc_null AFTER STATEMENT UPDATE",
                    "note rc_default AFTER ROW UPDATE (12,1) -> (12,0)",
                    "note rc_default AFTER STATEMENT UPDATE",
                ],
            ),
            (
                "DELETE FROM rp WHERE id = 2",
                &[
                    "note rc_cascade BEFORE STATEMENT DELETE",
                    "note rc_cascade BEFORE ROW DELETE (20,2) -> -",
                    "note rc_null BEFORE STATEMENT UPDATE",
                    "note rc_null BEFORE ROW UPDATE (21,2) -> (21,)",
                    "note rc_default BEFORE STATEMENT UPDATE",
                    "note rc_default BEFORE ROW UPDATE (22,2) -> (22,0)",
                    "note rc_cascade AFTER ROW DELETE (20,2) -> -",
                    "note rc_cascade AFTER STATEMENT DELETE",
                    "note rc_null AFTER ROW UPDATE (21,2) -> (21,)",
                    "note rc_null AFTER STATEMENT UPDATE",
                    "note rc_default AFTER ROW UPDATE (22,2) -> (22,0)",
                    "note rc_default AFTER STATEMENT UPDATE",
                ],
            ),
            (
                "SELECT ri_delete(3)",
                &[
                    "note rc_cascade BEFORE STATEMENT DELETE",
                    "note rc_cascade BEFORE ROW DELETE (30,3) -> -",
                    "note rc_null BEFORE STATEMENT UPDATE",
                    "note rc_default BEFORE STATEMENT UPDATE",
                    "note rc_cascade AFTER ROW DELETE (30,3) -> -",
                    "note rc_cascade AFTER STATEMENT DELETE",
                    "note rc_null AFTER STATEMENT UPDATE",
                    "note rc_default AFTER STATEMENT UPDATE",
                ],
            ),
            (
                "SELECT ri_delete_sql(4)",
                &[
                    "note rc_cascade BEFORE STATEMENT DELETE",
                    "note rc_cascade BEFORE ROW DELETE (40,4) -> -",
                    "note rc_null BEFORE STATEMENT UPDATE",
                    "note rc_default BEFORE STATEMENT UPDATE",
                    "note rc_cascade AFTER ROW DELETE (40,4) -> -",
                    "note rc_cascade AFTER STATEMENT DELETE",
                    "note rc_null AFTER STATEMENT UPDATE",
                    "note rc_default AFTER STATEMENT UPDATE",
                ],
            ),
            (
                "WITH d AS (DELETE FROM rp WHERE id = 6 RETURNING id) SELECT count(*) FROM d",
                &[
                    "note rc_cascade BEFORE STATEMENT DELETE",
                    "note rc_cascade BEFORE ROW DELETE (60,6) -> -",
                    "note rc_null BEFORE STATEMENT UPDATE",
                    "note rc_default BEFORE STATEMENT UPDATE",
                    "note rc_cascade AFTER ROW DELETE (60,6) -> -",
                    "note rc_cascade AFTER STATEMENT DELETE",
                    "note rc_null AFTER STATEMENT UPDATE",
                    "note rc_default AFTER STATEMENT UPDATE",
                ],
            ),
            (
                "MERGE INTO rp USING (VALUES (7)) v(id) ON rp.id = v.id WHEN MATCHED THEN DELETE",
                &[
                    "note rc_cascade BEFORE STATEMENT DELETE",
                    "note rc_cascade BEFORE ROW DELETE (70,7) -> -",
                    "note rc_null BEFORE STATEMENT UPDATE",
                    "note rc_default BEFORE STATEMENT UPDATE",
                    "note rc_cascade AFTER ROW DELETE (70,7) -> -",
                    "note rc_cascade AFTER STATEMENT DELETE",
                    "note rc_null AFTER STATEMENT UPDATE",
                    "note rc_default AFTER STATEMENT UPDATE",
                ],
            ),
            ("BEGIN", &[]),
            (
                "DELETE FROM rp WHERE id = 8",
                &[
                    "note rc_cascade BEFORE STATEMENT DELETE",
                    "note rc_cascade BEFORE ROW DELETE (80,8) -> -",
                    "note rc_null BEFORE STATEMENT UPDATE",
                    "note rc_default BEFORE STATEMENT UPDATE",
                    "note rc_cascade AFTER ROW DELETE (80,8) -> -",
                    "note rc_cascade AFTER STATEMENT DELETE",
                    "note rc_null AFTER STATEMENT UPDATE",
                    "note rc_default AFTER STATEMENT UPDATE",
                ],
            ),
            ("COMMIT", &[]),
        ];
        let logged: Vec<String> = statements
            .iter()
            .flat_map(|(_, notices)| notices.iter())
            .enumerate()
            .map(|(index, notice)| format!("{} {}", index + 1, &notice["note ".len()..]))
            .collect();
        let expected_rows = [
            vec![Some(logged.join(" | "))],
            vec![
                Some("10:5".to_owned()),
                Some("11:-,21:-".to_owned()),
                Some("12:0,22:0".to_owned()),
            ],
        ];
        type Run = fn(&mut TestClient, &str) -> Result<QueryRows, (String, String)>;
        type Configure = fn(&mut crate::config::Config);
        let configurations: [(&str, Configure); 2] =
            [("ri-routines", plain), ("ri-routines-spill", spill)];
        for (name, configure) in configurations {
            let (server, address, _operations) = start_four_worker_server(name, configure);
            let mut control = TestClient::connect(address);
            for statement in functions {
                control.query(statement).unwrap();
            }
            let runs: [(&str, Run); 2] = [
                ("simple", TestClient::query),
                ("extended", TestClient::extended),
            ];
            for (protocol, run) in runs {
                for statement in tables {
                    control.query(statement).unwrap();
                }
                let mut session = TestClient::connect(address);
                for (statement, expected) in statements {
                    session.notices.clear();
                    run(&mut session, statement)
                        .unwrap_or_else(|error| panic!("{name} {protocol} {statement}: {error:?}"));
                    assert_eq!(session.notices, expected, "{name} {protocol} {statement}");
                }
                let rows = [
                    session
                        .query("SELECT string_agg(n || ' ' || note, ' | ' ORDER BY n) FROM ri_log")
                        .unwrap(),
                    session
                        .query(
                            "SELECT (SELECT string_agg(id || ':' || coalesce(pid::text, '-'), ',' \
                             ORDER BY id) FROM rc_cascade), \
                             (SELECT string_agg(id || ':' || coalesce(pid::text, '-'), ',' \
                             ORDER BY id) FROM rc_null), \
                             (SELECT string_agg(id || ':' || coalesce(pid::text, '-'), ',' \
                             ORDER BY id) FROM rc_default)",
                        )
                        .unwrap(),
                ];
                for (rows, expected) in rows.iter().zip(&expected_rows) {
                    assert_eq!(rows, std::slice::from_ref(expected), "{name} {protocol}");
                }
            }
            drop(control);
            drop(server);
        }
    }

    /// A trigger body's `DELETE` of parent rows, in a BEFORE and an AFTER
    /// row trigger, runs the cascades as part of the body: the child's
    /// triggers raise notices directly or through a volatile PL/pgSQL
    /// function that writes a row, on SQL workers, in memory and with a
    /// forced spill, matching PostgreSQL 18.7.
    #[test]
    fn trigger_body_referential_actions_call_routines() {
        fn plain(_: &mut crate::config::Config) {}
        fn spill(config: &mut crate::config::Config) {
            config.object_store_on = true;
            config.memtable_bytes = 256 << 10;
        }
        let functions = [
            "CREATE FUNCTION ri_note(note text) returns int language plpgsql \
             volatile as $$ begin raise notice 'note %', note; insert into \
             ri_log(note) values (note); return 1; end $$",
            "CREATE FUNCTION ri_trace() returns trigger language plpgsql as $$ \
             begin perform ri_note(tg_table_name || ' ' || tg_when || ' ' || \
             tg_level || ' ' || tg_op); if tg_level = 'STATEMENT' then return \
             null; end if; if tg_op = 'DELETE' then return old; end if; return \
             new; end $$",
            "CREATE FUNCTION plain_trace() returns trigger language plpgsql as \
             $$ begin raise notice 'plain % % % %', tg_table_name, tg_when, \
             tg_level, tg_op; if tg_level = 'STATEMENT' then return null; end \
             if; if tg_op = 'DELETE' then return old; end if; return new; end \
             $$",
            "CREATE FUNCTION x_before() returns trigger language plpgsql as $$ \
             begin delete from pp where id = new.id; delete from rp where id = \
             new.id; return new; end $$",
            "CREATE FUNCTION x_after() returns trigger language plpgsql as $$ \
             begin delete from pp where id = new.id + 10; delete from rp where \
             id = new.id + 10; return null; end $$",
        ];
        let tables = [
            "DROP TABLE IF EXISTS x, pc, pp, rc, rp, ri_log",
            "CREATE TABLE ri_log(n serial, note text)",
            "create table pp(id int primary key)",
            "create table pc(id int, pid int references pp on delete cascade)",
            "create trigger p1 before delete on pc for each statement execute \
             function plain_trace()",
            "create trigger p2 before delete on pc for each row execute \
             function plain_trace()",
            "create trigger p3 after delete on pc for each row execute function \
             plain_trace()",
            "create table rp(id int primary key)",
            "create table rc(id int, pid int references rp on delete cascade)",
            "create trigger r1 before delete on rc for each statement execute \
             function ri_trace()",
            "create trigger r2 before delete on rc for each row execute \
             function ri_trace()",
            "create trigger r3 after delete on rc for each row execute function \
             ri_trace()",
            "create table x(id int)",
            "create trigger x_b before insert on x for each row execute \
             function x_before()",
            "create trigger x_a after insert on x for each row execute function \
             x_after()",
            "insert into pp values (1), (2), (11), (12)",
            "insert into pc values (10, 1), (20, 2), (110, 11), (120, 12)",
            "insert into rp values (1), (2), (11), (12)",
            "insert into rc values (10, 1), (20, 2), (110, 11), (120, 12)",
        ];
        // The notices PostgreSQL 18.7 sends for each insert into `x`.
        let notices = [
            "plain pc BEFORE STATEMENT DELETE",
            "plain pc BEFORE ROW DELETE",
            "plain pc AFTER ROW DELETE",
            "note rc BEFORE STATEMENT DELETE",
            "note rc BEFORE ROW DELETE",
            "note rc AFTER ROW DELETE",
            "plain pc BEFORE STATEMENT DELETE",
            "plain pc BEFORE ROW DELETE",
            "plain pc AFTER ROW DELETE",
            "note rc BEFORE STATEMENT DELETE",
            "note rc BEFORE ROW DELETE",
            "note rc AFTER ROW DELETE",
        ];
        let logged = (1..=12)
            .zip(
                ["BEFORE STATEMENT", "BEFORE ROW", "AFTER ROW"]
                    .iter()
                    .cycle(),
            )
            .map(|(n, event)| format!("{n} rc {event} DELETE"))
            .collect::<Vec<_>>()
            .join(" | ");
        type Run = fn(&mut TestClient, &str) -> Result<QueryRows, (String, String)>;
        type Configure = fn(&mut crate::config::Config);
        let configurations: [(&str, Configure); 2] =
            [("ri-bodies", plain), ("ri-bodies-spill", spill)];
        for (name, configure) in configurations {
            let (server, address, _operations) = start_four_worker_server(name, configure);
            let mut control = TestClient::connect(address);
            for statement in functions {
                control.query(statement).unwrap();
            }
            let runs: [(&str, Run); 2] = [
                ("simple", TestClient::query),
                ("extended", TestClient::extended),
            ];
            for (protocol, run) in runs {
                for statement in tables {
                    control.query(statement).unwrap();
                }
                let mut session = TestClient::connect(address);
                for statement in ["INSERT INTO x VALUES (1)", "INSERT INTO x VALUES (2)"] {
                    session.notices.clear();
                    run(&mut session, statement)
                        .unwrap_or_else(|error| panic!("{name} {protocol} {statement}: {error:?}"));
                    assert_eq!(session.notices, notices, "{name} {protocol} {statement}");
                }
                assert_eq!(
                    session
                        .query("SELECT string_agg(n || ' ' || note, ' | ' ORDER BY n) FROM ri_log")
                        .unwrap(),
                    [[Some(logged.clone())]],
                    "{name} {protocol}"
                );
                assert_eq!(
                    session
                        .query("SELECT (SELECT count(*) FROM pc), (SELECT count(*) FROM rc)")
                        .unwrap(),
                    [[Some("0".to_owned()), Some("0".to_owned())]],
                    "{name} {protocol}"
                );
            }
            drop(control);
            drop(server);
        }
    }

    /// Deferred constraint triggers, `INITIALLY DEFERRED` and `DEFERRABLE`,
    /// fire at `COMMIT`, `PREPARE TRANSACTION` and `SET CONSTRAINTS ...
    /// IMMEDIATE`, by name and for all, and a failing one rolls back at
    /// `COMMIT` with its error. Each body writes a row, raises a notice and
    /// calls a volatile PL/pgSQL function that does the same; three bodies
    /// wait for a row lock at `COMMIT`, `PREPARE TRANSACTION` and `SET
    /// CONSTRAINTS` and run once after it is released. On four SQL workers,
    /// in memory and with a forced spill, on both protocols, notices, errors
    /// and rows match PostgreSQL 18.7.
    #[test]
    fn deferred_constraint_triggers_call_routines() {
        struct ExpectedStatement {
            sql: &'static str,
            blocked: bool,
            notices: &'static [&'static str],
            error: Option<(&'static str, &'static str)>,
        }
        fn plain(config: &mut crate::config::Config) {
            config.max_prepared_transactions = 2;
        }
        fn spill(config: &mut crate::config::Config) {
            config.max_prepared_transactions = 2;
            config.object_store_on = true;
            config.memtable_bytes = 256 << 10;
        }
        let functions = [
            "CREATE FUNCTION ri_note(note text) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ \
             BEGIN \
               RAISE NOTICE 'note %', note; \
               INSERT INTO ri_log(note) VALUES (note); \
               RETURN 1; \
             END $$",
            "CREATE FUNCTION ct_trace() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN \
               INSERT INTO ri_log(note) VALUES ('pre ' || tg_name || ' ' || new.id); \
               RAISE NOTICE 'pre % %', tg_name, new.id; \
               IF tg_name = 'ct_deferred' AND new.id >= 8 THEN \
                 UPDATE ct_lock SET v = v + 1; \
               END IF; \
               PERFORM ri_note(tg_name || ' ' || tg_op || ' ' || new.id); \
               IF new.id < 0 AND tg_name = 'ct_deferred' THEN \
                 RAISE EXCEPTION 'negative id %', new.id USING ERRCODE = '23514'; \
               END IF; \
               RETURN NULL; \
             END $$",
        ];
        let tables = [
            "DROP TABLE IF EXISTS ct, ct_lock, ri_log",
            "CREATE TABLE ri_log(n serial, note text)",
            "CREATE TABLE ct_lock(v int)",
            "INSERT INTO ct_lock VALUES (0)",
            "CREATE TABLE ct(id int)",
            "CREATE CONSTRAINT TRIGGER ct_deferred AFTER INSERT ON ct \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION ct_trace()",
            "CREATE CONSTRAINT TRIGGER ct_deferrable AFTER INSERT ON ct \
             DEFERRABLE INITIALLY IMMEDIATE FOR EACH ROW EXECUTE FUNCTION ct_trace()",
        ];
        // The notices and errors PostgreSQL 18.7 sends for each statement.
        let statements = [
            ExpectedStatement {
                sql: "INSERT INTO ct VALUES (1)",
                blocked: false,
                notices: &[
                    "pre ct_deferrable 1",
                    "note ct_deferrable INSERT 1",
                    "pre ct_deferred 1",
                    "note ct_deferred INSERT 1",
                ],
                error: None,
            },
            ExpectedStatement {
                sql: "BEGIN",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "INSERT INTO ct VALUES (2)",
                blocked: false,
                notices: &["pre ct_deferrable 2", "note ct_deferrable INSERT 2"],
                error: None,
            },
            ExpectedStatement {
                sql: "COMMIT",
                blocked: false,
                notices: &["pre ct_deferred 2", "note ct_deferred INSERT 2"],
                error: None,
            },
            ExpectedStatement {
                sql: "BEGIN",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "SET CONSTRAINTS ALL DEFERRED",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "INSERT INTO ct VALUES (3)",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "SET CONSTRAINTS ct_deferrable IMMEDIATE",
                blocked: false,
                notices: &["pre ct_deferrable 3", "note ct_deferrable INSERT 3"],
                error: None,
            },
            ExpectedStatement {
                sql: "INSERT INTO ct VALUES (4)",
                blocked: false,
                notices: &["pre ct_deferrable 4", "note ct_deferrable INSERT 4"],
                error: None,
            },
            ExpectedStatement {
                sql: "SET CONSTRAINTS ALL IMMEDIATE",
                blocked: false,
                notices: &[
                    "pre ct_deferred 3",
                    "note ct_deferred INSERT 3",
                    "pre ct_deferred 4",
                    "note ct_deferred INSERT 4",
                ],
                error: None,
            },
            ExpectedStatement {
                sql: "COMMIT",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "BEGIN",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "INSERT INTO ct VALUES (5)",
                blocked: false,
                notices: &["pre ct_deferrable 5", "note ct_deferrable INSERT 5"],
                error: None,
            },
            ExpectedStatement {
                sql: "PREPARE TRANSACTION 'ct_p'",
                blocked: false,
                notices: &["pre ct_deferred 5", "note ct_deferred INSERT 5"],
                error: None,
            },
            ExpectedStatement {
                sql: "COMMIT PREPARED 'ct_p'",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "BEGIN",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "INSERT INTO ct VALUES (6)",
                blocked: false,
                notices: &["pre ct_deferrable 6", "note ct_deferrable INSERT 6"],
                error: None,
            },
            ExpectedStatement {
                sql: "INSERT INTO ct VALUES (-7)",
                blocked: false,
                notices: &["pre ct_deferrable -7", "note ct_deferrable INSERT -7"],
                error: None,
            },
            ExpectedStatement {
                sql: "COMMIT",
                blocked: false,
                notices: &[
                    "pre ct_deferred 6",
                    "note ct_deferred INSERT 6",
                    "pre ct_deferred -7",
                    "note ct_deferred INSERT -7",
                ],
                error: Some(("23514", "negative id -7")),
            },
            ExpectedStatement {
                sql: "BEGIN",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "INSERT INTO ct VALUES (8)",
                blocked: false,
                notices: &["pre ct_deferrable 8", "note ct_deferrable INSERT 8"],
                error: None,
            },
            ExpectedStatement {
                sql: "COMMIT",
                blocked: true,
                notices: &["pre ct_deferred 8", "note ct_deferred INSERT 8"],
                error: None,
            },
            ExpectedStatement {
                sql: "BEGIN",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "INSERT INTO ct VALUES (9)",
                blocked: false,
                notices: &["pre ct_deferrable 9", "note ct_deferrable INSERT 9"],
                error: None,
            },
            ExpectedStatement {
                sql: "SET CONSTRAINTS ct_deferred IMMEDIATE",
                blocked: true,
                notices: &["pre ct_deferred 9", "note ct_deferred INSERT 9"],
                error: None,
            },
            ExpectedStatement {
                sql: "COMMIT",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "BEGIN",
                blocked: false,
                notices: &[],
                error: None,
            },
            ExpectedStatement {
                sql: "INSERT INTO ct VALUES (10)",
                blocked: false,
                notices: &["pre ct_deferrable 10", "note ct_deferrable INSERT 10"],
                error: None,
            },
            ExpectedStatement {
                sql: "PREPARE TRANSACTION 'ct_q'",
                blocked: true,
                notices: &["pre ct_deferred 10", "note ct_deferred INSERT 10"],
                error: None,
            },
            ExpectedStatement {
                sql: "COMMIT PREPARED 'ct_q'",
                blocked: false,
                notices: &[],
                error: None,
            },
        ];
        let logged = "1 pre ct_deferrable 1 | 2 ct_deferrable INSERT 1 | 3 pre ct_deferred 1 | 4 ct_deferred INSERT 1 | 5 pre ct_deferrable 2 | 6 ct_deferrable INSERT 2 | 7 pre ct_deferred 2 | 8 ct_deferred INSERT 2 | 9 pre ct_deferrable 3 | 10 ct_deferrable INSERT 3 | 11 pre ct_deferrable 4 | 12 ct_deferrable INSERT 4 | 13 pre ct_deferred 3 | 14 ct_deferred INSERT 3 | 15 pre ct_deferred 4 | 16 ct_deferred INSERT 4 | 17 pre ct_deferrable 5 | 18 ct_deferrable INSERT 5 | 19 pre ct_deferred 5 | 20 ct_deferred INSERT 5 | 29 pre ct_deferrable 8 | 30 ct_deferrable INSERT 8 | 31 pre ct_deferred 8 | 32 ct_deferred INSERT 8 | 33 pre ct_deferrable 9 | 34 ct_deferrable INSERT 9 | 35 pre ct_deferred 9 | 36 ct_deferred INSERT 9 | 37 pre ct_deferrable 10 | 38 ct_deferrable INSERT 10 | 39 pre ct_deferred 10 | 40 ct_deferred INSERT 10";
        type Run = fn(&mut TestClient, &str) -> Result<QueryRows, (String, String)>;
        type Configure = fn(&mut crate::config::Config);
        let configurations: [(&str, Configure); 2] = [
            ("deferred-routines", plain),
            ("deferred-routines-spill", spill),
        ];
        for (name, configure) in configurations {
            let (server, address, _operations) = start_four_worker_server(name, configure);
            let mut control = TestClient::connect(address);
            for statement in functions {
                control.query(statement).unwrap();
            }
            let runs: [(&str, Run); 2] = [
                ("simple", TestClient::query),
                ("extended", TestClient::extended),
            ];
            for (protocol, run) in runs {
                for statement in tables {
                    control.query(statement).unwrap();
                }
                let mut session = TestClient::connect(address);
                for expected in &statements {
                    let context = format!("{name} {protocol} {}", expected.sql);
                    session.notices.clear();
                    let result = if expected.blocked {
                        control.query("BEGIN").unwrap();
                        control.query("SELECT v FROM ct_lock FOR UPDATE").unwrap();
                        std::thread::scope(|scope| {
                            let waiter = scope.spawn(|| run(&mut session, expected.sql));
                            await_lock_waiters(&mut TestClient::connect(address), 1);
                            control.query("COMMIT").unwrap();
                            waiter.join().unwrap()
                        })
                    } else {
                        run(&mut session, expected.sql)
                    };
                    match (result, expected.error) {
                        (Ok(_), None) => {}
                        (Err((code, message)), Some((expected_code, expected_message))) => {
                            assert_eq!(
                                (code.as_str(), message.as_str()),
                                (expected_code, expected_message),
                                "{context}"
                            );
                        }
                        (result, _) => panic!("{context}: {result:?}"),
                    }
                    assert_eq!(session.notices, expected.notices, "{context}");
                }
                for (sql, expected) in [
                    (
                        "SELECT string_agg(n || ' ' || note, ' | ' ORDER BY n) FROM ri_log",
                        logged,
                    ),
                    (
                        "SELECT string_agg(id::text, ',' ORDER BY id) FROM ct",
                        "1,2,3,4,5,8,9,10",
                    ),
                    ("SELECT v FROM ct_lock", "3"),
                ] {
                    assert_eq!(session.value(sql), expected, "{name} {protocol}");
                }
            }
            drop(control);
            drop(server);
        }
    }

    /// `COPY FROM STDIN` fires its BEFORE and AFTER statement and row
    /// triggers, a non-deferrable constraint trigger at its end and, with
    /// autocommit, the deferred ones at its commit; each body writes a row,
    /// raises a notice and calls a volatile PL/pgSQL function that does the
    /// same. The data arrives in several CopyData messages, text and CSV,
    /// with autocommit and inside `BEGIN`. A BEFORE row body, an AFTER row
    /// body and a deferred body each wait for a row lock and run once after
    /// it is released, the rows before them stored once, as does a deferred
    /// body at an `INSERT`'s implicit commit; a wait that outlives
    /// `lock_timeout` cancels the COPY, and a failing check rolls it back,
    /// each with its error. On SQL workers, in memory and with
    /// a forced spill, notices, errors and rows match PostgreSQL 18.7.
    #[test]
    fn copy_from_triggers_call_routines() {
        /// Whether another session holds the row lock some trigger body
        /// waits for, and releases it after 300 ms or only after the step.
        enum Lock {
            Free,
            Released,
            Held,
        }
        struct CopyStep {
            sql: &'static str,
            data: Option<&'static str>,
            lock: Lock,
            notices: &'static [&'static str],
            error: Option<(&'static str, &'static str)>,
        }
        fn spill(config: &mut crate::config::Config) {
            config.object_store_on = true;
            config.memtable_bytes = 256 << 10;
        }
        let functions = [
            "CREATE FUNCTION cp_note(note text) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN RAISE NOTICE 'note %', note; INSERT INTO cp_log(note) VALUES (note); RETURN 1; END $$",
            "CREATE FUNCTION cp_trace() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE label text := tg_name || ' ' || CASE WHEN tg_level = 'ROW' THEN new.id::text ELSE 'statement' END; BEGIN INSERT INTO cp_log(note) VALUES ('pre ' || label); RAISE NOTICE 'pre %', label; IF tg_level = 'ROW' AND ((tg_name = 'cp_before_row' AND new.id BETWEEN 100 AND 199) OR (tg_name = 'cp_after_row' AND new.id BETWEEN 200 AND 299) OR (tg_name = 'cp_deferred' AND new.id >= 300)) THEN UPDATE cp_lock SET v = v + 1; END IF; PERFORM cp_note(label); IF tg_name = 'cp_check' AND new.id < 0 AND new.id > -100 THEN RAISE EXCEPTION 'negative id %', new.id USING ERRCODE = '23514'; END IF; IF tg_name = 'cp_deferred' AND new.id <= -100 THEN RAISE EXCEPTION 'deferred negative id %', new.id USING ERRCODE = '23514'; END IF; IF tg_when = 'BEFORE' AND tg_level = 'ROW' THEN new.note := new.note || '!'; RETURN new; END IF; RETURN NULL; END $$",
        ];
        let tables = [
            "DROP TABLE IF EXISTS cp, cp_lock, cp_log",
            "CREATE TABLE cp_log(n serial, note text)",
            "CREATE TABLE cp_lock(v int)",
            "INSERT INTO cp_lock VALUES (0)",
            "CREATE TABLE cp(id int, note text)",
            "CREATE TRIGGER cp_before_stmt BEFORE INSERT ON cp FOR EACH STATEMENT EXECUTE FUNCTION cp_trace()",
            "CREATE TRIGGER cp_before_row BEFORE INSERT ON cp FOR EACH ROW EXECUTE FUNCTION cp_trace()",
            "CREATE TRIGGER cp_after_row AFTER INSERT ON cp FOR EACH ROW EXECUTE FUNCTION cp_trace()",
            "CREATE TRIGGER cp_after_stmt AFTER INSERT ON cp FOR EACH STATEMENT EXECUTE FUNCTION cp_trace()",
            "CREATE CONSTRAINT TRIGGER cp_check AFTER INSERT ON cp FOR EACH ROW EXECUTE FUNCTION cp_trace()",
            "CREATE CONSTRAINT TRIGGER cp_deferred AFTER INSERT ON cp DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION cp_trace()",
        ];
        // The notices and errors PostgreSQL 18.7 sends for each statement.
        let steps = [
            CopyStep {
                sql: "COPY cp FROM STDIN",
                data: Some("1\tone\n2\ttwo\n"),
                lock: Lock::Free,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 1",
                    "note cp_before_row 1",
                    "pre cp_before_row 2",
                    "note cp_before_row 2",
                    "pre cp_after_row 1",
                    "note cp_after_row 1",
                    "pre cp_check 1",
                    "note cp_check 1",
                    "pre cp_after_row 2",
                    "note cp_after_row 2",
                    "pre cp_check 2",
                    "note cp_check 2",
                    "pre cp_after_stmt statement",
                    "note cp_after_stmt statement",
                    "pre cp_deferred 1",
                    "note cp_deferred 1",
                    "pre cp_deferred 2",
                    "note cp_deferred 2",
                ],
                error: None,
            },
            CopyStep {
                sql: "BEGIN",
                data: None,
                lock: Lock::Free,
                notices: &[],
                error: None,
            },
            CopyStep {
                sql: "COPY cp FROM STDIN (FORMAT csv)",
                data: Some("3,\"three, quoted\"\n4,\"multi\nline\"\n"),
                lock: Lock::Free,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 3",
                    "note cp_before_row 3",
                    "pre cp_before_row 4",
                    "note cp_before_row 4",
                    "pre cp_after_row 3",
                    "note cp_after_row 3",
                    "pre cp_check 3",
                    "note cp_check 3",
                    "pre cp_after_row 4",
                    "note cp_after_row 4",
                    "pre cp_check 4",
                    "note cp_check 4",
                    "pre cp_after_stmt statement",
                    "note cp_after_stmt statement",
                ],
                error: None,
            },
            CopyStep {
                sql: "COMMIT",
                data: None,
                lock: Lock::Free,
                notices: &[
                    "pre cp_deferred 3",
                    "note cp_deferred 3",
                    "pre cp_deferred 4",
                    "note cp_deferred 4",
                ],
                error: None,
            },
            CopyStep {
                sql: "COPY cp FROM STDIN",
                data: Some("5\tfive\n150\tbefore waits\n6\tsix\n"),
                lock: Lock::Released,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 5",
                    "note cp_before_row 5",
                    "pre cp_before_row 150",
                    "note cp_before_row 150",
                    "pre cp_before_row 6",
                    "note cp_before_row 6",
                    "pre cp_after_row 5",
                    "note cp_after_row 5",
                    "pre cp_check 5",
                    "note cp_check 5",
                    "pre cp_after_row 150",
                    "note cp_after_row 150",
                    "pre cp_check 150",
                    "note cp_check 150",
                    "pre cp_after_row 6",
                    "note cp_after_row 6",
                    "pre cp_check 6",
                    "note cp_check 6",
                    "pre cp_after_stmt statement",
                    "note cp_after_stmt statement",
                    "pre cp_deferred 5",
                    "note cp_deferred 5",
                    "pre cp_deferred 150",
                    "note cp_deferred 150",
                    "pre cp_deferred 6",
                    "note cp_deferred 6",
                ],
                error: None,
            },
            CopyStep {
                sql: "BEGIN",
                data: None,
                lock: Lock::Free,
                notices: &[],
                error: None,
            },
            CopyStep {
                sql: "COPY cp FROM STDIN (FORMAT csv)",
                data: Some("7,seven\n250,after waits\n"),
                lock: Lock::Released,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 7",
                    "note cp_before_row 7",
                    "pre cp_before_row 250",
                    "note cp_before_row 250",
                    "pre cp_after_row 7",
                    "note cp_after_row 7",
                    "pre cp_check 7",
                    "note cp_check 7",
                    "pre cp_after_row 250",
                    "note cp_after_row 250",
                    "pre cp_check 250",
                    "note cp_check 250",
                    "pre cp_after_stmt statement",
                    "note cp_after_stmt statement",
                ],
                error: None,
            },
            CopyStep {
                sql: "COMMIT",
                data: None,
                lock: Lock::Free,
                notices: &[
                    "pre cp_deferred 7",
                    "note cp_deferred 7",
                    "pre cp_deferred 250",
                    "note cp_deferred 250",
                ],
                error: None,
            },
            CopyStep {
                sql: "COPY cp FROM STDIN",
                data: Some("8\teight\n350\tdeferred waits\n"),
                lock: Lock::Released,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 8",
                    "note cp_before_row 8",
                    "pre cp_before_row 350",
                    "note cp_before_row 350",
                    "pre cp_after_row 8",
                    "note cp_after_row 8",
                    "pre cp_check 8",
                    "note cp_check 8",
                    "pre cp_after_row 350",
                    "note cp_after_row 350",
                    "pre cp_check 350",
                    "note cp_check 350",
                    "pre cp_after_stmt statement",
                    "note cp_after_stmt statement",
                    "pre cp_deferred 8",
                    "note cp_deferred 8",
                    "pre cp_deferred 350",
                    "note cp_deferred 350",
                ],
                error: None,
            },
            CopyStep {
                sql: "BEGIN",
                data: None,
                lock: Lock::Free,
                notices: &[],
                error: None,
            },
            CopyStep {
                sql: "COPY cp FROM STDIN (FORMAT csv)",
                data: Some("9,nine\n360,deferred waits\n"),
                lock: Lock::Free,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 9",
                    "note cp_before_row 9",
                    "pre cp_before_row 360",
                    "note cp_before_row 360",
                    "pre cp_after_row 9",
                    "note cp_after_row 9",
                    "pre cp_check 9",
                    "note cp_check 9",
                    "pre cp_after_row 360",
                    "note cp_after_row 360",
                    "pre cp_check 360",
                    "note cp_check 360",
                    "pre cp_after_stmt statement",
                    "note cp_after_stmt statement",
                ],
                error: None,
            },
            CopyStep {
                sql: "COMMIT",
                data: None,
                lock: Lock::Released,
                notices: &[
                    "pre cp_deferred 9",
                    "note cp_deferred 9",
                    "pre cp_deferred 360",
                    "note cp_deferred 360",
                ],
                error: None,
            },
            CopyStep {
                sql: "INSERT INTO cp VALUES (370, 'insert waits')",
                data: None,
                lock: Lock::Released,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 370",
                    "note cp_before_row 370",
                    "pre cp_after_row 370",
                    "note cp_after_row 370",
                    "pre cp_check 370",
                    "note cp_check 370",
                    "pre cp_after_stmt statement",
                    "note cp_after_stmt statement",
                    "pre cp_deferred 370",
                    "note cp_deferred 370",
                ],
                error: None,
            },
            CopyStep {
                sql: "SET lock_timeout = '200ms'",
                data: None,
                lock: Lock::Free,
                notices: &[],
                error: None,
            },
            CopyStep {
                sql: "COPY cp FROM STDIN",
                data: Some("14\tfourteen\n170\ttimes out\n15\tfifteen\n"),
                lock: Lock::Held,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 14",
                    "note cp_before_row 14",
                    "pre cp_before_row 170",
                ],
                error: Some(("55P03", "canceling statement due to lock timeout")),
            },
            CopyStep {
                sql: "RESET lock_timeout",
                data: None,
                lock: Lock::Free,
                notices: &[],
                error: None,
            },
            CopyStep {
                sql: "COPY cp FROM STDIN",
                data: Some("10\tten\n-5\tfails\n11\televen\n"),
                lock: Lock::Free,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 10",
                    "note cp_before_row 10",
                    "pre cp_before_row -5",
                    "note cp_before_row -5",
                    "pre cp_before_row 11",
                    "note cp_before_row 11",
                    "pre cp_after_row 10",
                    "note cp_after_row 10",
                    "pre cp_check 10",
                    "note cp_check 10",
                    "pre cp_after_row -5",
                    "note cp_after_row -5",
                    "pre cp_check -5",
                    "note cp_check -5",
                ],
                error: Some(("23514", "negative id -5")),
            },
            CopyStep {
                sql: "BEGIN",
                data: None,
                lock: Lock::Free,
                notices: &[],
                error: None,
            },
            CopyStep {
                sql: "COPY cp FROM STDIN (FORMAT csv)",
                data: Some("12,twelve\n-150,deferred fails\n"),
                lock: Lock::Free,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 12",
                    "note cp_before_row 12",
                    "pre cp_before_row -150",
                    "note cp_before_row -150",
                    "pre cp_after_row 12",
                    "note cp_after_row 12",
                    "pre cp_check 12",
                    "note cp_check 12",
                    "pre cp_after_row -150",
                    "note cp_after_row -150",
                    "pre cp_check -150",
                    "note cp_check -150",
                    "pre cp_after_stmt statement",
                    "note cp_after_stmt statement",
                ],
                error: None,
            },
            CopyStep {
                sql: "COMMIT",
                data: None,
                lock: Lock::Free,
                notices: &[
                    "pre cp_deferred 12",
                    "note cp_deferred 12",
                    "pre cp_deferred -150",
                    "note cp_deferred -150",
                ],
                error: Some(("23514", "deferred negative id -150")),
            },
            CopyStep {
                sql: "COPY cp FROM STDIN",
                data: Some("13\tthirteen\n-160\tdeferred fails\n"),
                lock: Lock::Free,
                notices: &[
                    "pre cp_before_stmt statement",
                    "note cp_before_stmt statement",
                    "pre cp_before_row 13",
                    "note cp_before_row 13",
                    "pre cp_before_row -160",
                    "note cp_before_row -160",
                    "pre cp_after_row 13",
                    "note cp_after_row 13",
                    "pre cp_check 13",
                    "note cp_check 13",
                    "pre cp_after_row -160",
                    "note cp_after_row -160",
                    "pre cp_check -160",
                    "note cp_check -160",
                    "pre cp_after_stmt statement",
                    "note cp_after_stmt statement",
                    "pre cp_deferred 13",
                    "note cp_deferred 13",
                    "pre cp_deferred -160",
                    "note cp_deferred -160",
                ],
                error: Some(("23514", "deferred negative id -160")),
            },
        ];
        let logged = "1 pre cp_before_stmt statement | 2 cp_before_stmt statement | 3 pre cp_before_row 1 | 4 cp_before_row 1 | 5 pre cp_before_row 2 | 6 cp_before_row 2 | 7 pre cp_after_row 1 | 8 cp_after_row 1 | 9 pre cp_check 1 | 10 cp_check 1 | 11 pre cp_after_row 2 | 12 cp_after_row 2 | 13 pre cp_check 2 | 14 cp_check 2 | 15 pre cp_after_stmt statement | 16 cp_after_stmt statement | 17 pre cp_deferred 1 | 18 cp_deferred 1 | 19 pre cp_deferred 2 | 20 cp_deferred 2 | 21 pre cp_before_stmt statement | 22 cp_before_stmt statement | 23 pre cp_before_row 3 | 24 cp_before_row 3 | 25 pre cp_before_row 4 | 26 cp_before_row 4 | 27 pre cp_after_row 3 | 28 cp_after_row 3 | 29 pre cp_check 3 | 30 cp_check 3 | 31 pre cp_after_row 4 | 32 cp_after_row 4 | 33 pre cp_check 4 | 34 cp_check 4 | 35 pre cp_after_stmt statement | 36 cp_after_stmt statement | 37 pre cp_deferred 3 | 38 cp_deferred 3 | 39 pre cp_deferred 4 | 40 cp_deferred 4 | 41 pre cp_before_stmt statement | 42 cp_before_stmt statement | 43 pre cp_before_row 5 | 44 cp_before_row 5 | 45 pre cp_before_row 150 | 46 cp_before_row 150 | 47 pre cp_before_row 6 | 48 cp_before_row 6 | 49 pre cp_after_row 5 | 50 cp_after_row 5 | 51 pre cp_check 5 | 52 cp_check 5 | 53 pre cp_after_row 150 | 54 cp_after_row 150 | 55 pre cp_check 150 | 56 cp_check 150 | 57 pre cp_after_row 6 | 58 cp_after_row 6 | 59 pre cp_check 6 | 60 cp_check 6 | 61 pre cp_after_stmt statement | 62 cp_after_stmt statement | 63 pre cp_deferred 5 | 64 cp_deferred 5 | 65 pre cp_deferred 150 | 66 cp_deferred 150 | 67 pre cp_deferred 6 | 68 cp_deferred 6 | 69 pre cp_before_stmt statement | 70 cp_before_stmt statement | 71 pre cp_before_row 7 | 72 cp_before_row 7 | 73 pre cp_before_row 250 | 74 cp_before_row 250 | 75 pre cp_after_row 7 | 76 cp_after_row 7 | 77 pre cp_check 7 | 78 cp_check 7 | 79 pre cp_after_row 250 | 80 cp_after_row 250 | 81 pre cp_check 250 | 82 cp_check 250 | 83 pre cp_after_stmt statement | 84 cp_after_stmt statement | 85 pre cp_deferred 7 | 86 cp_deferred 7 | 87 pre cp_deferred 250 | 88 cp_deferred 250 | 89 pre cp_before_stmt statement | 90 cp_before_stmt statement | 91 pre cp_before_row 8 | 92 cp_before_row 8 | 93 pre cp_before_row 350 | 94 cp_before_row 350 | 95 pre cp_after_row 8 | 96 cp_after_row 8 | 97 pre cp_check 8 | 98 cp_check 8 | 99 pre cp_after_row 350 | 100 cp_after_row 350 | 101 pre cp_check 350 | 102 cp_check 350 | 103 pre cp_after_stmt statement | 104 cp_after_stmt statement | 105 pre cp_deferred 8 | 106 cp_deferred 8 | 107 pre cp_deferred 350 | 108 cp_deferred 350 | 109 pre cp_before_stmt statement | 110 cp_before_stmt statement | 111 pre cp_before_row 9 | 112 cp_before_row 9 | 113 pre cp_before_row 360 | 114 cp_before_row 360 | 115 pre cp_after_row 9 | 116 cp_after_row 9 | 117 pre cp_check 9 | 118 cp_check 9 | 119 pre cp_after_row 360 | 120 cp_after_row 360 | 121 pre cp_check 360 | 122 cp_check 360 | 123 pre cp_after_stmt statement | 124 cp_after_stmt statement | 125 pre cp_deferred 9 | 126 cp_deferred 9 | 127 pre cp_deferred 360 | 128 cp_deferred 360 | 129 pre cp_before_stmt statement | 130 cp_before_stmt statement | 131 pre cp_before_row 370 | 132 cp_before_row 370 | 133 pre cp_after_row 370 | 134 cp_after_row 370 | 135 pre cp_check 370 | 136 cp_check 370 | 137 pre cp_after_stmt statement | 138 cp_after_stmt statement | 139 pre cp_deferred 370 | 140 cp_deferred 370";
        type Configure = fn(&mut crate::config::Config);
        let configurations: [(&str, Configure); 2] =
            [("copy-routines", |_| {}), ("copy-routines-spill", spill)];
        for (name, configure) in configurations {
            let (server, address, _operations) = start_four_worker_server(name, configure);
            let mut control = TestClient::connect(address);
            for statement in functions {
                control.query(statement).unwrap();
            }
            for extended in [false, true] {
                for statement in tables {
                    control.query(statement).unwrap();
                }
                let mut session = TestClient::connect(address);
                for step in &steps {
                    let context =
                        format!("{name} extended={extended} {} {:?}", step.sql, step.data);
                    session.notices.clear();
                    let run = |session: &mut TestClient| match step.data {
                        // Seven-byte CopyData messages split rows across them.
                        Some(data) => session.copy_in(step.sql, data.as_bytes(), 7, extended),
                        None if extended => session.extended(step.sql),
                        None => session.query(step.sql),
                    };
                    let result = match step.lock {
                        Lock::Free => run(&mut session),
                        Lock::Released => {
                            control.query("BEGIN").unwrap();
                            control.query("SELECT v FROM cp_lock FOR UPDATE").unwrap();
                            std::thread::scope(|scope| {
                                let waiter = scope.spawn(|| run(&mut session));
                                await_lock_waiters(&mut TestClient::connect(address), 1);
                                control.query("COMMIT").unwrap();
                                waiter.join().unwrap()
                            })
                        }
                        Lock::Held => {
                            control.query("BEGIN").unwrap();
                            control.query("SELECT v FROM cp_lock FOR UPDATE").unwrap();
                            let result = run(&mut session);
                            control.query("COMMIT").unwrap();
                            result
                        }
                    };
                    match (result, step.error) {
                        (Ok(_), None) => {}
                        (Err((code, message)), Some((expected_code, expected_message))) => {
                            assert_eq!(
                                (code.as_str(), message.as_str()),
                                (expected_code, expected_message),
                                "{context}"
                            );
                        }
                        (result, _) => panic!("{context}: {result:?}"),
                    }
                    assert_eq!(session.notices, step.notices, "{context}");
                }
                for (sql, expected) in [
                    (
                        "SELECT string_agg(n || ' ' || note, ' | ' ORDER BY n) FROM cp_log",
                        logged,
                    ),
                    (
                        "SELECT string_agg(id || ':' || note, ' | ' ORDER BY id) FROM cp",
                        "1:one! | 2:two! | 3:three, quoted! | 4:multi\nline! | 5:five! | 6:six! | 7:seven! | 8:eight! | 9:nine! | 150:before waits! | 250:after waits! | 350:deferred waits! | 360:deferred waits! | 370:insert waits!",
                    ),
                    ("SELECT v FROM cp_lock", "5"),
                ] {
                    assert_eq!(session.value(sql), expected, "{name} extended={extended}");
                }
            }
            drop(control);
            drop(server);
        }
    }

    /// A write keeps its progress when a routine call or a wait stops it,
    /// so each call sees every change made before it in the statement, as in
    /// PostgreSQL: writes through auto-updatable, `INSTEAD OF` and
    /// A server where every scalar subquery streams through an external run
    /// (object-store mode), with a table whose writes log a subquery's count
    /// from a `BEFORE` trigger's routine call and, at commit, from a deferred
    /// constraint trigger's. Each test drives one kind of work that runs SQL
    /// outside a statement's own files.
    fn work_owner_server(test: &str) -> (TestServer, std::net::SocketAddr, TestClient) {
        fn spill(config: &mut crate::config::Config) {
            config.object_store_on = true;
            config.memtable_bytes = 256 << 10;
        }
        let (server, address, _operations) = start_four_worker_server(test, spill);
        let mut control = TestClient::connect(address);
        for statement in [
            "CREATE TABLE wo_rows (a int)",
            "CREATE TABLE wo_log (note text, n bigint)",
            "CREATE FUNCTION wo_note(note text) RETURNS void LANGUAGE plpgsql AS $$ \
             BEGIN INSERT INTO wo_log VALUES (note, (SELECT count(*) FROM wo_rows)); END $$",
            "CREATE FUNCTION wo_before() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN PERFORM wo_note('before'); RETURN new; END $$",
            "CREATE TRIGGER wo_before BEFORE INSERT ON wo_rows \
             FOR EACH ROW EXECUTE FUNCTION wo_before()",
            "CREATE FUNCTION wo_commit() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN PERFORM wo_note('commit'); RETURN NULL; END $$",
            "CREATE CONSTRAINT TRIGGER wo_commit AFTER INSERT ON wo_rows \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION wo_commit()",
        ] {
            control.query(statement).unwrap();
        }
        (server, address, control)
    }

    fn work_owner_log(control: &mut TestClient) -> String {
        control.value("SELECT string_agg(note || ':' || n, ', ' ORDER BY note, n) FROM wo_log")
    }

    /// `COPY FROM` rows run their triggers' routine calls, and its implicit
    /// commit its deferred triggers, after the statement that started it.
    #[test]
    fn copy_rows_and_their_commit_own_their_external_runs() {
        let (server, _address, mut control) = work_owner_server("work-owner-copy");
        for extended in [false, true] {
            control
                .copy_in("COPY wo_rows FROM STDIN", b"1\n2\n", 3, extended)
                .unwrap();
        }
        assert_eq!(
            work_owner_log(&mut control),
            "before:0, before:1, before:2, before:3, commit:2, commit:2, commit:4, commit:4"
        );
        drop((control, server));
    }

    /// An extended-protocol statement commits at Sync, after the statement
    /// ended, running its deferred triggers there.
    #[test]
    fn commits_at_sync_own_their_external_runs() {
        let (server, _address, mut control) = work_owner_server("work-owner-sync");
        control.extended("INSERT INTO wo_rows VALUES (1)").unwrap();
        control.extended("INSERT INTO wo_rows VALUES (2)").unwrap();
        assert_eq!(
            work_owner_log(&mut control),
            "before:0, before:1, commit:1, commit:2"
        );
        drop((control, server));
    }

    /// A procedure or `DO` block keeps running SQL after its own `COMMIT`.
    #[test]
    fn procedures_after_commit_own_their_external_runs() {
        let (server, _address, mut control) = work_owner_server("work-owner-procedure");
        control
            .query(
                "CREATE PROCEDURE wo_proc() LANGUAGE plpgsql AS $$ BEGIN \
                 INSERT INTO wo_rows VALUES (1); COMMIT; PERFORM wo_note('call'); \
                 INSERT INTO wo_rows VALUES (2); END $$",
            )
            .unwrap();
        control.query("CALL wo_proc()").unwrap();
        control
            .query(
                "DO $$ BEGIN INSERT INTO wo_rows VALUES (3); COMMIT; \
                 PERFORM wo_note('do'); END $$",
            )
            .unwrap();
        assert_eq!(
            work_owner_log(&mut control),
            "before:0, before:1, before:2, call:1, commit:1, commit:2, commit:3, do:3"
        );
        drop((control, server));
    }

    /// Login event triggers run when a session starts, before any statement.
    #[test]
    fn login_event_triggers_own_their_external_runs() {
        let (server, address, mut control) = work_owner_server("work-owner-login");
        for statement in [
            "CREATE FUNCTION wo_login() RETURNS event_trigger LANGUAGE plpgsql AS $$ \
             BEGIN PERFORM wo_note('login'); END $$",
            "CREATE EVENT TRIGGER wo_login ON login EXECUTE FUNCTION wo_login()",
            "INSERT INTO wo_rows VALUES (1)",
        ] {
            control.query(statement).unwrap();
        }
        let mut session = TestClient::connect(address);
        assert_eq!(session.value("SELECT 1"), "1");
        drop(session);
        control.query("DROP EVENT TRIGGER wo_login").unwrap();
        assert_eq!(work_owner_log(&mut control), "before:0, commit:1, login:1");
        drop((control, server));
    }

    /// `WITH CHECK OPTION` views hand their base table's `AFTER` work to the
    /// engine; a `BEFORE ROW` trigger that writes stays visible to a later
    /// trigger's call; and a function's write that waits after changing a row
    /// continues or restarts with its statement. Notices, rows and errors are
    /// PostgreSQL 18.7's; row order is unspecified, so they compare sorted.
    #[test]
    fn writes_keep_progress_across_routine_calls_and_waits() {
        struct Step {
            sql: &'static str,
            data: Option<&'static str>,
            /// Another session holds this uncommitted insert and rolls it back
            /// once the step waits on its second row.
            hold: Option<&'static str>,
            notices: &'static [&'static str],
            error: Option<(&'static str, &'static str)>,
        }
        fn spill(config: &mut crate::config::Config) {
            config.object_store_on = true;
            config.memtable_bytes = 256 << 10;
        }
        let setup = [
            "CREATE TABLE wp_log (tag text, a int)",
            "CREATE FUNCTION wp_note(tag text, x int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN RAISE NOTICE '% % sees %', tag, x, (SELECT count(*) FROM wp_log WHERE a = x); INSERT INTO wp_log VALUES (tag, x); RETURN x; END $$",
            "CREATE TABLE wp_t (a int)",
            "CREATE VIEW wp_v AS SELECT a FROM wp_t",
            "CREATE VIEW wp_cv AS SELECT a FROM wp_t WHERE a < 100 WITH CHECK OPTION",
            "CREATE FUNCTION wp_after() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF tg_op = 'DELETE' THEN PERFORM wp_note('after ' || tg_op, old.a); ELSE PERFORM wp_note('after ' || tg_op, new.a); END IF; RETURN NULL; END $$",
            "CREATE TRIGGER wp_t_after AFTER INSERT OR UPDATE OR DELETE ON wp_t FOR EACH ROW EXECUTE FUNCTION wp_after()",
            "CREATE TABLE wp_b (a int)",
            "CREATE FUNCTION wp_before_write() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF tg_op = 'DELETE' THEN INSERT INTO wp_log VALUES ('write ' || tg_op, old.a); RETURN old; END IF; INSERT INTO wp_log VALUES ('write ' || tg_op, new.a); RETURN new; END $$",
            "CREATE FUNCTION wp_before_call() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF tg_op = 'DELETE' THEN PERFORM wp_note('call ' || tg_op, old.a); RETURN old; END IF; PERFORM wp_note('call ' || tg_op, new.a); RETURN new; END $$",
            "CREATE TRIGGER wp_b1 BEFORE INSERT OR UPDATE OR DELETE ON wp_b FOR EACH ROW EXECUTE FUNCTION wp_before_write()",
            "CREATE TRIGGER wp_b2 BEFORE INSERT OR UPDATE OR DELETE ON wp_b FOR EACH ROW EXECUTE FUNCTION wp_before_call()",
            "CREATE VIEW wp_iv AS SELECT a FROM wp_b",
            "CREATE FUNCTION wp_instead() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF tg_op = 'INSERT' THEN INSERT INTO wp_b VALUES (new.a); RETURN new; ELSIF tg_op = 'UPDATE' THEN UPDATE wp_b SET a = new.a WHERE a = old.a; RETURN new; END IF; DELETE FROM wp_b WHERE a = old.a; RETURN old; END $$",
            "CREATE TRIGGER wp_iv_instead INSTEAD OF INSERT OR UPDATE OR DELETE ON wp_iv FOR EACH ROW EXECUTE FUNCTION wp_instead()",
            "CREATE TABLE wp_src (k int, tag text)",
            "INSERT INTO wp_src VALUES (7, 'seven'), (8, 'eight')",
            "CREATE TABLE wp_m (a int, b int)",
            "CREATE FUNCTION wp_sql_merge() RETURNS int LANGUAGE sql VOLATILE AS $$ MERGE INTO wp_m t USING (SELECT g FROM generate_series(1, 3) g) s ON t.a = s.g WHEN NOT MATCHED THEN INSERT VALUES (s.g, wp_note('merge', s.g)); SELECT count(*)::int FROM wp_m $$",
            "CREATE TABLE wp_u (k int PRIMARY KEY)",
            "CREATE FUNCTION wp_two(tag text, x int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN RAISE NOTICE 'start % %', tag, x; INSERT INTO wp_u VALUES (x), (x + 1000); INSERT INTO wp_log VALUES (tag, x); RETURN x; END $$",
            "CREATE FUNCTION wp_sql_two(x int) RETURNS int LANGUAGE sql VOLATILE AS $$ INSERT INTO wp_u VALUES (x), (x + 1000); SELECT x $$",
            "CREATE TABLE wp_w (a int, b int)",
        ];
        let steps = [
            Step {
                sql: "INSERT INTO wp_v VALUES (1), (2)",
                data: None,
                hold: None,
                notices: &["after INSERT 1 sees 0", "after INSERT 2 sees 0"],
                error: None,
            },
            Step {
                sql: "UPDATE wp_v SET a = a + 10",
                data: None,
                hold: None,
                notices: &["after UPDATE 11 sees 0", "after UPDATE 12 sees 0"],
                error: None,
            },
            Step {
                sql: "DELETE FROM wp_v WHERE a = 12",
                data: None,
                hold: None,
                notices: &["after DELETE 12 sees 1"],
                error: None,
            },
            Step {
                sql: "INSERT INTO wp_cv VALUES (3), (4)",
                data: None,
                hold: None,
                notices: &["after INSERT 3 sees 0", "after INSERT 4 sees 0"],
                error: None,
            },
            Step {
                sql: "UPDATE wp_cv SET a = a + 10 WHERE a IN (3, 4)",
                data: None,
                hold: None,
                notices: &["after UPDATE 13 sees 0", "after UPDATE 14 sees 0"],
                error: None,
            },
            Step {
                sql: "INSERT INTO wp_cv VALUES (5), (500)",
                data: None,
                hold: None,
                notices: &[],
                error: Some(("44000", "new row violates check option for view \"wp_cv\"")),
            },
            Step {
                sql: "DELETE FROM wp_cv WHERE a = 14",
                data: None,
                hold: None,
                notices: &["after DELETE 14 sees 1"],
                error: None,
            },
            Step {
                sql: "INSERT INTO wp_b VALUES (1), (2)",
                data: None,
                hold: None,
                notices: &["call INSERT 1 sees 2", "call INSERT 2 sees 2"],
                error: None,
            },
            Step {
                sql: "UPDATE wp_b SET a = a + 10",
                data: None,
                hold: None,
                notices: &["call UPDATE 11 sees 2", "call UPDATE 12 sees 3"],
                error: None,
            },
            Step {
                sql: "DELETE FROM wp_b WHERE a = 12",
                data: None,
                hold: None,
                notices: &["call DELETE 12 sees 5"],
                error: None,
            },
            Step {
                sql: "INSERT INTO wp_b SELECT g FROM generate_series(30, 31) g",
                data: None,
                hold: None,
                notices: &["call INSERT 30 sees 1", "call INSERT 31 sees 1"],
                error: None,
            },
            Step {
                sql: "MERGE INTO wp_b t USING (VALUES (30), (32)) s(a) ON t.a = s.a WHEN MATCHED THEN UPDATE SET a = t.a + 100 WHEN NOT MATCHED THEN INSERT VALUES (s.a)",
                data: None,
                hold: None,
                notices: &["call UPDATE 130 sees 1", "call INSERT 32 sees 1"],
                error: None,
            },
            Step {
                sql: "WITH w AS (INSERT INTO wp_b VALUES (40), (41) RETURNING a) SELECT a FROM w ORDER BY a",
                data: None,
                hold: None,
                notices: &["call INSERT 40 sees 1", "call INSERT 41 sees 1"],
                error: None,
            },
            Step {
                sql: "INSERT INTO wp_iv VALUES (7), (8) RETURNING a",
                data: None,
                hold: None,
                notices: &["call INSERT 7 sees 1", "call INSERT 8 sees 1"],
                error: None,
            },
            Step {
                sql: "UPDATE wp_iv SET a = a + 10 FROM wp_src s WHERE wp_iv.a = s.k RETURNING wp_note(s.tag, wp_iv.a), s.tag",
                data: None,
                hold: None,
                notices: &[
                    "call UPDATE 17 sees 1",
                    "seven 17 sees 2",
                    "call UPDATE 18 sees 1",
                    "eight 18 sees 2",
                ],
                error: None,
            },
            Step {
                sql: "DELETE FROM wp_iv USING wp_src s WHERE wp_iv.a = s.k + 10 RETURNING wp_note(s.tag, wp_iv.a), s.tag",
                data: None,
                hold: None,
                notices: &[
                    "call DELETE 17 sees 4",
                    "seven 17 sees 5",
                    "call DELETE 18 sees 4",
                    "eight 18 sees 5",
                ],
                error: None,
            },
            Step {
                sql: "SELECT wp_sql_merge()",
                data: None,
                hold: None,
                notices: &["merge 2 sees 3", "merge 1 sees 3", "merge 3 sees 1"],
                error: None,
            },
            Step {
                sql: "COPY wp_b FROM STDIN",
                data: Some(
                    "50
51
",
                ),
                hold: None,
                notices: &["call INSERT 50 sees 1", "call INSERT 51 sees 1"],
                error: None,
            },
            Step {
                sql: "BEGIN",
                data: None,
                hold: None,
                notices: &[],
                error: None,
            },
            Step {
                sql: "COPY wp_b FROM STDIN (FORMAT csv)",
                data: Some(
                    "52
53
",
                ),
                hold: None,
                notices: &["call INSERT 52 sees 1", "call INSERT 53 sees 1"],
                error: None,
            },
            Step {
                sql: "COMMIT",
                data: None,
                hold: None,
                notices: &[],
                error: None,
            },
            Step {
                sql: "SELECT wp_two('select', 1)",
                data: None,
                hold: Some("INSERT INTO wp_u VALUES (1001)"),
                notices: &["start select 1"],
                error: None,
            },
            Step {
                sql: "INSERT INTO wp_w VALUES (2, wp_two('values', 2))",
                data: None,
                hold: Some("INSERT INTO wp_u VALUES (1002)"),
                notices: &["start values 2"],
                error: None,
            },
            Step {
                sql: "SELECT wp_sql_two(3)",
                data: None,
                hold: Some("INSERT INTO wp_u VALUES (1003)"),
                notices: &[],
                error: None,
            },
            Step {
                sql: "DO $$BEGIN PERFORM wp_sql_two(4); END$$",
                data: None,
                hold: Some("INSERT INTO wp_u VALUES (1004)"),
                notices: &[],
                error: None,
            },
            Step {
                sql: "DO $$BEGIN PERFORM wp_two('do', 5); END$$",
                data: None,
                hold: Some("INSERT INTO wp_u VALUES (1005)"),
                notices: &["start do 5"],
                error: None,
            },
        ];
        let finals = [
            (
                "SELECT string_agg(tag || ' ' || a, ', ' ORDER BY a, tag) FROM wp_log",
                "after INSERT 1, call INSERT 1, merge 1, select 1, write INSERT 1, after INSERT 2, call INSERT 2, merge 2, values 2, write INSERT 2, after INSERT 3, merge 3, after INSERT 4, do 5, call INSERT 7, write INSERT 7, call INSERT 8, write INSERT 8, after UPDATE 11, call UPDATE 11, write UPDATE 11, after DELETE 12, after UPDATE 12, call DELETE 12, call UPDATE 12, write DELETE 12, write UPDATE 12, after UPDATE 13, after DELETE 14, after UPDATE 14, call DELETE 17, call UPDATE 17, seven 17, seven 17, write DELETE 17, write UPDATE 17, call DELETE 18, call UPDATE 18, eight 18, eight 18, write DELETE 18, write UPDATE 18, call INSERT 30, write INSERT 30, call INSERT 31, write INSERT 31, call INSERT 32, write INSERT 32, call INSERT 40, write INSERT 40, call INSERT 41, write INSERT 41, call INSERT 50, write INSERT 50, call INSERT 51, write INSERT 51, call INSERT 52, write INSERT 52, call INSERT 53, write INSERT 53, call UPDATE 130, write UPDATE 130",
            ),
            (
                "SELECT string_agg(a::text, ', ' ORDER BY a) FROM wp_t",
                "11, 13",
            ),
            (
                "SELECT string_agg(a::text, ', ' ORDER BY a) FROM wp_b",
                "11, 31, 32, 40, 41, 50, 51, 52, 53, 130",
            ),
            (
                "SELECT string_agg(a || ':' || b, ', ' ORDER BY a) FROM wp_m",
                "1:1, 2:2, 3:3",
            ),
            (
                "SELECT string_agg(k::text, ', ' ORDER BY k) FROM wp_u",
                "1, 2, 3, 4, 5, 1001, 1002, 1003, 1004, 1005",
            ),
            (
                "SELECT string_agg(a || ':' || b, ', ' ORDER BY a) FROM wp_w",
                "2:2",
            ),
        ];
        type Configure = fn(&mut crate::config::Config);
        let configurations: [(&str, Configure); 2] =
            [("write-progress", |_| {}), ("write-progress-spill", spill)];
        for (name, configure) in configurations {
            let (server, address, _operations) = start_four_worker_server(name, configure);
            for extended in [false, true] {
                let mut control = TestClient::connect(address);
                for statement in setup {
                    control.query(statement).unwrap();
                }
                let mut session = TestClient::connect(address);
                for step in &steps {
                    let context = format!("{name} extended={extended} {}", step.sql);
                    session.notices.clear();
                    let run = |session: &mut TestClient| match step.data {
                        Some(data) => session.copy_in(step.sql, data.as_bytes(), 3, extended),
                        None if extended => session.extended(step.sql),
                        None => session.query(step.sql),
                    };
                    let result = match step.hold {
                        None => run(&mut session),
                        Some(hold) => {
                            control.query("BEGIN").unwrap();
                            control.query(hold).unwrap();
                            std::thread::scope(|scope| {
                                let waiter = scope.spawn(|| run(&mut session));
                                await_lock_waiters(&mut TestClient::connect(address), 1);
                                control.query("ROLLBACK").unwrap();
                                waiter
                                    .join()
                                    .unwrap_or_else(|_| panic!("{context} timed out"))
                            })
                        }
                    };
                    match (result, step.error) {
                        (Ok(_), None) => {}
                        (Err((code, message)), Some((expected_code, expected_message))) => {
                            assert_eq!(
                                (code.as_str(), message.as_str()),
                                (expected_code, expected_message),
                                "{context}"
                            );
                        }
                        (result, _) => panic!("{context}: {result:?}"),
                    }
                    let mut notices = session.notices.clone();
                    notices.sort();
                    let mut expected = step.notices.to_vec();
                    expected.sort_unstable();
                    assert_eq!(notices, expected, "{context}");
                }
                for (sql, expected) in finals {
                    assert_eq!(session.value(sql), expected, "{name} extended={extended}");
                }
                drop(session);
                for statement in [
                    "DROP VIEW wp_v, wp_cv, wp_iv",
                    "DROP TABLE wp_log, wp_t, wp_b, wp_src, wp_m, wp_u, wp_w",
                    "DROP FUNCTION wp_note, wp_after, wp_before_write, wp_before_call, wp_instead, wp_sql_merge, wp_two, wp_sql_two",
                ] {
                    control.query(statement).unwrap();
                }
            }
            drop(server);
        }
    }

    /// An `INSERT ... SELECT` source pulled row by row, as PostgreSQL's
    /// executor pulls it: calls of volatile routines in its `WHERE`, inner
    /// join conditions, derived tables, `VALUES` lists, views and rule
    /// actions run as each row is written and see the rows written before
    /// them, while sorts, limits and aggregates still compute their input
    /// first. A data-modifying `WITH` query inside a PL/pgSQL, SQL-language
    /// or dynamic routine body, a trigger or a `DO` block calls PL/pgSQL
    /// functions the same way. Expected values are PostgreSQL 18.7's, in
    /// memory and with a forced spill, on both protocols and four workers.
    #[test]
    fn insert_sources_call_routines_row_by_row() {
        fn spill(config: &mut crate::config::Config) {
            config.object_store_on = true;
            config.memtable_bytes = 256 << 10;
        }
        let setup = [
            "CREATE TABLE rs_log (tag text, a int)",
            "CREATE TABLE rs_seen (tag text, a int)",
            "CREATE FUNCTION rs_n() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$BEGIN RETURN (SELECT count(*) FROM rs_log); END$$",
            "CREATE FUNCTION rs_sqln() RETURNS bigint LANGUAGE sql VOLATILE AS $$SELECT count(*) FROM rs_log$$",
            "CREATE FUNCTION rs_obs(tag text) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$BEGIN INSERT INTO rs_seen VALUES (tag, (SELECT count(*) FROM rs_log)); RETURN true; END$$",
            "CREATE FUNCTION rs_ok(x int) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$BEGIN RETURN x % 2 = 1 OR (SELECT count(*) FROM rs_log) > 1000; END$$",
            "CREATE TABLE rs_s (g int, h int)",
            "INSERT INTO rs_s VALUES (1, 10), (2, 0), (3, 30)",
            "CREATE SEQUENCE rs_q",
            "CREATE VIEW rs_v AS SELECT g, rs_n() AS n FROM rs_s",
            "CREATE TABLE rs_r (a int)",
            "CREATE RULE rs_r_also AS ON INSERT TO rs_r DO ALSO INSERT INTO rs_log VALUES ('rule', NEW.a)",
            "CREATE TABLE rs_rw (a int, b text)",
            "CREATE RULE rs_rw_also AS ON INSERT TO rs_rw WHERE NEW.a > 0 DO ALSO INSERT INTO rs_log VALUES ('rulewhere', NEW.a)",
            "CREATE FUNCTION rs_selinto() RETURNS int LANGUAGE plpgsql AS $$DECLARE n int; BEGIN WITH w AS (INSERT INTO rs_log SELECT 'selinto', rs_n() FROM rs_s RETURNING a) SELECT count(*) INTO n FROM w; RETURN n; END$$",
            "CREATE FUNCTION rs_dyn() RETURNS int LANGUAGE plpgsql AS $$DECLARE n int; BEGIN EXECUTE 'WITH w AS (INSERT INTO rs_log SELECT ''dyn'', rs_n() FROM rs_s RETURNING a) SELECT count(*) FROM w' INTO n; RETURN n; END$$",
            "CREATE FUNCTION rs_sql() RETURNS bigint LANGUAGE sql AS $$WITH w AS (INSERT INTO rs_log SELECT 'sql', rs_n() FROM rs_s RETURNING a) SELECT count(*) FROM w$$",
            "CREATE FUNCTION rs_retq() RETURNS SETOF int LANGUAGE plpgsql AS $$BEGIN RETURN QUERY WITH w AS (INSERT INTO rs_log SELECT 'retq', rs_n() FROM rs_s RETURNING a) SELECT a::int FROM w; END$$",
            "CREATE FUNCTION rs_loop() RETURNS int LANGUAGE plpgsql AS $$DECLARE r record; n int := 0; BEGIN FOR r IN WITH w AS (INSERT INTO rs_log SELECT 'loop', rs_n() FROM rs_s RETURNING a) SELECT a FROM w LOOP n := n + 1; END LOOP; RETURN n; END$$",
            "CREATE FUNCTION rs_upd() RETURNS int LANGUAGE plpgsql AS $$DECLARE n int; BEGIN WITH w AS (UPDATE rs_s SET h = h + rs_n() * 0 RETURNING g) SELECT count(*) INTO n FROM w; RETURN n; END$$",
            "CREATE FUNCTION rs_sqlcall() RETURNS int LANGUAGE plpgsql AS $$DECLARE n int; BEGIN WITH w AS (INSERT INTO rs_log SELECT 'sqlcall', rs_sqln() FROM rs_s RETURNING a) SELECT count(*) INTO n FROM w; RETURN n; END$$",
            "CREATE FUNCTION rs_trigger() RETURNS trigger LANGUAGE plpgsql AS $$DECLARE n int; BEGIN WITH w AS (INSERT INTO rs_log SELECT 'trigger', rs_n() FROM generate_series(1, 2) RETURNING a) SELECT count(*) INTO n FROM w; RETURN NEW; END$$",
            "CREATE TABLE rs_tt (a int)",
            "CREATE TRIGGER rs_tt_before BEFORE INSERT ON rs_tt FOR EACH ROW EXECUTE FUNCTION rs_trigger()",
        ];
        let steps = [
            "INSERT INTO rs_log SELECT 'out', rs_n() FROM rs_s",
            "INSERT INTO rs_log SELECT 'where', g FROM rs_s WHERE rs_obs('where')",
            "INSERT INTO rs_log SELECT 'whereand', g FROM rs_s WHERE g > 0 AND rs_obs('whereand')",
            "INSERT INTO rs_log SELECT 'join', s.g FROM rs_s s JOIN rs_s t ON s.g = t.g AND rs_obs('join')",
            "INSERT INTO rs_log SELECT 'union', g FROM rs_s WHERE rs_obs('union1') UNION ALL SELECT 'union', g FROM rs_s WHERE rs_obs('union2')",
            "INSERT INTO rs_log SELECT 'from', n FROM (SELECT rs_n() AS n FROM rs_s) s",
            "INSERT INTO rs_log SELECT 'fromsql', n FROM (SELECT rs_sqln() AS n FROM rs_s) s",
            "INSERT INTO rs_log SELECT 'nested', n FROM (SELECT n FROM (SELECT rs_n() AS n FROM rs_s) a) b",
            "INSERT INTO rs_log SELECT 'fromwhere', g FROM (SELECT g FROM rs_s WHERE rs_obs('fromwhere')) s",
            "INSERT INTO rs_log SELECT 'outerwhere', n FROM (SELECT rs_n() AS n FROM rs_s) s WHERE n > 0",
            "INSERT INTO rs_log SELECT 'twice', n + n FROM (SELECT rs_n() AS n FROM rs_s) s",
            "INSERT INTO rs_log SELECT 'unused', 7 FROM (SELECT rs_n() AS n, g FROM rs_s) s",
            "INSERT INTO rs_log SELECT 'values', v FROM (VALUES (rs_n()), (rs_n()), (rs_n())) s(v)",
            "INSERT INTO rs_log SELECT 'mixed', v FROM (VALUES (1), (rs_n()), (2::bigint)) s(v)",
            "INSERT INTO rs_log SELECT 'unionfrom', n FROM (SELECT rs_n() AS n FROM rs_s UNION ALL SELECT -rs_n() FROM rs_s WHERE g = 1) s",
            "INSERT INTO rs_log SELECT 'view', n FROM rs_v",
            "INSERT INTO rs_log SELECT 'viewwhere', n FROM rs_v WHERE g <> 2",
            "WITH c AS (SELECT rs_n() AS n FROM rs_s) INSERT INTO rs_log SELECT 'cte', n FROM c",
            "INSERT INTO rs_log SELECT 'leftjoin', s.g FROM rs_s s LEFT JOIN rs_s t ON s.g = t.g AND rs_ok(t.g)",
            "INSERT INTO rs_log SELECT 'order', rs_n() FROM rs_s ORDER BY g DESC LIMIT 2",
            "INSERT INTO rs_log SELECT 'lazy', 100 / h FROM rs_s WHERE rs_ok(g)",
            "INSERT INTO rs_log SELECT 'seq', nextval('rs_q') FROM rs_s WHERE rs_ok(g)",
            "INSERT INTO rs_log SELECT 'case', g FROM rs_s WHERE CASE WHEN g = 2 THEN NULL ELSE rs_ok(g) END",
            "INSERT INTO rs_log SELECT 'agg', max(rs_n()) FROM rs_s",
            "INSERT INTO rs_log SELECT 'agg2', count(*) + max(rs_n()) FROM rs_s GROUP BY g",
            "INSERT INTO rs_log SELECT 'window', rs_n() + 0 * count(*) OVER () FROM rs_s",
            "INSERT INTO rs_r VALUES (rs_n()), (rs_n())",
            "INSERT INTO rs_r SELECT rs_n() FROM rs_s",
            "INSERT INTO rs_rw VALUES (rs_n(), 'x'), (rs_n() * 0, 'y'), (rs_n(), 'z')",
            "WITH w AS (INSERT INTO rs_log SELECT 'with', rs_n() FROM rs_s RETURNING a) INSERT INTO rs_log SELECT 'withmain', a FROM w",
            "SELECT rs_selinto()",
            "SELECT rs_dyn()",
            "SELECT rs_sql()",
            "SELECT count(*) FROM rs_retq()",
            "SELECT rs_loop()",
            "SELECT rs_upd()",
            "SELECT rs_sqlcall()",
            "INSERT INTO rs_tt VALUES (1), (2)",
            "DO $$DECLARE n int; BEGIN WITH w AS (INSERT INTO rs_log SELECT 'do', rs_n() FROM rs_s RETURNING a) SELECT count(*) INTO n FROM w; END$$",
        ];
        let finals = [
            (
                "SELECT string_agg(tag || ' ' || a, ', ' ORDER BY a, tag) FROM rs_log",
                "unionfrom -48, out 0, case 1, fromwhere 1, join 1, leftjoin 1, mixed 1, out 1, seq 1, union 1, union 1, where 1, whereand 1, fromwhere 2, join 2, leftjoin 2, mixed 2, out 2, seq 2, union 2, union 2, where 2, whereand 2, case 3, fromwhere 3, join 3, lazy 3, leftjoin 3, union 3, union 3, where 3, whereand 3, unused 7, unused 7, unused 7, lazy 10, from 18, from 19, from 20, fromsql 21, fromsql 22, fromsql 23, nested 24, nested 25, nested 26, outerwhere 30, outerwhere 31, outerwhere 32, values 39, values 40, values 41, mixed 43, unionfrom 45, unionfrom 46, unionfrom 47, view 49, view 50, view 51, viewwhere 52, viewwhere 53, cte 54, cte 55, cte 56, order 60, order 61, twice 66, agg 68, twice 68, agg2 70, agg2 70, agg2 70, twice 70, window 72, window 73, window 74, rule 75, rule 76, rule 77, rule 78, rule 79, rulewhere 80, rulewhere 81, with 82, withmain 82, with 84, withmain 84, with 86, withmain 86, selinto 88, selinto 89, selinto 90, dyn 91, dyn 92, dyn 93, sql 94, sql 95, sql 96, retq 97, retq 98, retq 99, loop 100, loop 101, loop 102, sqlcall 103, sqlcall 104, sqlcall 105, trigger 106, trigger 107, trigger 108, trigger 109, do 110, do 111, do 112",
            ),
            (
                "SELECT string_agg(tag || ' ' || a, ', ' ORDER BY a, tag) FROM rs_seen",
                "where 3, where 4, where 5, whereand 6, whereand 7, whereand 8, join 9, join 10, join 11, union1 12, union1 13, union1 14, union2 15, union2 16, union2 17, fromwhere 27, fromwhere 28, fromwhere 29",
            ),
            ("SELECT nextval('rs_q')", "3"),
        ];
        type Configure = fn(&mut crate::config::Config);
        let configurations: [(&str, Configure); 2] =
            [("row-sources", |_| {}), ("row-sources-spill", spill)];
        for (name, configure) in configurations {
            let (server, address, _operations) = start_four_worker_server(name, configure);
            for extended in [false, true] {
                let mut control = TestClient::connect(address);
                for statement in setup {
                    control.query(statement).unwrap();
                }
                let mut session = TestClient::connect(address);
                for step in steps {
                    let result = if extended {
                        session.extended(step)
                    } else {
                        session.query(step)
                    };
                    if let Err(error) = result {
                        panic!("{name} extended={extended} {step}: {error:?}");
                    }
                }
                for (sql, expected) in finals {
                    assert_eq!(
                        session.value(sql),
                        expected,
                        "{name} extended={extended} {sql}"
                    );
                }
                drop(session);
                for statement in [
                    "DROP VIEW rs_v",
                    "DROP TABLE rs_log, rs_seen, rs_s, rs_r, rs_rw, rs_tt",
                    "DROP SEQUENCE rs_q",
                    "DROP FUNCTION rs_n, rs_sqln, rs_obs, rs_ok, rs_selinto, rs_dyn, rs_sql, rs_retq, rs_loop, rs_upd, rs_sqlcall, rs_trigger",
                ] {
                    control.query(statement).unwrap();
                }
            }
            drop(server);
        }
    }

    /// Correlated subqueries, `LIMIT` and `OFFSET` in an `INSERT ... SELECT`
    /// source run their calls as PostgreSQL 18.7 pulls the source's rows:
    /// the expected logs are PostgreSQL's for the same statements.
    #[test]
    fn insert_source_subqueries_and_limits_call_row_by_row() {
        fn spill(config: &mut crate::config::Config) {
            config.object_store_on = true;
            config.memtable_bytes = 256 << 10;
        }
        let setup = [
            "CREATE TABLE rw_log (tag text, a int)",
            "CREATE TABLE rw_seen (tag text, a int)",
            "CREATE FUNCTION rw_n() RETURNS bigint LANGUAGE plpgsql VOLATILE AS $$BEGIN RETURN (SELECT count(*) FROM rw_log); END$$",
            "CREATE FUNCTION rw_obs(tag text) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$BEGIN INSERT INTO rw_seen VALUES (tag, (SELECT count(*) FROM rw_log)); RETURN true; END$$",
            "CREATE FUNCTION rw_odd(x int) RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$BEGIN INSERT INTO rw_seen VALUES ('odd', (SELECT count(*) FROM rw_log)); RETURN x % 2 = 1; END$$",
            "CREATE TABLE rw_s (g int, h int)",
            "INSERT INTO rw_s VALUES (1, 10), (2, 20), (3, 30)",
        ];
        let steps = [
            "INSERT INTO rw_log SELECT 'corr', (SELECT rw_n() + s.g * 0) FROM rw_s s",
            "INSERT INTO rw_log SELECT 'corrwhere', g FROM rw_s s WHERE (SELECT rw_obs('corrwhere') AND s.g > 0)",
            "INSERT INTO rw_log SELECT 'exists', g FROM rw_s s WHERE EXISTS (SELECT 1 WHERE rw_obs('exists') AND s.g > 0)",
            "INSERT INTO rw_log SELECT 'notexists', g FROM rw_s s WHERE NOT EXISTS (SELECT 1 WHERE rw_odd(s.g))",
            "INSERT INTO rw_log SELECT 'corrscan', (SELECT count(*) FROM rw_log WHERE rw_odd(s.g) IS NOT NULL) FROM rw_s s",
            "INSERT INTO rw_log SELECT 'uncorr', (SELECT rw_n()) FROM rw_s",
            "INSERT INTO rw_log SELECT 'dcorr', n FROM (SELECT (SELECT rw_n() + s.g * 0) AS n FROM rw_s s) d",
            "INSERT INTO rw_log SELECT 'corrcase', CASE WHEN s.g = 2 THEN -1 ELSE (SELECT rw_n() + s.g * 0) END FROM rw_s s",
            "INSERT INTO rw_log SELECT 'limit', g FROM rw_s WHERE rw_obs('limit') LIMIT 2",
            "INSERT INTO rw_log SELECT 'limitodd', g FROM rw_s WHERE rw_odd(g) LIMIT 1",
            "INSERT INTO rw_log SELECT 'offset', g FROM rw_s WHERE rw_obs('offset') OFFSET 1 LIMIT 1",
            "INSERT INTO rw_log SELECT 'limit0', g FROM rw_s WHERE rw_obs('limit0') LIMIT 0",
            "INSERT INTO rw_log SELECT 'limitout', rw_n() FROM rw_s WHERE rw_obs('limitout') LIMIT 2",
            "INSERT INTO rw_log SELECT 'ulimit', g FROM rw_s WHERE rw_obs('ulimit1') UNION ALL SELECT 'ulimit', g FROM rw_s WHERE rw_obs('ulimit2') LIMIT 4",
            "INSERT INTO rw_log SELECT 'rlimit', n FROM (SELECT rw_n() AS n FROM rw_s) s LIMIT 2",
            "INSERT INTO rw_log SELECT 'rwlimit', n FROM (SELECT rw_n() AS n FROM rw_s) s WHERE n % 2 = 0 LIMIT 1",
            "INSERT INTO rw_log SELECT 'gs', rw_n() FROM generate_series(1, 5) g LIMIT 2",
            "INSERT INTO rw_log SELECT 'tbl', rw_n() FROM rw_s LIMIT 2",
            "INSERT INTO rw_log SELECT 'gsoff', rw_n() FROM generate_series(1, 5) g OFFSET 1 LIMIT 2",
            "INSERT INTO rw_log SELECT 'gswhere', g FROM generate_series(1, 5) g WHERE rw_obs('gswhere') LIMIT 2",
            "INSERT INTO rw_log SELECT 'gsboth', rw_n() FROM generate_series(1, 5) g WHERE rw_obs('gsboth') OFFSET 1 LIMIT 2",
            "INSERT INTO rw_log SELECT 'lnull', rw_n() FROM rw_s WHERE rw_obs('lnull') LIMIT NULL",
            "INSERT INTO rw_log SELECT 'lall', rw_n() FROM rw_s WHERE rw_obs('lall') LIMIT ALL",
            "INSERT INTO rw_log SELECT 'lexpr', g FROM rw_s WHERE rw_obs('lexpr') LIMIT (SELECT 1 + 1)",
            "INSERT INTO rw_log SELECT 'ordlim', g FROM rw_s WHERE rw_obs('ordlim') ORDER BY g DESC LIMIT 2",
            "INSERT INTO rw_log SELECT 'joinlim', s.g FROM rw_s s JOIN rw_s t ON s.g = t.g AND rw_obs('joinlim') LIMIT 2",
            "INSERT INTO rw_log SELECT 'grouped', rw_n() FROM rw_s GROUP BY g % 2 ORDER BY g % 2",
            "INSERT INTO rw_log SELECT 'grouplim', rw_n() FROM rw_s GROUP BY g ORDER BY g OFFSET 1 LIMIT 1",
            "INSERT INTO rw_log SELECT 'groupwhere', rw_n() FROM rw_s WHERE rw_obs('groupwhere') GROUP BY g LIMIT 1",
            "INSERT INTO rw_log SELECT 'groupmax', max(g) FROM rw_s WHERE rw_obs('groupmax') GROUP BY g",
            "SELECT max(g) FROM rw_s WHERE rw_obs('groupsel') GROUP BY g",
            "SELECT g, count(*) OVER () FROM rw_s WHERE rw_obs('window')",
            "INSERT INTO rw_log SELECT 'corrin', g FROM rw_s s WHERE s.g IN (SELECT t.g FROM rw_s t WHERE t.g = s.g AND rw_obs('corrin'))",
            "SELECT g FROM rw_s t WHERE rw_obs('cheap') AND t.g = 2",
            "WITH c AS (SELECT rw_n() AS n FROM rw_s) INSERT INTO rw_log SELECT 'c2a', n FROM c UNION ALL SELECT 'c2b', n FROM c",
            "WITH c AS (SELECT rw_n() AS n FROM rw_s) INSERT INTO rw_log SELECT 'c3a', n FROM c UNION ALL SELECT 'c3b', n + 1000 FROM c WHERE n % 2 = 0",
            "WITH c AS (SELECT g FROM rw_s WHERE rw_obs('c4')) INSERT INTO rw_log SELECT 'c4a', g FROM c UNION ALL SELECT 'c4b', g FROM c",
            "WITH c AS (SELECT g, rw_n() AS n FROM rw_s WHERE rw_odd(g)) INSERT INTO rw_log SELECT 'c5a', n FROM c UNION ALL SELECT 'c5b', g FROM c UNION ALL SELECT 'c5c', n FROM c",
        ];
        let finals = [
            (
                "SELECT string_agg(tag || ' ' || a, ', ' ORDER BY a, tag) FROM rw_log",
                "corrcase -1, corr 0, c4a 1, c4b 1, c5b 1, corr 1, corrin 1, corrwhere 1, exists 1, groupmax 1, gswhere 1, joinlim 1, lexpr 1, limit 1, limitodd 1, ulimit 1, ulimit 1, c4a 2, c4b 2, corr 2, corrin 2, corrwhere 2, exists 2, groupmax 2, gswhere 2, joinlim 2, lexpr 2, limit 2, notexists 2, offset 2, ordlim 2, ulimit 2, c4a 3, c4b 3, c5b 3, corrin 3, corrwhere 3, exists 3, groupmax 3, ordlim 3, ulimit 3, corrscan 10, corrscan 10, corrscan 10, uncorr 13, uncorr 13, uncorr 13, dcorr 16, dcorr 17, dcorr 18, corrcase 19, corrcase 21, limitout 26, limitout 27, rlimit 32, rlimit 33, rwlimit 34, gs 35, gs 36, tbl 37, tbl 38, gsoff 39, gsoff 40, gsboth 43, gsboth 44, lnull 45, lnull 46, lnull 47, lall 48, lall 49, lall 50, grouped 57, grouped 58, grouplim 59, groupwhere 60, c2a 67, c2b 67, c2a 68, c2b 68, c2a 69, c2b 69, c3a 73, c3a 74, c3a 75, c5a 83, c5c 83, c5a 84, c5c 84, c3b 1074",
            ),
            (
                "SELECT string_agg(tag || ' ' || a, ', ' ORDER BY a, tag) FROM rw_seen",
                "corrwhere 3, corrwhere 4, corrwhere 5, exists 6, exists 7, exists 8, odd 9, odd 9, odd 10, odd 10, odd 10, odd 10, odd 10, odd 10, odd 10, odd 10, odd 10, odd 10, odd 10, odd 11, odd 11, odd 11, odd 11, odd 11, odd 11, odd 11, odd 11, odd 11, odd 11, odd 12, odd 12, odd 12, odd 12, odd 12, odd 12, odd 12, odd 12, odd 12, odd 12, limit 22, limit 23, odd 24, offset 25, offset 25, limitout 26, limitout 27, ulimit1 28, ulimit1 29, ulimit1 30, ulimit2 31, gswhere 41, gswhere 42, gsboth 43, gsboth 43, gsboth 44, lnull 45, lnull 46, lnull 47, lall 48, lall 49, lall 50, lexpr 51, lexpr 52, ordlim 53, ordlim 53, ordlim 53, joinlim 55, joinlim 56, groupwhere 60, groupwhere 60, groupwhere 60, groupmax 61, groupmax 61, groupmax 61, corrin 64, corrin 64, corrin 64, groupsel 64, groupsel 64, groupsel 64, window 64, window 64, window 64, cheap 67, c4 77, c4 78, c4 79, odd 83, odd 84, odd 84",
            ),
        ];
        type Configure = fn(&mut crate::config::Config);
        let configurations: [(&str, Configure); 2] =
            [("row-windows", |_| {}), ("row-windows-spill", spill)];
        for (name, configure) in configurations {
            let (server, address, _operations) = start_four_worker_server(name, configure);
            for extended in [false, true] {
                let mut control = TestClient::connect(address);
                for statement in setup {
                    control.query(statement).unwrap();
                }
                let mut session = TestClient::connect(address);
                for step in steps {
                    let result = if extended {
                        session.extended(step)
                    } else {
                        session.query(step)
                    };
                    if let Err(error) = result {
                        panic!("{name} extended={extended} {step}: {error:?}");
                    }
                }
                for (sql, expected) in finals {
                    assert_eq!(
                        session.value(sql),
                        expected,
                        "{name} extended={extended} {sql}"
                    );
                }
                drop(session);
                control.query("DROP TABLE rw_log, rw_seen, rw_s").unwrap();
                control.query("DROP FUNCTION rw_n, rw_obs, rw_odd").unwrap();
            }
            drop(server);
        }
    }

    /// Once the server closes a session, another session sees none of its
    /// temporary relations. Exercise both Terminate and a bare disconnect.
    #[test]
    fn closed_sessions_leave_no_temporary_relations() {
        use std::io::{Read, Write};
        let (server, address, _operations) = start_four_worker_server("temp-close", |_| {});
        let mut observer = TestClient::connect(address);
        let count = "SELECT count(*) FROM pg_class WHERE relpersistence = 't'";
        for round in 0..40 {
            let mut session = TestClient::connect(address);
            session
                .query(
                    "CREATE TEMP TABLE kept (id int PRIMARY KEY) ON COMMIT PRESERVE ROWS; \
                     CREATE TEMP SEQUENCE kept_seq; INSERT INTO kept VALUES (1)",
                )
                .unwrap();
            assert_eq!(observer.value(count), "3", "round {round}");
            if round % 2 == 0 {
                session.stream.write_all(b"X\0\0\0\x04").unwrap();
            }
            session.stream.shutdown(std::net::Shutdown::Write).unwrap();
            // The server drops the socket after removing temporary relations.
            // A client FIN alone does not order queries on another connection.
            assert_eq!(session.stream.read(&mut [0]).unwrap(), 0, "round {round}");
            drop(session);
            let rows = observer.extended(count).unwrap();
            assert_eq!(rows, [[Some("0".to_owned())]], "round {round}");
        }
        drop(observer);
        drop(server);
    }

    /// A request whose first statement starts in a shared step and stops
    /// for an exclusive one reports its parse-time notices once: the rerun
    /// is invisible to the client, as in PostgreSQL 18.
    #[test]
    fn rerun_requests_report_parse_notices_once() {
        let (server, address, _operations) = start_four_worker_server("parse-notices", |_| {});
        let global = "GLOBAL is deprecated in temporary table creation";
        for round in 0..6 {
            let mut session = TestClient::connect(address);
            let rows = session
                .query(&format!(
                    "SELECT random() >= 0; \
                     CREATE GLOBAL TEMPORARY TABLE parse_notice_{round} (id integer)"
                ))
                .unwrap();
            assert_eq!(rows, vec![vec![Some("t".to_owned())]], "round {round}");
            assert_eq!(session.notices, [global], "round {round}");
            session
                .query("CREATE GLOBAL TEMPORARY TABLE parse_notice_alone (id integer)")
                .unwrap();
            assert_eq!(session.notices, [global, global], "round {round}");
        }
        drop(server);
    }

    /// Loading PL/pgSQL is a session effect a statement retry does not
    /// repeat: its placeholder warning reaches the client exactly once, as
    /// in PostgreSQL 18, even when the loading statement starts in a shared
    /// step beside other sessions' reads.
    #[test]
    fn plpgsql_load_warns_once_on_several_workers() {
        let (server, address, _operations) = start_four_worker_server("plpgsql-load", |_| {});
        let mut control = TestClient::connect(address);
        control
            .query(
                "CREATE TABLE facts (id int PRIMARY KEY); \
                 INSERT INTO facts SELECT generate_series(1, 500); \
                 CREATE FUNCTION plpgsql_one() RETURNS int \
                 LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$; \
                 CREATE ROLE pl_load_plain",
            )
            .unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let stop = std::sync::Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut reader = TestClient::connect(address);
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        assert_eq!(reader.value("SELECT count(*) FROM facts"), "500");
                    }
                })
            })
            .collect();
        let removed = "invalid configuration parameter name \"plpgsql.foo\", removing it";
        for round in 0..10 {
            let mut session = TestClient::connect(address);
            if round % 3 == 2 {
                // Loading checks each placeholder the session set as its
                // parameter, warning about a value it rejects and one the
                // current role could not have set.
                session
                    .query(
                        "SET plpgsql.print_strict_params = 'maybe'; \
                         SET ROLE pl_load_plain; \
                         SET plpgsql.variable_conflict = 'use_column'",
                    )
                    .unwrap();
                session
                    .query("DO $$ BEGIN RAISE NOTICE 'loaded'; END $$")
                    .unwrap();
                assert_eq!(
                    session.notices,
                    [
                        "permission denied to set parameter \"plpgsql.variable_conflict\"",
                        "parameter \"plpgsql.print_strict_params\" requires a Boolean value",
                        "loaded",
                    ],
                    "round {round}"
                );
                continue;
            }
            session.query("SET plpgsql.foo = 'x'").unwrap();
            if round % 3 == 0 {
                let block = "DO $$ BEGIN RAISE NOTICE 'hi'; END $$";
                session.query(block).unwrap();
                assert_eq!(session.notices, [removed, "hi"], "round {round}");
                session.query(block).unwrap();
                assert_eq!(session.notices, [removed, "hi", "hi"], "round {round}");
            } else {
                assert_eq!(
                    session
                        .query("SELECT plpgsql_one() FROM facts WHERE id = 1")
                        .unwrap(),
                    vec![vec![Some("1".to_owned())]]
                );
                assert_eq!(session.notices, [removed], "round {round}");
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
        drop(control);
        drop(server);
    }

    /// Statements that prepare routine inputs (domain-typed SQL function
    /// arguments) or run routines through `pg_settings` rules stop a shared
    /// step for an exclusive one, through the simple and the extended
    /// protocol alike, while other sessions keep reading beside them.
    #[test]
    fn routine_inputs_stop_shared_steps_on_both_protocols() {
        let (server, address, _operations) = start_four_worker_server("routine-inputs", |_| {});
        let mut control = TestClient::connect(address);
        control
            .query(
                "CREATE DOMAIN wire_srf_count AS integer CHECK (VALUE > 0); \
                 CREATE FUNCTION wire_srf_scalar(value wire_srf_count) RETURNS wire_srf_count \
                 LANGUAGE SQL AS 'SELECT $1'; \
                 CREATE FUNCTION wire_srf_record(value integer) \
                 RETURNS TABLE(number integer, source text) LANGUAGE SQL \
                 AS 'SELECT 1, ''integer'''; \
                 CREATE FUNCTION wire_srf_record(value wire_srf_count) \
                 RETURNS TABLE(label text, accepted boolean) LANGUAGE SQL \
                 AS 'SELECT ''domain'', true'; \
                 CREATE TABLE wire_srf_input(value wire_srf_count); \
                 INSERT INTO wire_srf_input VALUES (1); \
                 CREATE TABLE facts (id int PRIMARY KEY); \
                 INSERT INTO facts SELECT generate_series(1, 500)",
            )
            .unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let stop = std::sync::Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut reader = TestClient::connect(address);
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        assert_eq!(reader.value("SELECT count(*) FROM facts"), "500");
                    }
                })
            })
            .collect();
        let srf = "SELECT wire_srf_scalar(input.value), (wire_srf_record(input.value)).* \
                   FROM wire_srf_input AS input";
        let mut session = TestClient::connect(address);
        let expected = vec![vec![
            Some("1".to_owned()),
            Some("domain".to_owned()),
            Some("t".to_owned()),
        ]];
        for _ in 0..20 {
            assert_eq!(session.extended(srf).unwrap(), expected);
            assert_eq!(session.query(srf).unwrap(), expected);
        }
        let row = |value: &str| vec![vec![Some(value.to_owned())]];
        session
            .query("UPDATE pg_settings SET setting = '2' WHERE name = 'extra_float_digits'")
            .unwrap();
        assert_eq!(session.query("SHOW extra_float_digits").unwrap(), row("2"));
        session
            .query(
                "CREATE FUNCTION settings_in_sql() RETURNS text LANGUAGE sql AS $$ \
                 UPDATE pg_settings SET setting = '3' WHERE name = 'extra_float_digits'; \
                 SELECT current_setting('extra_float_digits') $$",
            )
            .unwrap();
        for _ in 0..20 {
            assert_eq!(session.query("SELECT settings_in_sql()").unwrap(), row("3"));
            assert_eq!(
                session.extended("SELECT settings_in_sql()").unwrap(),
                row("3")
            );
            session.query("RESET extra_float_digits").unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
        drop(session);
        drop(control);
        drop(server);
    }

    #[test]
    fn a_process_runs_one_server_at_a_time() {
        let _one_server = one_test_server();
        let claim = super::ServerClaim::take().unwrap();
        assert!(matches!(
            super::ServerClaim::take(),
            Err(super::ServerSetupError::AlreadyRunning)
        ));
        drop(claim);
        drop(super::ServerClaim::take().unwrap());
    }

    #[test]
    fn listener_rebinds_after_active_connection_closes() {
        let listener = bind_listener("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(address).unwrap();
            let mut byte = [0; 1];
            assert_eq!(stream.read(&mut byte).unwrap(), 0);
        });
        let (stream, _) = listener.accept().unwrap();
        drop(stream);
        drop(listener);
        client.join().unwrap();

        let replacement = bind_listener(&address.to_string()).unwrap();
        assert_eq!(replacement.local_addr().unwrap(), address);
    }

    #[test]
    fn operational_http_parser_waits_for_headers_and_accepts_exact_get_targets() {
        assert_eq!(
            parse_operations_request(b"GET /readyz HTTP/1.1\r\n"),
            Ok(None)
        );
        for (target, endpoint) in [
            ("/healthz", OperationsEndpoint::Live),
            ("/livez", OperationsEndpoint::Live),
            ("/readyz", OperationsEndpoint::Ready),
            ("/metrics", OperationsEndpoint::Metrics),
            ("/capacity", OperationsEndpoint::Capacity),
        ] {
            let request = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            assert_eq!(
                parse_operations_request(request.as_bytes()),
                Ok(Some(endpoint))
            );
        }
    }

    #[test]
    fn operational_http_parser_rejects_unsupported_requests_loudly() {
        assert_eq!(
            parse_operations_request(b"POST /readyz HTTP/1.1\r\n\r\n"),
            Err(HttpRequestError::Method)
        );
        assert_eq!(
            parse_operations_request(b"GET /unknown HTTP/1.1\r\n\r\n"),
            Err(HttpRequestError::Target)
        );
        assert_eq!(
            parse_operations_request(b"GET /readyz HTTP/2\r\n\r\n"),
            Err(HttpRequestError::Syntax)
        );
    }

    #[test]
    fn operational_listener_memory_is_charged_exactly() {
        let disabled = crate::config::Config::default_dev();
        let mut enabled = disabled.clone();
        enabled.operations_listen_addr = "127.0.0.1:0".to_string();
        enabled.operations_max_connections = 7;
        let expected = crate::io::reactor::Reactor::budget_bytes(8)
            + 7 * (core::mem::size_of::<OperationsSlot>()
                + core::mem::size_of::<u32>()
                + OPERATIONS_REQUEST_BYTES
                + OPERATIONS_RESPONSE_BYTES);
        assert_eq!(
            Server::budget_bytes(&enabled) - Server::budget_bytes(&disabled),
            expected
        );
    }

    #[test]
    fn query_workspace_leases_are_bounded_exclusive_and_fifo() {
        let bytes = QueryWorkspaceLeases::budget_bytes(2, 4);
        let mut budget = crate::mem::budget::Budget::new(bytes);
        let mut leases = QueryWorkspaceLeases::new(&mut budget, 2, 4).unwrap();
        assert_eq!(budget.remaining(), 0);

        crate::mem::guard::forbid_alloc(|| {
            let first = leases.acquire(0).unwrap();
            let second = leases.acquire(1).unwrap();
            assert_ne!(first, second);
            assert_eq!(leases.acquire(0), Some(first));
            assert_eq!(leases.acquire(2), None);
            assert_eq!(leases.acquire(2), None);
            assert_eq!(leases.acquire(3), None);
            assert_eq!(leases.used(), 2);
            assert_eq!(leases.waiting(), 2);

            assert_eq!(leases.release_workspace(0, first), Some((2, first)));
            assert_eq!(leases.acquire(2), Some(first));
            assert_eq!(leases.waiting(), 1);
            assert_eq!(leases.cancel(2), Some((3, first)));
            assert_eq!(leases.acquire(3), Some(first));
            assert_eq!(leases.waiting(), 0);
            assert_eq!(leases.release_workspace(1, second), None);
            assert_eq!(leases.release_workspace(3, first), None);
            assert_eq!(leases.used(), 0);
        });
    }

    #[test]
    fn query_workspace_lease_memory_is_charged_exactly() {
        let mut smaller = crate::config::Config::default_dev();
        smaller.max_connections = 8;
        smaller.query_workspace_slots = 1;
        let mut larger = smaller.clone();
        larger.query_workspace_slots = 5;
        assert_eq!(
            Server::budget_bytes(&larger) - Server::budget_bytes(&smaller),
            4 * (core::mem::size_of::<Option<usize>>()
                + core::mem::size_of::<Option<QueryDispatch>>()
                + core::mem::size_of::<Option<super::QueryDispatchCompletion>>())
        );
    }

    #[test]
    fn cacheless_object_storage_reserves_concurrent_block_reads() {
        let mut config = crate::config::Config::default_dev();
        config.object_store_on = true;
        config.object_store_get_slots = 7;
        config.block_cache_bytes = 0;
        config.disk_cache_bytes = 0;
        assert_eq!(Server::block_read_slots(&config), 7);

        config.block_cache_bytes = crate::store::MAX_PAYLOAD;
        assert_eq!(Server::block_read_slots(&config), 7);
        config.block_cache_bytes = 0;
        config.disk_cache_bytes = crate::store::BLOCK_SIZE;
        assert_eq!(Server::block_read_slots(&config), 7);
    }

    #[test]
    fn bounded_snapshot_owner_contention_retries_without_changing_readiness() {
        use crate::sql::CheckpointBeat;
        use std::time::{Duration, Instant};
        let now = Instant::now();
        for initially_ready in [true, false] {
            let mut schedule = super::CheckpointSchedule { retry_at: None };
            let mut ready = initially_ready;
            crate::mem::guard::forbid_alloc(|| {
                assert!(!CheckpointBeat::WaitingForOwner.failed());
                schedule.observe(CheckpointBeat::WaitingForOwner, now, &mut ready);
                assert_eq!(ready, initially_ready);
                assert!(!schedule.should_run(true, now));
                assert_eq!(
                    schedule.timeout(true, true, now),
                    Some(Duration::from_secs(1))
                );
                assert!(schedule.should_run(true, now + Duration::from_secs(1)));
                schedule.observe(CheckpointBeat::Advanced, now, &mut ready);
                assert_eq!(ready, initially_ready);
                assert!(schedule.due(now));
                schedule.observe(CheckpointBeat::Durable, now, &mut ready);
                assert!(ready);
            });
        }
    }
}
