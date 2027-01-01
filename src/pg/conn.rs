//! Per-connection protocol state machine. Owns fixed receive/send buffers
//! and the per-statement SQL arena; all of them are allocated once at
//! server startup and reused across connections.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::mem::FixedVec;
use crate::mem::arena::Arena;
use crate::mem::budget::{Budget, BudgetError};
use crate::mem::buffer::FixedBuf;
use crate::pg::auth::{AuthMode, ScramFlow, ScramServer, ScramStep};
use crate::sql::eval::SqlError;
use crate::sql::eval::sqlstate;
use crate::sql::guc::GucState;
use crate::sql::parser::Parser;
use crate::sql::prep::SqlPreparedPool;
use crate::sql::txn::TxnState;
use crate::sql::types::Datum;
use crate::sql::{Engine, ExecutionIdentity};
use crate::sql_err;
use crate::stack_format;
use crate::storage::SqlName;
use crate::util::StackStr;

use super::REPORTED_SERVER_VERSION;
use super::overflow::{OutputMark, ResultOverflow};
use super::respond::{ClientWriter, MAX_RESULT_COLS, OutputSink, Responder, ResultFmt};
use super::wire::{self, MsgIn, WireFull};

/// NotificationResponse frames held while a connection is inside a result.
/// Eight maximum-size frames; a listener that falls further behind is closed
/// rather than sent a truncated stream.
pub const HELD_NOTIFICATION_BYTES: usize = 8 * 8192;
/// Per-connection space for a failed COPY FROM's error context.
pub const COPY_ERROR_CONTEXT_BYTES: usize = crate::sql::error_context::CONTEXT_BYTES;

/// A responder whose output queues after the connection's overflow, so a
/// message never overtakes earlier queued output.
fn output<'a>(send: &'a mut FixedBuf, overflow: &'a mut ResultOverflow) -> Responder<'a> {
    Responder::new(send).with_output(OutputSink::new(overflow, None, ClientWriter::None))
}

/// Like [`output`], with the shared spool for forwarded rows.
fn spooled_output<'a>(
    send: &'a mut FixedBuf,
    overflow: &'a mut ResultOverflow,
    spool: std::sync::Arc<crate::mem::lease_pool::LeasePool>,
) -> Responder<'a> {
    Responder::new(send).with_output(OutputSink::new(overflow, Some(spool), ClientWriter::None))
}

/// PostgreSQL's unsigned 16-bit Parse/Bind parameter boundary.
pub const MAX_BIND_PARAMS: usize = crate::sql::prep::MAX_PREP_PARAMS;

/// Idle logical streams still need protocol traffic so a downstream can tell a
/// quiet publisher from a dead connection. PostgreSQL's `k` frame carries that
/// liveness signal; this fixed cadence is independent of client activity.
const REPLICATION_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

fn reject_role_login(mode: AuthMode, role: crate::sql::RoleLogin, verifier: LoginVerifier) -> bool {
    let missing_verifier = !matches!(mode, AuthMode::Trust) && !verifier.is_available();
    !role.can_login || !role.valid || missing_verifier
}

fn reject_replication_login(mode: ReplicationMode, role: crate::sql::RoleLogin) -> bool {
    mode != ReplicationMode::None && !role.superuser && !role.replication
}

fn md5_inner(password: &str, role: &str) -> Option<[u8; 32]> {
    crate::storage::Md5Verifier::derive(password, role).map(|verifier| verifier.hash)
}

fn md5_response(hash: &[u8; 32], salt: &[u8; 4]) -> [u8; 35] {
    let mut source = [0u8; 36];
    source[..32].copy_from_slice(hash);
    source[32..].copy_from_slice(salt);
    let mut response = *b"md500000000000000000000000000000000";
    let mut encoded = [0u8; 32];
    crate::sql::md5::hex(&crate::sql::md5::digest(&source), &mut encoded);
    response[3..].copy_from_slice(&encoded);
    response
}

fn fixed_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0u8, |difference, (left, right)| difference | (left ^ right))
            == 0
}

fn startup_option_word(
    characters: &mut core::iter::Peekable<core::str::Chars<'_>>,
) -> Result<Option<StackStr<256>>, SqlError> {
    while characters
        .peek()
        .is_some_and(|character| crate::sql::guc::search_path_space(*character))
    {
        characters.next();
    }
    if characters.peek().is_none() {
        return Ok(None);
    }
    let mut word = StackStr::<256>::new();
    while let Some(character) = characters.next() {
        let character = if character == '\\' {
            let Some(escaped) = characters.next() else {
                break;
            };
            escaped
        } else if crate::sql::guc::search_path_space(character) {
            break;
        } else {
            character
        };
        let _ = core::fmt::Write::write_char(&mut word, character);
        if word.is_truncated() {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "startup option word exceeds 256 bytes"
            ));
        }
    }
    Ok(Some(word))
}

/// Applies `-c name=value` startup options. `may_set` answers whether the
/// login role may set a superuser-only parameter.
fn apply_startup_options(
    guc: &GucState,
    options: &str,
    may_set: &dyn Fn(&str) -> bool,
) -> Result<(), SqlError> {
    let mut words = options.chars().peekable();
    while let Some(word) = startup_option_word(&mut words)? {
        let separate;
        let assignment = if word.as_str() == "-c" {
            separate = startup_option_word(&mut words)?.ok_or_else(|| {
                sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "-c in startup options requires a parameter assignment"
                )
            })?;
            separate.as_str()
        } else if let Some(assignment) = word.as_str().strip_prefix("-c") {
            assignment
        } else if let Some(assignment) = word.as_str().strip_prefix("--") {
            assignment
        } else {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "unsupported startup option \"{}\"",
                word.as_str()
            ));
        };
        let Some((name, value)) = assignment.split_once('=') else {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "startup option \"{}\" requires name=value",
                assignment
            ));
        };
        if name.is_empty() {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "startup configuration parameter name is empty"
            ));
        }
        set_startup_parameter(guc, name, value, may_set)?;
    }
    Ok(())
}

/// Sets one startup parameter, rejecting a superuser-only one the login role
/// may not set, as PostgreSQL does for both `options` and packet keys.
fn set_startup_parameter(
    guc: &GucState,
    name: &str,
    value: &str,
    may_set: &dyn Fn(&str) -> bool,
) -> Result<(), SqlError> {
    if (crate::sql::guc::requires_set_privilege(name)
        || crate::sql::guc::is_connection_start_parameter(name))
        && !may_set(name)
    {
        return Err(sql_err!(
            sqlstate::INSUFFICIENT_PRIVILEGE,
            "permission denied to set parameter \"{}\"",
            name
        ));
    }
    guc.set_startup_config(name, value)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PortalExecution {
    Fresh,
    Paging,
    /// An unpaged result resuming as a result stream; the Execute stays at
    /// the front of `recv` until it completes.
    Streaming,
    /// Not run yet: its result stream's sort or hash table did not fit
    /// before anything of it was queued, so it runs with output spooled.
    Respool,
    Complete,
}

struct Portal {
    active: bool,
    name: SqlName,
    statement: usize,
    plan: crate::sql::type_input_plans::Owner,
    /// Resolved parameter OIDs followed by one encoded, already checked row.
    params: FixedBuf,
    n_params: u16,
    /// Per-column result format requested by Bind.
    result_formats: ResultFmt,
    /// Buffered result messages for max_rows paging (Execute suspension).
    result: FixedBuf,
    execution: PortalExecution,
    completion: crate::util::StackStr<{ crate::pg::respond::COMMAND_TAG_MAX }>,
    returned_rows: bool,
    /// The plan Bind chose: a custom plan folds the parameter values in as
    /// constants, a generic plan's access paths know none of them.
    plan_choice: crate::sql::prep::PlanChoice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Waiting for a startup packet (or SSL/GSSENC probe).
    Startup,
    /// Cleartext password requested; waiting for PasswordMessage.
    AwaitPassword,
    /// MD5 password requested; waiting for PasswordMessage.
    AwaitMd5,
    /// SASL requested; waiting for SASLInitialResponse.
    AwaitSaslInit,
    /// SASL in flight; waiting for SASLResponse (client-final).
    AwaitSaslFinal,
    /// Authentication finished; login triggers need an exclusive step.
    AwaitLogin,
    /// Login triggers have run; their commit awaits object storage.
    AwaitLoginCommit,
    /// Normal message flow.
    Ready,
    /// Extended-protocol error recovery: discard until Sync.
    SkipToSync,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplicationMode {
    None,
    Physical,
    Logical,
}

#[derive(Clone, Copy)]
enum TerminationState {
    Open,
    Flushing { deadline: Instant },
    Draining { deadline: Instant },
}

/// The credential selected during startup. A configured password is solely
/// the initial `postgres` role's credential; every other login must carry its
/// own stored verifier. Keeping that choice as data prevents a missing role
/// password from becoming an accidental alternate authentication path.
#[derive(Clone, Copy, Debug)]
enum LoginVerifier {
    Rejected,
    Bootstrap,
    Role(crate::storage::RoleCredential),
}

impl LoginVerifier {
    const fn is_available(self) -> bool {
        !matches!(self, Self::Rejected)
    }
}

fn login_verifier_for(
    session_user: &str,
    role: crate::sql::RoleLogin,
    bootstrap_configured: bool,
) -> LoginVerifier {
    match role.password {
        Some(password) => LoginVerifier::Role(password),
        None if session_user == "postgres" && bootstrap_configured => LoginVerifier::Bootstrap,
        None => LoginVerifier::Rejected,
    }
}

/// A parsed cancellation target. PostgreSQL 3.0 uses a four-byte secret;
/// protocol 3.2 carries the complete key from BackendKeyData.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CancelRequest {
    pid: i32,
    key: [u8; 16],
    key_len: u8,
}

pub(crate) enum StartupRead {
    Dispatch,
    Waiting,
    Close(Option<CancelRequest>),
}

impl CancelRequest {
    pub(crate) fn matches(self, pid: i32, server_key: &[u8; 16]) -> bool {
        self.pid == pid
            && match self.key_len {
                4 => self.key[..4] == server_key[..4],
                16 => self.key == *server_key,
                _ => false,
            }
    }
}

fn parse_cancel_request(packet: &[u8]) -> Option<CancelRequest> {
    let key_len = packet.len().checked_sub(12)?;
    if !matches!(key_len, 4 | 16) {
        return None;
    }
    let mut key = [0; 16];
    key[..key_len].copy_from_slice(&packet[12..]);
    Some(CancelRequest {
        pid: i32::from_be_bytes(packet[8..12].try_into().ok()?),
        key,
        key_len: key_len as u8,
    })
}

/// One active logical CopyBoth stream. All durable state remains in the slot;
/// this holds only the connection-owned cursor and negotiated stream settings.
struct ReplicationStream {
    slot: SqlName,
    /// pgoutput defaults to text; binary tuples require explicit negotiation.
    options: PgoutputNegotiation,
    /// Durable slot confirmation, advanced only by a valid standby flush.
    cursor_lsn: u64,
    /// Connection-local send cursor. Reconnect starts again at `cursor_lsn`,
    /// while a live stream must not re-emit an already queued transaction.
    scan_lsn: u64,
    /// The send cursor advanced and may have another committed transaction.
    scan_more: bool,
    last_sent_lsn: u64,
    last_message_at: Instant,
    reply_requested: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StandbyStatusUpdate {
    flush_lsn: u64,
    reply_requested: bool,
}

/// Decodes the complete physical-replication status envelope shared by
/// logical CopyBoth streams. PostgreSQL treats its write, flush, and apply
/// positions as independent receiver observations; only flush advances the
/// durable slot frontier.
fn standby_status_update(payload: &[u8]) -> Option<StandbyStatusUpdate> {
    if payload.len() != 34 || payload[0] != b'r' {
        return None;
    }
    let _write_lsn = u64::from_be_bytes(payload[1..9].try_into().ok()?);
    let flush_lsn = u64::from_be_bytes(payload[9..17].try_into().ok()?);
    let _apply_lsn = u64::from_be_bytes(payload[17..25].try_into().ok()?);
    let _client_time = i64::from_be_bytes(payload[25..33].try_into().ok()?);
    let reply_requested = match payload[33] {
        0 => false,
        1 => true,
        _ => return None,
    };
    Some(StandbyStatusUpdate {
        flush_lsn,
        reply_requested,
    })
}

/// Validates PostgreSQL's hot-standby feedback envelope. pos3ql retention is
/// slot-LSN based and never prunes catalog tuples by a transaction-id horizon,
/// so valid xmin advice requires no state transition after this boundary.
fn hot_standby_feedback(payload: &[u8]) -> bool {
    if payload.len() != 25 || payload[0] != b'h' {
        return false;
    }
    let _client_time = i64::from_be_bytes(payload[1..9].try_into().unwrap());
    let _xmin = u32::from_be_bytes(payload[9..13].try_into().unwrap());
    let _xmin_epoch = u32::from_be_bytes(payload[13..17].try_into().unwrap());
    let _catalog_xmin = u32::from_be_bytes(payload[17..21].try_into().unwrap());
    let _catalog_xmin_epoch = u32::from_be_bytes(payload[21..25].try_into().unwrap());
    true
}

/// Server-wide authentication context, fixed at startup.
pub struct AuthContext {
    pub mode: AuthMode,
    pub password: String,
    pub scram: Option<ScramServer>,
}

/// What the server should do with the connection after an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    Continue,
    Close,
}

/// Work completed by a protocol input or parked-statement retry whose output
/// must remain buffered until the server-wide durability barrier completes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PendingResponse {
    after: After,
    publication_mark: Option<OutputMark>,
}

impl PendingResponse {
    const fn closed() -> Self {
        Self::unguarded(After::Close)
    }

    const fn unguarded(after: After) -> Self {
        Self {
            after,
            publication_mark: None,
        }
    }

    pub(crate) const fn closes(self) -> bool {
        matches!(self.after, After::Close)
    }
}

pub struct Conn {
    /// This connection's SQL thread-locals while no thread works for it
    /// (see `crate::sql::thread_carry`).
    thread_state: Option<crate::sql::thread_carry::ThreadState>,
    stream: Option<TcpStream>,
    pub recv: FixedBuf,
    pub send: FixedBuf,
    /// Complete output messages that did not fit `send`.
    overflow: ResultOverflow,
    /// Notifications received while a result was in progress.
    held_notifications: FixedBuf,
    /// Output after this mark waits for the reactor's publication barrier.
    publication_hold: Option<OutputMark>,
    /// A large result resuming row by row for the message at the front of `recv`.
    result_streams: crate::sql::cursor::ResultStreams,
    pub arena: Arena,
    pub txn: TxnState,
    pub sqlprep: SqlPreparedPool,
    pub cursors: crate::sql::cursor::CursorPool,
    pub guc: GucState,
    scram: ScramFlow,
    role_scram: Option<ScramServer>,
    login_verifier: LoginVerifier,
    auth_login: Option<crate::sql::RoleLogin>,
    authenticated_role: Option<crate::sql::RoleLogin>,
    auth_database: Option<crate::sql::DatabaseLogin>,
    authenticated_database: Option<u16>,
    database: StackStr<64>,
    auth_password: StackStr<256>,
    auth_md5_salt: [u8; 4],
    auth_reject: bool,
    replication: ReplicationMode,
    replication_stream: Option<ReplicationStream>,
    /// PostgreSQL flushes backend CopyDone before ending both the COPY and the
    /// START_REPLICATION command. libpq consumes the first CommandComplete in
    /// PQendcopy, then exposes the second one to the walreceiver.
    replication_completion_pending: bool,
    /// Parsed pgoutput publication names. Its startup-sized capacity matches
    /// the configured bound on publications in storage.
    replication_publications: FixedVec<SqlName>,
    /// A COPY FROM STDIN in flight: the connection is in copy-in mode, and
    /// frontend messages are CopyData/CopyDone/CopyFail until it ends.
    copy: Option<CopyInProgress>,
    /// A COPY FROM STDIN refused in copy-in mode: its data is discarded and
    /// the refusal answers CopyDone or CopyFail, as PostgreSQL's does.
    copy_refused: Option<RefusedCopy>,
    /// Staging for one COPY data row (rows split across CopyData messages).
    copy_buf: FixedBuf,
    /// The `CONTEXT` of the error that failed the current COPY FROM, kept
    /// until the error is reported at the end of the copy.
    copy_error_context: FixedBuf,
    /// Rows inserted by this connection's active COPY statement. Statement
    /// transition tables retain this state across interleaved reactor turns.
    copy_transition_scratch: crate::sql::exec::CopyTransitionRows,
    portals: Vec<Portal>,
    /// Unpublished portal whose decoded parameters survive a planning wait.
    pending_bind: Option<usize>,
    /// None means a new protocol command; Some(0) is an explicitly untimed one.
    command_deadline: Option<i64>,
    phase: Phase,
    /// Negotiated protocol minor version (major is always 3).
    minor: u16,
    id: i32,
    backend_start: i64,
    /// A simple-query message parked on a row lock remains at the front of
    /// `recv`; completed statements in that message are not replayed.
    parked: bool,
    parked_generation: u64,
    /// Each resource has its own wake condition; cache progress cannot retry
    /// an unrelated object download.
    parked_wait: crate::sql::StatementWait,
    /// What this connection's statements left on the engine handle when its
    /// last step ended (a protocol reset of a parked statement, say). The
    /// next step's handle takes it back, whichever worker runs it.
    pub(crate) engine_carry: crate::sql::HandleCarry,
    /// Absolute deadline for the current lock acquisition. `None` means
    /// `lock_timeout = 0`; the reactor uses this to wake an otherwise idle
    /// server and retry the retained frontend message as a timeout error.
    parked_deadline: Option<Instant>,
    resume_statement: usize,
    /// The statement of the Query at the front of `recv` that runs again
    /// spooled because its result stream's sort or hash table did not fit.
    respool_statement: Option<usize>,
    /// The live TLS session, once the handshake starts. All socket bytes for
    /// `recv`/`send` tunnel through it.
    tls: Option<crate::pg::tls::ServerSession>,
    /// A TLS session staged by the SSLRequest handler, promoted to `tls` once
    /// the plaintext `S` acknowledgement has left the socket.
    pending_tls: Option<crate::pg::tls::ServerSession>,
    cancel_request: Option<CancelRequest>,
    termination: TerminationState,
}

impl Conn {
    fn abandon_pending_bind(&mut self) {
        let Some(slot) = self.pending_bind.take() else {
            return;
        };
        let portal = &mut self.portals[slot];
        if matches!(
            portal.plan,
            crate::sql::type_input_plans::Owner::ProtocolPortal(_)
        ) || !self.sqlprep.statement(portal.statement).planner_ready
        {
            self.sqlprep.routine_inputs.retire(portal.plan);
        }
        portal.active = false;
        portal.plan = crate::sql::type_input_plans::Owner::Unlocated;
        portal.params.clear();
    }

    fn release_closed_statement_plans(&mut self) {
        self.sync_portal_statements();
        let portals = &self.portals;
        let pending_bind = self.pending_bind;
        self.sqlprep.retire_unreferenced_plans(|owner| {
            portals.iter().enumerate().any(|(slot, portal)| {
                (portal.active || pending_bind == Some(slot)) && portal.plan == owner
            })
        });
    }

    /// Tells the prepared-statement pool which statements bound portals run,
    /// so closing their names keeps their bytes until the portals go.
    fn sync_portal_statements(&mut self) {
        let portals = &self.portals;
        let pending_bind = self.pending_bind;
        self.sqlprep.set_portal_references(|statement| {
            portals.iter().enumerate().any(|(slot, portal)| {
                (portal.active || pending_bind == Some(slot)) && portal.statement == statement
            })
        });
    }

    fn clear_protocol_state(&mut self) {
        self.pending_bind = None;
        self.sqlprep.clear_request_type_inputs();
        self.sqlprep.routine_inputs.clear();
        self.sqlprep.reset();
        for portal in &mut self.portals {
            portal.active = false;
            portal.result.clear();
            portal.execution = PortalExecution::Fresh;
        }
    }

    fn apply_protocol_reset(&mut self, engine: &mut Engine) {
        match engine.take_protocol_reset() {
            crate::sql::ProtocolReset::None => {}
            crate::sql::ProtocolReset::Statements => self.release_closed_statement_plans(),
            crate::sql::ProtocolReset::All => self.clear_protocol_state(),
        }
    }

    /// Lets this connection's AFTER trigger queue overflow into the engine's
    /// shared spill file.
    pub(crate) fn attach_trigger_event_spill(
        &mut self,
        spill: crate::sql::trigger_events::SharedTriggerEventSpill,
    ) {
        self.txn.attach_trigger_event_spill(spill);
    }

    pub fn new(config: &Config, budget: &mut Budget) -> Result<Self, BudgetError> {
        let empty = SqlName::parse("").expect("empty name fits");
        let mut portals = Vec::with_capacity(config.max_portals);
        for _ in 0..config.max_portals {
            portals.push(Portal {
                active: false,
                name: empty,
                statement: 0,
                plan: crate::sql::type_input_plans::Owner::Unlocated,
                params: FixedBuf::new(budget, "portal_params", config.portal_bytes)?,
                n_params: 0,
                result_formats: ResultFmt::ALL_TEXT,
                result: FixedBuf::new(budget, "portal_result", config.portal_result_bytes)?,
                execution: PortalExecution::Fresh,
                completion: crate::util::StackStr::new(),
                returned_rows: false,
                plan_choice: crate::sql::prep::PlanChoice::Generic,
            });
        }
        Ok(Self {
            thread_state: Some(crate::sql::thread_carry::ThreadState::new(budget)?),
            stream: None,
            recv: FixedBuf::new(budget, "conn_recv", config.conn_recv_buffer_bytes)?,
            send: FixedBuf::new(budget, "conn_send", config.conn_send_buffer_bytes)?,
            overflow: ResultOverflow::new(budget, config.conn_send_buffer_bytes)?,
            held_notifications: FixedBuf::new(
                budget,
                "conn_held_notifications",
                HELD_NOTIFICATION_BYTES,
            )?,
            publication_hold: None,
            result_streams: crate::sql::cursor::ResultStreams::new(config, budget)?,
            arena: Arena::new(budget, "conn_sql_arena", config.sql_arena_bytes)?,
            txn: TxnState::new_with_config(budget, config)?,
            sqlprep: SqlPreparedPool::new(config, budget)?,
            cursors: crate::sql::cursor::CursorPool::new(config, budget)?,
            guc: GucState::new_with_capacities(
                budget,
                config.max_sequences,
                config.max_savepoints_per_transaction,
                config.transaction_mode,
            )?,
            scram: ScramFlow::new(),
            role_scram: None,
            login_verifier: LoginVerifier::Rejected,
            auth_login: None,
            authenticated_role: None,
            auth_database: None,
            authenticated_database: None,
            database: StackStr::new(),
            auth_password: StackStr::new(),
            auth_md5_salt: [0; 4],
            auth_reject: false,
            replication: ReplicationMode::None,
            replication_stream: None,
            replication_completion_pending: false,
            replication_publications: FixedVec::new(
                budget,
                "replication_publications",
                config.max_tables,
            )?,
            copy: None,
            copy_refused: None,
            copy_buf: FixedBuf::new(budget, "copy_line", config.copy_line_bytes)?,
            copy_error_context: FixedBuf::new(
                budget,
                "copy_error_context",
                COPY_ERROR_CONTEXT_BYTES,
            )?,
            copy_transition_scratch: crate::sql::exec::CopyTransitionRows::new(
                budget,
                config.txn_rows,
                config.copy_transition_bytes,
                config.foreign_send_bytes,
            )?,
            portals,
            pending_bind: None,
            command_deadline: None,
            phase: Phase::Startup,
            minor: 0,
            id: 0,
            backend_start: 0,
            parked: false,
            parked_generation: 0,
            parked_wait: crate::sql::StatementWait::Lock,
            engine_carry: crate::sql::HandleCarry::default(),
            parked_deadline: None,
            resume_statement: 0,
            respool_statement: None,
            tls: None,
            pending_tls: None,
            cancel_request: None,
            termination: TerminationState::Open,
        })
    }

    /// Installs this connection's SQL thread-locals on the calling thread,
    /// which now works for it until [`Self::leave_thread`].
    pub(crate) fn enter_thread(&mut self) {
        self.thread_state
            .take()
            .expect("another thread is working for this connection")
            .enter();
    }

    /// Moves this connection's SQL thread-locals off the calling thread.
    pub(crate) fn leave_thread(&mut self) {
        assert!(
            self.thread_state.is_none(),
            "no thread entered this connection"
        );
        self.thread_state = Some(crate::sql::thread_carry::ThreadState::leave());
    }

    /// Binds this slot to a fresh socket, resetting all protocol state.
    /// Like PostgreSQL, the connection disables Nagle's algorithm so small
    /// responses do not wait for the client's delayed acknowledgement.
    pub fn open(&mut self, stream: TcpStream, id: i32) -> std::io::Result<()> {
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        self.thread_state
            .as_mut()
            .expect("a thread is working for a closed connection")
            .reset();

        self.stream = Some(stream);
        self.recv.clear();
        self.send.clear();
        self.overflow.reset();
        self.held_notifications.clear();
        self.publication_hold = None;
        self.result_streams.release_all(&mut self.cursors);
        self.arena.reset();
        self.txn.clear();
        self.sqlprep.clear();
        // Routine instances are the backend's function cache: a new client
        // compiles each function again under its own settings.
        self.sqlprep.routine_inputs.clear();
        self.cursors.clear();
        self.sqlprep.reset();
        for p in &mut self.portals {
            p.active = false;
        }
        // A recycled slot must carry no session state from its previous client:
        // reset the GUCs (else a `SET` leaks across connections — SHOW/SET/
        // current_setting all read a stale value), the auth flow, and any COPY
        // left in flight by an abrupt disconnect.
        self.guc.reset_session_state();
        self.scram = ScramFlow::new();
        self.role_scram = None;
        self.login_verifier = LoginVerifier::Rejected;
        self.auth_login = None;
        self.authenticated_role = None;
        self.auth_database = None;
        self.authenticated_database = None;
        self.database = StackStr::new();
        self.auth_password = StackStr::new();
        self.auth_reject = false;
        self.replication = ReplicationMode::None;
        self.replication_stream = None;
        self.replication_completion_pending = false;
        self.replication_publications.clear();
        self.copy = None;
        self.copy_refused = None;
        self.copy_buf.clear();
        self.copy_transition_scratch.clear();
        self.phase = Phase::Startup;
        self.minor = 0;
        self.id = id;
        self.backend_start = crate::sql::datetime::now_micros();
        self.parked = false;
        self.parked_generation = 0;
        self.parked_wait = crate::sql::StatementWait::Lock;
        self.parked_deadline = None;
        self.command_deadline = None;
        self.engine_carry = crate::sql::HandleCarry::default();
        self.resume_statement = 0;
        self.respool_statement = None;
        self.tls = None;
        self.pending_tls = None;
        self.cancel_request = None;
        self.termination = TerminationState::Open;
        Ok(())
    }

    pub fn close(&mut self) -> Option<TcpStream> {
        // Return any spool lease and stream readers immediately.
        self.overflow.clear();
        self.result_streams.release_all(&mut self.cursors);
        self.held_notifications.clear();
        self.publication_hold = None;
        self.copy = None;
        self.copy_refused = None;
        self.copy_buf.clear();
        self.copy_transition_scratch.clear();
        // Drop the TLS session (inside its scope, so the pool is credited)
        // before the socket goes.
        self.tls = None;
        self.pending_tls = None;
        self.stream.take()
    }

    pub fn is_open(&self) -> bool {
        self.stream.is_some()
    }

    pub fn stream(&self) -> &TcpStream {
        self.stream.as_ref().expect("connection is open")
    }

    pub fn wants_write(&self) -> bool {
        self.flushable_bytes() != 0
            || self.replication_completion_pending
            || self.tls.as_ref().is_some_and(|t| t.wants_write())
    }

    /// Queued output not held behind the publication barrier.
    fn flushable_bytes(&self) -> usize {
        let queued = self.send.len() + self.overflow.len();
        match self.publication_hold {
            // Once early writes passed the mark, everything still queued
            // follows it and waits for publication.
            Some(mark) => mark
                .excess(queued, self.overflow.written())
                .map_or(0, |excess| queued - excess),
            None => queued,
        }
    }

    pub(crate) fn output_mark(&self) -> OutputMark {
        OutputMark::new(
            self.send.len() + self.overflow.len(),
            self.overflow.written(),
        )
    }

    /// Discards unsent output after `mark`; false if some of it already left.
    fn truncate_output(&mut self, mark: OutputMark) -> bool {
        truncate_connection_output(&mut self.send, &mut self.overflow, mark)
    }

    /// Output queued behind this connection's send buffer, for tests.
    #[cfg(test)]
    pub(crate) fn overflow_bytes(&self) -> usize {
        self.overflow.len()
    }

    #[cfg(test)]
    pub(crate) fn parked_wait(&self) -> Option<crate::sql::StatementWait> {
        self.parked.then_some(self.parked_wait)
    }

    /// Moves the running result stream's statement_timeout deadline into the
    /// past, both where its parked wait reads it and where the resumed stream
    /// restores it, so tests expire it without racing the host clock.
    /// Returns the deadline it replaced.
    #[cfg(test)]
    pub(crate) fn expire_result_stream_deadline(&mut self) -> i64 {
        let state = self
            .result_streams
            .active_mut()
            .and_then(|stream| stream.state.as_mut())
            .expect("a running result stream");
        let armed = core::mem::replace(&mut state.deadline, 1);
        assert_eq!(self.txn.expire_suspended_statement_deadline(), armed);
        armed
    }

    /// Skips startup for engine tests that drive a connection directly.
    #[cfg(test)]
    pub(crate) fn enter_ready_for_tests(&mut self, engine: &Engine) {
        self.auth_database = engine.database_login("postgres");
        self.phase = Phase::Ready;
    }

    #[cfg(test)]
    pub(crate) fn result_stream_active(&self) -> bool {
        self.result_streams.is_active()
    }

    pub(crate) fn owns_pending_object_reads(&self) -> bool {
        self.parked
            && self.parked_wait == crate::sql::StatementWait::ObjectIo
            && self.txn.staged_commit().is_none()
    }

    pub(crate) fn wants_read(&self) -> bool {
        matches!(self.termination, TerminationState::Draining { .. })
            || (!self.parked && matches!(self.termination, TerminationState::Open))
    }

    /// The connection's id (the backend PID reported in BackendKeyData and in
    /// NotificationResponse).
    pub fn id(&self) -> i32 {
        self.id
    }

    pub(crate) fn execution_identity(&self) -> ExecutionIdentity {
        ExecutionIdentity::new(
            self.id,
            self.auth_database
                .map_or(crate::storage::DatabaseOid::POSTGRES, |database| {
                    database.oid
                }),
        )
    }

    pub(crate) fn authenticated_role(&self) -> Option<crate::sql::RoleLogin> {
        self.authenticated_role
    }

    pub(crate) fn authenticated_database(&self) -> Option<u16> {
        self.authenticated_database
    }

    pub(crate) fn authenticated_database_oid(&self) -> Option<crate::storage::DatabaseOid> {
        self.auth_database.map(|database| database.oid)
    }

    pub(crate) fn is_terminating(&self) -> bool {
        !matches!(self.termination, TerminationState::Open)
    }

    fn start_termination(&mut self) {
        if matches!(self.termination, TerminationState::Open) {
            self.termination = TerminationState::Flushing {
                deadline: Instant::now() + Duration::from_secs(5),
            };
        }
    }

    pub(crate) fn termination_remaining(&self) -> Option<Duration> {
        let deadline = match self.termination {
            TerminationState::Open => return None,
            TerminationState::Flushing { deadline } | TerminationState::Draining { deadline } => {
                deadline
            }
        };
        Some(deadline.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn termination_expired(&self) -> bool {
        self.termination_remaining() == Some(Duration::ZERO)
    }

    pub(crate) fn terminate_by_administrator(&mut self) -> bool {
        self.recv.clear();
        self.send.clear();
        self.overflow.clear();
        self.held_notifications.clear();
        self.publication_hold = None;
        self.result_streams.release_all(&mut self.cursors);
        self.finish_lock_wait();
        self.replication_completion_pending = false;
        self.start_termination();
        output(&mut self.send, &mut self.overflow)
            .fatal(
                sqlstate::ADMIN_SHUTDOWN,
                "terminating connection due to administrator command",
            )
            .is_ok()
    }

    pub(crate) fn take_cancel_request(&mut self) -> Option<CancelRequest> {
        self.cancel_request.take()
    }

    /// Reads the plain startup header on the reactor. A CancelRequest needs
    /// no workspace or gate and can interrupt an exclusive SQL step. Ordinary
    /// startup, including TLS negotiation, stays on the worker.
    pub(crate) fn read_plain_startup(&mut self) -> StartupRead {
        if self.phase != Phase::Startup || self.tls.is_some() || self.pending_tls.is_some() {
            return StartupRead::Dispatch;
        }
        loop {
            let header = self.recv.readable();
            let target = if header.len() < 8 {
                8
            } else {
                let length = i32::from_be_bytes(header[..4].try_into().unwrap());
                let code = i32::from_be_bytes(header[4..8].try_into().unwrap());
                if code != wire::REQUEST_CANCEL {
                    return StartupRead::Dispatch;
                }
                if !matches!(length, 16 | 28) || length as usize > self.recv.capacity() {
                    return StartupRead::Close(None);
                }
                if header.len() >= length as usize {
                    return StartupRead::Close(parse_cancel_request(&header[..length as usize]));
                }
                length as usize
            };
            let remaining = target - header.len();
            let write = self.recv.writable();
            let available = remaining.min(write.len());
            match self
                .stream
                .as_mut()
                .expect("open startup socket")
                .read(&mut write[..available])
            {
                Ok(0) => return StartupRead::Close(None),
                Ok(bytes) => self.recv.advance(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    return StartupRead::Waiting;
                }
                Err(_) => return StartupRead::Close(None),
            }
        }
    }

    pub(crate) fn cancel_parked(&mut self, engine: &mut Engine) -> bool {
        // A connection waiting only for its client to read finished output
        // has no running statement; PostgreSQL ignores such a cancel. A
        // result stream waiting for its client is a running statement.
        if !self.parked
            || (self.parked_wait == crate::sql::StatementWait::ClientOutput
                && !self.result_streams.is_active())
        {
            return false;
        }
        self.abort_parked(
            engine,
            sqlstate::QUERY_CANCELED,
            "canceling statement due to user request",
        )
    }

    /// Ends the parked statement with `message`, consuming only its frontend
    /// message (and, for the extended protocol, input through Sync).
    fn abort_parked(
        &mut self,
        engine: &mut Engine,
        code: impl crate::pg::respond::ClientSqlState,
        message: &str,
    ) -> bool {
        if self.txn.staged_commit().is_some() {
            self.txn.defer_concurrent_index_cancel();
            return false;
        }
        if let Some(crate::sql::cursor::StreamProtocol::Extended { portal }) =
            self.result_streams.protocol()
        {
            // The interrupted portal cannot be resumed.
            self.portals[portal].active = false;
            self.portals[portal].execution = PortalExecution::Fresh;
        }
        // A suspended portal is not the parked statement; it stays.
        self.result_streams.release_active(&mut self.cursors);
        // The next Query starts at its first statement.
        self.resume_statement = 0;
        self.respool_statement = None;
        self.sqlprep.end_request_notices();
        let extended = match (&self.copy, &self.copy_refused) {
            (Some(copy), _) => copy.extended,
            (None, Some(refused)) => refused.extended,
            (None, None) => !matches!(
                self.recv.readable().first().copied(),
                Some(wire::FMSG_QUERY | wire::FMSG_FUNCTION_CALL)
            ),
        };
        let parked_sync = self.recv.readable().first() == Some(&wire::FMSG_SYNC);
        // The parked Query/Execute remains at the front of `recv`. Consume
        // only that message: an extended client commonly pipelines Sync
        // behind Execute, and dropping it would leave the client waiting for
        // ReadyForQuery forever after the cancellation ErrorResponse.
        let message_bytes = self
            .recv
            .readable()
            .get(1..5)
            .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
            .and_then(|bytes| usize::try_from(i32::from_be_bytes(bytes)).ok())
            .and_then(|length| length.checked_add(1))
            .filter(|length| *length <= self.recv.len())
            .unwrap_or(self.recv.len());
        self.recv.consume(message_bytes);
        self.command_deadline = None;
        self.abandon_pending_bind();
        self.finish_lock_wait();
        self.sqlprep.clear_request_type_inputs();
        crate::sql::sequence::finish_statement(self.guc.seq_session());
        self.txn.release_retained_write();
        engine.cancel_backend_wait(self.id);
        if self.copy.take().is_some() || self.copy_refused.take().is_some() {
            engine.copy_abort(&mut self.txn, &self.guc);
            self.copy_transition_scratch.clear();
        } else if self.txn.cancellable_commit_pending() {
            engine.rollback_txn(&mut self.txn, &self.guc);
        } else if self.txn.is_explicit() {
            self.txn.failed = true;
        } else {
            engine.rollback_txn(&mut self.txn, &self.guc);
        }
        if !self.txn.is_active() {
            self.cursors.on_rollback();
        }
        self.sqlprep
            .routine_inputs
            .retire_invalid_cursors(|generation| self.cursors.contains_plan_owner(generation));
        engine.finish_backend_statement(&self.txn, self.id);
        let mut synchronized = extended && parked_sync;
        while extended && !synchronized && self.recv.len() >= 5 {
            let bytes = self.recv.readable();
            let Some(length) = bytes
                .get(1..5)
                .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
                .map(i32::from_be_bytes)
                .and_then(|length| usize::try_from(length).ok())
                .and_then(|length| length.checked_add(1))
                .filter(|length| *length <= bytes.len())
            else {
                break;
            };
            let sync = bytes[0] == wire::FMSG_SYNC;
            self.recv.consume(length);
            if sync {
                synchronized = true;
                break;
            }
        }
        if extended && !synchronized {
            self.phase = Phase::SkipToSync;
        } else if synchronized {
            self.phase = Phase::Ready;
        }
        let status = self.txn.status_byte();
        let mut responder = output(&mut self.send, &mut self.overflow);
        let sent = responder.error(code, message);
        let sent = if extended && !synchronized {
            sent
        } else {
            sent.and_then(|()| responder.ready_for_query(status))
        };
        sent.is_ok()
    }

    /// Appends an asynchronous NotificationResponse ('A': int32 PID, channel,
    /// payload) to the send buffer. Returns false if it did not fit, leaving
    /// the buffer's queued messages intact; the caller then closes the
    /// connection rather than emit a truncated message.
    pub fn queue_notification(&mut self, pid: i32, channel: &str, payload: &str) -> bool {
        // PostgreSQL never interleaves a notification into a result. While
        // a statement is parked, queued output is draining, or a response
        // waits for publication, the frame is held until that output ends.
        if !self.inside_result()
            && self.held_notifications.is_empty()
            && Self::append_notification_frame(&mut self.send, pid, channel, payload)
        {
            return true;
        }
        Self::append_notification_frame(&mut self.held_notifications, pid, channel, payload)
    }

    pub(crate) fn append_notification_frame(
        buffer: &mut FixedBuf,
        pid: i32,
        channel: &str,
        payload: &str,
    ) -> bool {
        let _ = buffer.writable();
        let mark = buffer.mark();
        let mut message = wire::MsgOut::begin(buffer, wire::MSG_NOTIFICATION_RESPONSE);
        message.i32(pid);
        message.cstr(channel);
        message.cstr(payload);
        if message.finish().is_ok() {
            true
        } else {
            buffer.truncate_to(mark);
            false
        }
    }

    pub(crate) fn queue_notification_frame(&mut self, frame: &[u8]) -> bool {
        if !self.inside_result() && self.held_notifications.is_empty() && self.send.append(frame) {
            return true;
        }
        self.held_notifications.append(frame)
    }

    pub(crate) fn first_notification_frame(bytes: &[u8]) -> &[u8] {
        let length = 1 + i32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
        &bytes[..length]
    }

    fn inside_result(&self) -> bool {
        self.parked || !self.overflow.is_empty() || self.publication_hold.is_some()
    }

    /// Moves held notifications behind completed output once no result is
    /// in progress.
    fn release_held_notifications(&mut self) {
        while !self.inside_result() && !self.held_notifications.is_empty() {
            let frame = Self::first_notification_frame(self.held_notifications.readable());
            if !self.send.append(frame) {
                break;
            }
            self.held_notifications.consume(frame.len());
        }
    }

    fn transport_output_empty(&self) -> bool {
        self.send.is_empty()
            && self.overflow.is_empty()
            && self.tls.as_ref().is_none_or(|tls| !tls.wants_write())
    }

    /// Once the peer has sent EOF, consume its sole Terminate frame if present.
    /// The reactor can then close the connection without dispatching SQL.
    pub(crate) fn consume_peer_close(&self) -> bool {
        if self.tls.is_some() || !self.recv.is_empty() {
            return false;
        }
        let mut stream = self.stream();
        let mut bytes = [0; 6];
        match stream.peek(&mut bytes) {
            Ok(0) => true,
            Ok(5) if bytes[..5] == *b"X\0\0\0\x04" => {
                // Closing with the Terminate frame unread can reset the peer.
                stream.read_exact(&mut bytes[..5]).is_ok()
            }
            _ => false,
        }
    }

    /// Half-closes only after the complete FatalResponse is on the socket.
    /// The peer's remaining input is then drained before descriptor close, so
    /// a raced frontend message cannot turn the graceful FIN into a reset that
    /// discards the PostgreSQL error.
    fn finish_termination_output(&mut self) -> Option<After> {
        match self.termination {
            TerminationState::Open => None,
            TerminationState::Flushing { deadline } if self.transport_output_empty() => {
                if self
                    .stream
                    .as_ref()
                    .expect("open terminating connection")
                    .shutdown(Shutdown::Write)
                    .is_err()
                {
                    return Some(After::Close);
                }
                self.termination = TerminationState::Draining { deadline };
                Some(After::Continue)
            }
            TerminationState::Flushing { .. } | TerminationState::Draining { .. } => {
                Some(After::Continue)
            }
        }
    }

    fn drain_termination_input(&mut self) -> After {
        if !matches!(self.termination, TerminationState::Draining { .. }) {
            return After::Continue;
        }
        let mut discard = [0u8; 4096];
        match self
            .stream
            .as_mut()
            .expect("open terminating connection")
            .read(&mut discard)
        {
            Ok(0) => After::Close,
            Ok(_) => After::Continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                After::Continue
            }
            Err(_) => After::Close,
        }
    }

    pub(crate) fn on_readable(
        &mut self,
        engine: &mut Engine,
        cancel_key: &[u8],
        auth: &AuthContext,
        tls_config: Option<&std::sync::Arc<rustls::ServerConfig>>,
    ) -> PendingResponse {
        if self.stream.is_none() {
            return PendingResponse::closed();
        }
        if self.is_terminating() {
            return PendingResponse::unguarded(self.drain_termination_input());
        }
        if self.parked {
            return PendingResponse::unguarded(After::Continue);
        }
        let space = self.recv.writable();
        if space.is_empty() {
            // Inbound message larger than the receive buffer: a protocol
            // limit, reported before closing.
            let mut responder = output(&mut self.send, &mut self.overflow);
            let _ = responder.error(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "message exceeds the connection receive buffer",
            );
            return PendingResponse::unguarded(After::Close);
        }
        // Decrypted plaintext when a TLS session is live; raw bytes otherwise.
        let read_result = if let Some(tls) = self.tls.as_mut() {
            tls.read(self.stream.as_mut().unwrap(), space)
        } else {
            self.stream.as_mut().unwrap().read(space)
        };
        match read_result {
            Ok(0) => return PendingResponse::closed(),
            Ok(n) => self.recv.advance(n),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return PendingResponse::closed(),
        }
        let output_mark = self.output_mark();
        self.publication_hold = Some(output_mark);
        PendingResponse {
            after: self.process(engine, cancel_key, auth, tls_config),
            publication_mark: Some(output_mark),
        }
    }

    /// Releases one buffered response after the reactor's shared publication
    /// barrier. Every path that can execute SQL, including parked retries,
    /// finishes here before any success bytes reach the socket.
    pub(crate) fn finish_response(
        &mut self,
        mut pending: PendingResponse,
        publication_error: Option<&SqlError>,
    ) -> After {
        self.publication_hold = None;
        if pending.after != After::Close
            && let (Some(output_mark), Some(error)) = (pending.publication_mark, publication_error)
        {
            // No success response may cross the object-store durability
            // boundary.  The journal remains available for a later retry,
            // but this client receives an explicit unknown-outcome error.
            if !self.truncate_output(output_mark) {
                // Part of this response already reached the client.
                return After::Close;
            }
            let staged = self.txn.staged_commit().is_some();
            if staged {
                self.recv.clear();
                self.finish_lock_wait();
                self.replication_completion_pending = false;
                self.start_termination();
                pending.after = After::Continue;
            }
            let status = self.txn.status_byte();
            let mut responder = output(&mut self.send, &mut self.overflow);
            let sent = if staged {
                responder.fatal(
                    "08007",
                    "commit outcome is unknown; reconnect before checking it",
                )
            } else {
                responder
                    .error(error.sqlstate, error.message.as_str())
                    .and_then(|()| responder.ready_for_query(status))
            };
            if sent.is_err() {
                pending.after = After::Close;
            }
        }
        self.release_held_notifications();
        let flushed = self.flush();
        self.activate_pending_tls();
        if flushed.is_ok()
            && let Some(after) = self.finish_termination_output()
        {
            return after;
        }
        match flushed {
            Ok(()) => pending.after,
            Err(()) => After::Close,
        }
    }

    pub fn on_writable(&mut self) -> After {
        let mut flushed = self.flush();
        if flushed.is_ok() && self.transport_output_empty() && !self.held_notifications.is_empty() {
            self.release_held_notifications();
            flushed = self.flush();
        }
        self.activate_pending_tls();
        if flushed.is_ok()
            && let Some(after) = self.finish_termination_output()
        {
            return after;
        }
        if flushed.is_ok() && self.transport_output_empty() && self.replication_completion_pending {
            self.replication_completion_pending = false;
            self.enter_thread();
            let mut responder = output(&mut self.send, &mut self.overflow);
            let completed = responder
                .command_complete("COPY 0")
                .and_then(|()| responder.command_complete("START_REPLICATION"))
                .and_then(|()| responder.ready_for_query(self.txn.status_byte()));
            self.leave_thread();
            if completed.is_err() {
                return After::Close;
            }
            // Leave the completion queued for the next writable edge. This
            // preserves PostgreSQL's flush boundary after backend CopyDone.
            return After::Continue;
        }
        // A TLS session mid-handshake may still owe the peer bytes after the
        // socket accepted what it could; keep the connection alive.
        match flushed {
            Ok(()) => After::Continue,
            Err(()) => After::Close,
        }
    }

    /// Promotes a TLS session staged by the SSLRequest handler once the
    /// plaintext `S` acknowledgement has fully left the send buffer, so the
    /// next socket bytes (the ClientHello) are read through the session.
    fn activate_pending_tls(&mut self) {
        if self.pending_tls.is_some() && self.send.is_empty() {
            self.tls = self.pending_tls.take();
        }
    }

    fn process(
        &mut self,
        engine: &mut Engine,
        cancel_key: &[u8],
        auth: &AuthContext,
        tls_config: Option<&std::sync::Arc<rustls::ServerConfig>>,
    ) -> After {
        if let Some(copy) = &mut self.copy {
            copy.rows_this_turn = 0;
        }
        loop {
            if matches!(self.phase, Phase::Ready | Phase::SkipToSync)
                && self
                    .auth_database
                    .is_none_or(|database| engine.select_database(database.oid).is_err())
            {
                return After::Close;
            }
            if !self.overflow.is_empty() {
                // The client must read queued output before the connection
                // processes its next message.
                self.park(crate::sql::StatementWait::ClientOutput, 0);
                return After::Continue;
            }
            let after = match self.phase {
                Phase::Startup => self.process_startup(engine, cancel_key, auth, tls_config),
                Phase::AwaitPassword
                | Phase::AwaitMd5
                | Phase::AwaitSaslInit
                | Phase::AwaitSaslFinal => self.process_auth(engine, cancel_key, auth),
                Phase::AwaitLogin | Phase::AwaitLoginCommit => {
                    self.finish_startup(engine, cancel_key)
                }
                Phase::Ready | Phase::SkipToSync => self.process_message(engine),
            };
            match after {
                Step::NeedMoreData => return After::Continue,
                Step::Parked => return After::Continue,
                Step::Continue if self.is_terminating() || self.replication_completion_pending => {
                    return After::Continue;
                }
                Step::Continue => {}
                Step::Close => return After::Close,
            }
        }
    }

    pub(crate) fn parked_retry_ready(&self, engine: &Engine, retry_waiters: bool) -> bool {
        if !self.parked {
            return false;
        }
        self.statement_wait_remaining()
            .is_some_and(|remaining| remaining.is_zero())
            || match self.parked_wait {
                crate::sql::StatementWait::Lock => {
                    engine.lock_wait_ready(self.id) || self.lock_timeout_expired()
                }
                // Progress on another session's read does not finish this
                // one's: rerunning it would only count as a restart.
                crate::sql::StatementWait::ObjectIo => {
                    // Standby feedback can publish the journal on a worker
                    // before the reactor samples its position.
                    self.txn
                        .staged_commit()
                        .is_some_and(|staged| staged.lsn <= engine.durable_lsn())
                        || (retry_waiters
                            && !engine
                                .connection_awaits_read(self.execution_identity().read_owner()))
                }
                crate::sql::StatementWait::CacheCapacity => {
                    self.parked_generation != engine.cache_capacity_generation()
                }
                crate::sql::StatementWait::ClientOutput => self.transport_output_empty(),
                crate::sql::StatementWait::Timer => self
                    .sleep_remaining()
                    .is_none_or(|remaining| remaining.is_zero()),
                crate::sql::StatementWait::ReplicationSlot => {
                    self.parked_generation != engine.replication_slot_releases()
                }
                crate::sql::StatementWait::CommitSlot => {
                    self.parked_generation != engine.commit_slot_releases()
                }
                crate::sql::StatementWait::ExclusiveStep
                | crate::sql::StatementWait::WorkerTurn => true,
            }
    }

    pub(crate) fn retry_parked(
        &mut self,
        engine: &mut Engine,
        cancel_key: &[u8],
        retry_waiters: bool,
    ) -> Option<PendingResponse> {
        if !self.parked_retry_ready(engine, retry_waiters) {
            return None;
        }
        // The worker may have served another database while this statement
        // was parked; resume it in its own database, as `process` does.
        if matches!(self.phase, Phase::Ready | Phase::SkipToSync)
            && self
                .auth_database
                .is_none_or(|database| engine.select_database(database.oid).is_err())
        {
            self.parked = false;
            return Some(PendingResponse::closed());
        }
        self.parked = false;
        if let Some(copy) = &mut self.copy {
            copy.rows_this_turn = 0;
        }
        let output_mark = self.output_mark();
        self.publication_hold = Some(output_mark);
        let mut resuming = true;
        let after = loop {
            // The parked message resumes even while earlier output is queued;
            // only a following message waits for the client.
            if !resuming && !self.overflow.is_empty() {
                self.park(crate::sql::StatementWait::ClientOutput, 0);
                break After::Continue;
            }
            resuming = false;
            let step = match self.phase {
                Phase::AwaitLogin | Phase::AwaitLoginCommit => {
                    self.finish_startup(engine, cancel_key)
                }
                _ => self.process_message(engine),
            };
            match step {
                Step::Close => break After::Close,
                Step::NeedMoreData | Step::Parked => break After::Continue,
                Step::Continue if self.is_terminating() || self.replication_completion_pending => {
                    break After::Continue;
                }
                Step::Continue => {}
            }
        };
        Some(PendingResponse {
            after,
            publication_mark: Some(output_mark),
        })
    }

    /// Whether this connection's next step must run alone. Ordinary startup
    /// can share the gate until it encounters a login trigger.
    pub(crate) fn needs_exclusive_step(&self) -> bool {
        matches!(self.phase, Phase::AwaitLogin | Phase::AwaitLoginCommit)
            || self.replication != ReplicationMode::None
            || self.replication_stream.is_some()
            || self.replication_completion_pending
            || self.copy_refused.is_some()
            || self.is_terminating()
            || self
                .txn
                .next_step_needs_exclusive(self.parked.then_some(self.parked_wait))
    }

    /// Records, after an exclusive step, that its transaction may now hold
    /// effects.
    pub(crate) fn note_exclusive_step(&mut self) {
        self.txn.note_exclusive_step();
    }

    /// Whether a statement of this connection waits to be retried.
    pub(crate) const fn is_parked(&self) -> bool {
        self.parked
    }

    pub(crate) fn parked_wait_remaining(&self) -> Option<Duration> {
        if !self.parked {
            return None;
        }
        let lock = if self.parked_wait == crate::sql::StatementWait::Lock {
            self.parked_deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
        } else {
            None
        };
        let sleep = if self.parked_wait == crate::sql::StatementWait::Timer {
            self.sleep_remaining()
        } else {
            None
        };
        // A statement waiting for its client is ready as soon as all queued
        // output has left, even when the last flush happened after this
        // turn's retries: no further socket event will report it.
        let client = (self.parked_wait == crate::sql::StatementWait::ClientOutput
            && self.transport_output_empty())
        .then_some(Duration::ZERO);
        // These dispatches are ready without a new socket or storage event.
        let next_turn = matches!(
            self.parked_wait,
            crate::sql::StatementWait::ExclusiveStep | crate::sql::StatementWait::WorkerTurn
        )
        .then_some(Duration::ZERO);
        [
            lock,
            sleep,
            client,
            next_turn,
            self.statement_wait_remaining(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Time until the parked `pg_sleep` call's wake time.
    fn sleep_remaining(&self) -> Option<Duration> {
        self.guc.seq_session().sleep_until().map(|deadline| {
            Duration::from_micros(
                deadline
                    .saturating_sub(crate::sql::datetime::now_micros())
                    .max(0) as u64,
            )
        })
    }

    fn statement_wait_remaining(&self) -> Option<Duration> {
        if self.txn.staged_commit().is_some() {
            return None;
        }
        self.txn
            .suspended_statement_deadline()
            .filter(|deadline| *deadline != 0)
            .map(|deadline| {
                Duration::from_micros(
                    deadline
                        .saturating_sub(crate::sql::datetime::now_micros())
                        .max(0) as u64,
                )
            })
    }

    fn lock_timeout_expired(&self) -> bool {
        self.parked_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn park(&mut self, wait: crate::sql::StatementWait, generation: u64) {
        // `pg_sleep` reports a lock-style wait; its recorded wake time makes
        // the connection wait on a timer, outside lock_timeout.
        let wait = if wait == crate::sql::StatementWait::Lock
            && self.guc.seq_session().sleep_until().is_some()
        {
            crate::sql::StatementWait::Timer
        } else {
            wait
        };
        self.parked = true;
        self.parked_generation = generation;
        self.parked_wait = wait;
        if wait == crate::sql::StatementWait::Lock && self.parked_deadline.is_none() {
            let timeout_ms = self.guc.lock_timeout_ms();
            if timeout_ms != 0 {
                self.parked_deadline =
                    Instant::now().checked_add(Duration::from_millis(timeout_ms));
            }
        } else if wait != crate::sql::StatementWait::Lock {
            self.parked_deadline = None;
        }
    }

    fn finish_lock_wait(&mut self) {
        self.txn.release_suspended_statement();
        self.parked = false;
        self.parked_generation = 0;
        self.parked_wait = crate::sql::StatementWait::Lock;
        self.parked_deadline = None;
    }

    fn process_startup(
        &mut self,
        engine: &mut Engine,
        cancel_key: &[u8],
        auth: &AuthContext,
        tls_config: Option<&std::sync::Arc<rustls::ServerConfig>>,
    ) -> Step {
        let data = self.recv.readable();
        if data.len() < 4 {
            return Step::NeedMoreData;
        }
        let len = i32::from_be_bytes(data[..4].try_into().unwrap());
        if !(8..=self.recv.capacity() as i32).contains(&len) {
            return Step::Close;
        }
        let len = len as usize;
        if data.len() < len {
            return Step::NeedMoreData;
        }
        let code = i32::from_be_bytes(data[4..8].try_into().unwrap());
        match code {
            wire::REQUEST_SSL => {
                self.recv.consume(len);
                match tls_config {
                    Some(config) if self.tls.is_none() && self.pending_tls.is_none() => {
                        // Acknowledge with 'S' in the clear; the session is
                        // staged and activated once that byte has been flushed,
                        // so the client's ClientHello is read through TLS.
                        match crate::pg::tls::ServerSession::new(config) {
                            Ok(session) => {
                                if !self.send.append(b"S") {
                                    return Step::Close;
                                }
                                self.pending_tls = Some(session);
                                Step::Continue
                            }
                            Err(_) => Step::Close,
                        }
                    }
                    _ => {
                        // TLS not configured (or already negotiated): decline,
                        // the client continues in the clear.
                        if !self.send.append(b"N") {
                            return Step::Close;
                        }
                        Step::Continue
                    }
                }
            }
            wire::REQUEST_GSSENC => {
                self.recv.consume(len);
                // GSSAPI encryption is not offered; 'N' declines it.
                if !self.send.append(b"N") {
                    return Step::Close;
                }
                Step::Continue
            }
            wire::REQUEST_CANCEL => {
                self.cancel_request = parse_cancel_request(&data[..len]);
                Step::Close
            }
            version if version >> 16 == 3 => {
                let result = self.handle_startup_packet(engine, len, version, cancel_key, auth);
                self.recv.consume(len);
                result
            }
            _ => {
                let mut responder = output(&mut self.send, &mut self.overflow);
                let _ = responder.error(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "unsupported protocol version (this server speaks 3.0-3.2)",
                );
                Step::Close
            }
        }
    }

    fn handle_startup_packet(
        &mut self,
        engine: &mut Engine,
        len: usize,
        version: i32,
        cancel_key: &[u8],
        auth: &AuthContext,
    ) -> Step {
        let requested_minor = (version & 0xffff) as u16;
        let payload = &self.recv.readable()[8..len];

        // Collect protocol extension options (there are none we support) so
        // NegotiateProtocolVersion can name them.
        let mut unknown_protocol_options = [""; 8];
        let mut n_unknown = 0;
        let mut user_seen = false;
        let mut msg = MsgIn::new(payload);
        loop {
            let Ok(key) = msg.cstr() else {
                return Step::Close;
            };
            if key.is_empty() {
                break;
            }
            let Ok(value) = msg.cstr() else {
                return Step::Close;
            };
            match key {
                "user" => {
                    user_seen = !value.is_empty();
                    self.guc.set_session_user(value);
                }
                "database" => {
                    self.database = StackStr::from_str(value);
                    if self.database.is_truncated() {
                        let mut responder = output(&mut self.send, &mut self.overflow);
                        let _ = responder.error(
                            sqlstate::PROGRAM_LIMIT_EXCEEDED,
                            "database name exceeds 64 bytes",
                        );
                        return Step::Close;
                    }
                }
                "options" => {}
                "replication" => {
                    self.replication = match value {
                        "database" => ReplicationMode::Logical,
                        "true" | "on" | "yes" | "1" => ReplicationMode::Physical,
                        "false" | "off" | "no" | "0" => ReplicationMode::None,
                        _ => {
                            let mut responder = output(&mut self.send, &mut self.overflow);
                            let _ = responder.error(
                                sqlstate::INVALID_PARAMETER_VALUE,
                                "invalid replication startup parameter",
                            );
                            return Step::Close;
                        }
                    };
                }
                _ if key.starts_with("_pq_.") && n_unknown < unknown_protocol_options.len() => {
                    // The name outlives the buffer read only within this call;
                    // negotiation is written before the packet is consumed.
                    unknown_protocol_options[n_unknown] = key;
                    n_unknown += 1;
                }
                // Session GUCs are applied in a second pass after catalog role
                // defaults, preserving PostgreSQL's startup precedence.
                _ => {}
            }
        }
        if !user_seen {
            let mut responder = output(&mut self.send, &mut self.overflow);
            let _ = responder.error(
                "28000",
                "no PostgreSQL user name specified in startup packet",
            );
            return Step::Close;
        };
        if self.database.as_str().is_empty() {
            self.database = self.guc.session_user();
        }

        let session_user = self.guc.session_user();
        let startup_login = engine.role_login(session_user.as_str());
        self.auth_database = engine.database_login(self.database.as_str());
        if let Some(database) = self.auth_database {
            if engine.select_database(database.oid).is_err() {
                return Step::Close;
            }
            if let Err(error) = engine.apply_system_settings(&self.guc) {
                let mut responder = output(&mut self.send, &mut self.overflow);
                let _ = responder.error(error.sqlstate, error.message.as_str());
                return Step::Close;
            }
            if let Some(role) = engine.role_login(session_user.as_str())
                && let Err(error) = engine.apply_role_settings(role.slot, &self.guc)
            {
                let mut responder = output(&mut self.send, &mut self.overflow);
                let _ = responder.error(error.sqlstate, error.message.as_str());
                return Step::Close;
            }
        }
        let may_set = |name: &str| {
            startup_login.is_some_and(|role| engine.login_may_set_parameter(&role, name))
        };
        let mut msg = MsgIn::new(payload);
        loop {
            let Ok(key) = msg.cstr() else {
                return Step::Close;
            };
            if key.is_empty() {
                break;
            }
            let Ok(value) = msg.cstr() else {
                return Step::Close;
            };
            let result = match key {
                "options" => apply_startup_options(&self.guc, value, &may_set),
                "user" | "database" | "replication" => Ok(()),
                _ if key.starts_with("_pq_.") => Ok(()),
                _ => set_startup_parameter(&self.guc, key, value, &may_set),
            };
            if let Err(error) = result {
                let mut responder = output(&mut self.send, &mut self.overflow);
                let _ = responder.error(error.sqlstate, error.message.as_str());
                return Step::Close;
            }
        }

        self.minor = requested_minor.min(wire::NEWEST_MINOR as u16);
        self.auth_password = StackStr::new();
        self.auth_md5_salt = [0; 4];
        self.auth_reject = false;
        self.role_scram = None;
        self.login_verifier = LoginVerifier::Rejected;
        self.auth_login = None;
        if let Some(role) = startup_login {
            self.auth_login = Some(role);
            self.login_verifier =
                login_verifier_for(session_user.as_str(), role, !auth.password.is_empty());
            self.auth_reject = reject_role_login(auth.mode, role, self.login_verifier)
                || reject_replication_login(self.replication, role);
            if let LoginVerifier::Role(crate::storage::RoleCredential::Scram(password)) =
                self.login_verifier
            {
                self.role_scram = Some(password);
            } else if matches!(self.login_verifier, LoginVerifier::Bootstrap) {
                self.auth_password = StackStr::from_str(&auth.password);
            }
        } else {
            // Unknown roles authenticate through the configured verifier only
            // to keep the exchange shape constant, but are always rejected.
            self.auth_password = StackStr::from_str(&auth.password);
            self.auth_reject = true;
        }

        // Version negotiation happens before any auth request.
        {
            let mut responder = output(&mut self.send, &mut self.overflow);
            if (requested_minor > wire::NEWEST_MINOR as u16 || n_unknown > 0)
                && responder
                    .negotiate_protocol_version(
                        wire::NEWEST_MINOR,
                        &unknown_protocol_options[..n_unknown],
                    )
                    .is_err()
            {
                return Step::Close;
            }
        }

        match auth.mode {
            AuthMode::Trust if !self.auth_reject => self.finish_startup(engine, cancel_key),
            AuthMode::Trust => {
                let mut responder = output(&mut self.send, &mut self.overflow);
                let _ = responder.error("28000", "role is not permitted to log in");
                Step::Close
            }
            AuthMode::Password => {
                let mut responder = output(&mut self.send, &mut self.overflow);
                if responder.auth_cleartext_password().is_err() {
                    return Step::Close;
                }
                self.phase = Phase::AwaitPassword;
                Step::Continue
            }
            AuthMode::Md5 => {
                if matches!(
                    self.login_verifier,
                    LoginVerifier::Role(crate::storage::RoleCredential::Scram(_))
                ) {
                    let mut responder = output(&mut self.send, &mut self.overflow);
                    if responder.auth_sasl_mechanisms().is_err() {
                        return Step::Close;
                    }
                    self.scram = ScramFlow::new();
                    self.phase = Phase::AwaitSaslInit;
                    Step::Continue
                } else {
                    if unsafe {
                        libc::getentropy(
                            self.auth_md5_salt.as_mut_ptr().cast(),
                            self.auth_md5_salt.len(),
                        )
                    } != 0
                    {
                        return Step::Close;
                    }
                    let mut responder = output(&mut self.send, &mut self.overflow);
                    if responder.auth_md5_password(&self.auth_md5_salt).is_err() {
                        return Step::Close;
                    }
                    self.phase = Phase::AwaitMd5;
                    Step::Continue
                }
            }
            AuthMode::ScramSha256 => {
                let mut responder = output(&mut self.send, &mut self.overflow);
                if responder.auth_sasl_mechanisms().is_err() {
                    return Step::Close;
                }
                self.scram = ScramFlow::new();
                self.phase = Phase::AwaitSaslInit;
                Step::Continue
            }
        }
    }

    /// AuthenticationOk, parameter statuses, key data, ReadyForQuery.
    fn finish_startup(&mut self, engine: &mut Engine, cancel_key: &[u8]) -> Step {
        let Some(database) = self.auth_database else {
            let mut responder = output(&mut self.send, &mut self.overflow);
            let _ = responder.error(
                sqlstate::INVALID_CATALOG_NAME,
                stack_format!(
                    128,
                    "database \"{}\" does not exist",
                    self.database.as_str()
                )
                .as_str(),
            );
            return Step::Close;
        };
        if engine.select_database(database.oid).is_err() {
            return Step::Close;
        }
        if self.authenticated_role.is_none() {
            let Some(login) = self.auth_login else {
                return Step::Close;
            };
            if !engine.role_can_connect(login) {
                let mut responder = output(&mut self.send, &mut self.overflow);
                let _ = responder.error(
                    sqlstate::INSUFFICIENT_PRIVILEGE,
                    stack_format!(
                        128,
                        "permission denied for database {}",
                        self.database.as_str()
                    )
                    .as_str(),
                );
                return Step::Close;
            }
            if !engine.reserve_role_connection(login) {
                let mut responder = output(&mut self.send, &mut self.overflow);
                let _ = responder.error(
                    sqlstate::TOO_MANY_CONNECTIONS,
                    "too many connections for role",
                );
                return Step::Close;
            }
            if !engine.reserve_database_connection(database, login.superuser) {
                engine.release_role_connection(login);
                let mut responder = output(&mut self.send, &mut self.overflow);
                let message = if !database.allow_connections {
                    "database is not currently accepting connections"
                } else {
                    "too many connections for database"
                };
                let _ = responder.error(sqlstate::TOO_MANY_CONNECTIONS, message);
                return Step::Close;
            }
            self.guc.bind_session_user(login.identity);
            self.authenticated_role = Some(login);
            self.authenticated_database = Some(database.slot);
        }
        let lock_timeout_expired = self.lock_timeout_expired();
        // Login triggers and their commit act for this connection, such as
        // its advisory statement record, as its queries do.
        engine.bind_query_connection(self.id);
        let login_trigger_result = if self.phase == Phase::AwaitLoginCommit {
            engine
                .check_cancellable_commit_wait(&mut self.txn, &self.guc, lock_timeout_expired)
                .and_then(|()| engine.finish_pending_transaction(&mut self.txn, &self.guc))
        } else {
            self.arena.reset();
            let mut responder = output(&mut self.send, &mut self.overflow);
            engine.execute_login_event_triggers(
                &mut self.txn,
                &mut self.sqlprep,
                &mut self.cursors,
                &self.guc,
                &self.arena,
                &mut responder,
            )
        };
        if let Err(error) = login_trigger_result {
            if error.sqlstate.awaits_exclusive_step() {
                self.phase = Phase::AwaitLogin;
                self.park(crate::sql::StatementWait::ExclusiveStep, 0);
                return Step::Parked;
            }
            if (error.sqlstate == sqlstate::INTERNAL_IO_WAIT
                || error.sqlstate == sqlstate::INTERNAL_LOCK_WAIT)
                && (self.txn.staged_commit().is_some() || self.txn.commit_admission().is_some())
            {
                // Retain the login transaction without re-running its triggers.
                // Credential installation and journal publication need reactor turns.
                self.phase = Phase::AwaitLoginCommit;
                let wait = if self.txn.staged_commit().is_some() {
                    crate::sql::StatementWait::ObjectIo
                } else {
                    crate::sql::StatementWait::of_internal(error.sqlstate)
                };
                self.park(wait, engine.statement_wait_generation(wait));
                return Step::Parked;
            }
            let mut responder = output(&mut self.send, &mut self.overflow);
            let _ = responder.error(error.sqlstate, error.message.as_str());
            if let Some(role) = self.authenticated_role.take() {
                engine.release_role_connection(role);
            }
            if let Some(database) = self.authenticated_database.take() {
                engine.release_database_connection(database);
            }
            return Step::Close;
        }
        self.finish_lock_wait();
        let minor = self.minor;
        let id = self.id;
        let client_encoding = self
            .guc
            .get_owned("client_encoding")
            .unwrap_or_else(|| StackStr::from_str("UTF8"));
        let datestyle = self
            .guc
            .get_owned("datestyle")
            .unwrap_or_else(|| StackStr::from_str("ISO, MDY"));
        let timezone = self
            .guc
            .get_owned("timezone")
            .unwrap_or_else(|| StackStr::from_str("UTC"));
        let (client_addr, client_port) = self
            .stream
            .as_ref()
            .and_then(|stream| stream.peer_addr().ok())
            .map(|address| {
                let (family, bytes) = match address.ip() {
                    std::net::IpAddr::V4(value) => {
                        let mut bytes = [0u8; 16];
                        bytes[..4].copy_from_slice(&value.octets());
                        (4, bytes)
                    }
                    std::net::IpAddr::V6(value) => (6, value.octets()),
                };
                (
                    crate::sql::net::NetAddr::new(
                        family,
                        if family == 4 { 32 } else { 128 },
                        bytes,
                    ),
                    i32::from(address.port()),
                )
            })
            .unwrap_or((None, -1));
        let (ssl_version, ssl_cipher, ssl_bits) = self
            .tls
            .as_ref()
            .map(crate::pg::tls::ServerSession::negotiated_parameters)
            .unwrap_or((None, None, None));
        let application_name = self.guc.get_owned("application_name").unwrap_or_default();
        if let Err(error) = engine.register_backend(
            id,
            database.oid,
            self.authenticated_role.expect("role was reserved").identity,
            application_name.as_str(),
            client_addr,
            client_port,
            self.backend_start,
            self.tls.is_some(),
            ssl_version,
            ssl_cipher,
            ssl_bits,
        ) {
            let mut responder = output(&mut self.send, &mut self.overflow);
            let _ = responder.error(error.sqlstate, error.message.as_str());
            if let Some(role) = self.authenticated_role.take() {
                engine.release_role_connection(role);
            }
            if let Some(database) = self.authenticated_database.take() {
                engine.release_database_connection(database);
            }
            return Step::Close;
        }
        let mut responder = output(&mut self.send, &mut self.overflow);
        let mut write_all = || -> Result<(), WireFull> {
            responder.auth_ok()?;
            for (k, v) in [
                ("server_version", REPORTED_SERVER_VERSION),
                ("server_encoding", "UTF8"),
                ("client_encoding", client_encoding.as_str()),
                ("DateStyle", datestyle.as_str()),
                ("integer_datetimes", "on"),
                ("standard_conforming_strings", "on"),
                ("TimeZone", timezone.as_str()),
                ("in_hot_standby", "off"),
            ] {
                responder.parameter_status(k, v)?;
            }
            // 3.0 fixes the cancel key at 4 bytes; 3.2 allows up to 256.
            let key = if minor >= 2 {
                cancel_key
            } else {
                &cancel_key[..4]
            };
            responder.backend_key_data(id, key)?;
            responder.ready_for_query(b'I')?;
            Ok(())
        };
        if write_all().is_err() {
            return Step::Close;
        }
        self.phase = Phase::Ready;
        Step::Continue
    }

    /// Password / SASL messages during authentication.
    fn process_auth(&mut self, engine: &mut Engine, cancel_key: &[u8], auth: &AuthContext) -> Step {
        let data = self.recv.readable();
        if data.len() < 5 {
            return Step::NeedMoreData;
        }
        let msg_type = data[0];
        let len = i32::from_be_bytes(data[1..5].try_into().unwrap());
        if !(4..=(self.recv.capacity() - 1) as i32).contains(&len) {
            return Step::Close;
        }
        let total = 1 + len as usize;
        if data.len() < total {
            return Step::NeedMoreData;
        }
        if msg_type != wire::FMSG_PASSWORD {
            // Anything else during auth is a protocol violation.
            let mut responder = output(&mut self.send, &mut self.overflow);
            let _ = responder.error(
                sqlstate::PROTOCOL_VIOLATION,
                "expected a password/SASL response during authentication",
            );
            return Step::Close;
        }
        let payload = &self.recv.readable()[5..total];

        let auth_failed = |send: &mut FixedBuf| -> Step {
            let mut responder = Responder::new(send);
            let _ = responder.error("28P01", "password authentication failed");
            Step::Close
        };

        let step = match self.phase {
            Phase::AwaitPassword => {
                let Ok(pass) = MsgIn::new(payload).cstr() else {
                    return Step::Close;
                };
                let expected = self.auth_password.as_str();
                let role = self.guc.session_user();
                let ok = match self.login_verifier {
                    LoginVerifier::Role(crate::storage::RoleCredential::Scram(verifier)) => {
                        let candidate =
                            ScramServer::derive_with_salt(pass, verifier.salt, verifier.iterations);
                        fixed_eq(&candidate.stored_key, &verifier.stored_key)
                    }
                    LoginVerifier::Role(crate::storage::RoleCredential::Md5(verifier)) => {
                        md5_inner(pass, role.as_str())
                            .is_some_and(|candidate| fixed_eq(&candidate, &verifier.hash))
                    }
                    LoginVerifier::Bootstrap | LoginVerifier::Rejected => {
                        fixed_eq(pass.as_bytes(), expected.as_bytes())
                    }
                } && !self.auth_reject;
                if ok {
                    self.finish_startup(engine, cancel_key)
                } else {
                    auth_failed(&mut self.send)
                }
            }
            Phase::AwaitMd5 => {
                let Ok(response) = MsgIn::new(payload).cstr() else {
                    return Step::Close;
                };
                let role = self.guc.session_user();
                let inner = match self.login_verifier {
                    LoginVerifier::Role(crate::storage::RoleCredential::Md5(verifier)) => {
                        Some(verifier.hash)
                    }
                    LoginVerifier::Bootstrap | LoginVerifier::Rejected => {
                        md5_inner(self.auth_password.as_str(), role.as_str())
                    }
                    LoginVerifier::Role(crate::storage::RoleCredential::Scram(_)) => None,
                };
                let ok = inner.is_some_and(|inner| {
                    fixed_eq(
                        response.as_bytes(),
                        &md5_response(&inner, &self.auth_md5_salt),
                    )
                }) && !self.auth_reject;
                if ok {
                    self.finish_startup(engine, cancel_key)
                } else {
                    auth_failed(&mut self.send)
                }
            }
            Phase::AwaitSaslInit => {
                let server = match self.login_verifier {
                    LoginVerifier::Role(crate::storage::RoleCredential::Scram(_)) => {
                        self.role_scram.as_ref()
                    }
                    LoginVerifier::Role(crate::storage::RoleCredential::Md5(_)) => None,
                    LoginVerifier::Bootstrap | LoginVerifier::Rejected => auth.scram.as_ref(),
                };
                let Some(server) = server else {
                    return auth_failed(&mut self.send);
                };
                let mut m = MsgIn::new(payload);
                let (Ok(mechanism), Ok(resp_len)) = (m.cstr(), m.i32()) else {
                    return Step::Close;
                };
                if mechanism != "SCRAM-SHA-256" || resp_len < 0 {
                    return auth_failed(&mut self.send);
                }
                let Ok(body) = m.take(resp_len as usize) else {
                    return Step::Close;
                };
                let Ok(client_first) = core::str::from_utf8(body) else {
                    return Step::Close;
                };
                let mut nonce = [0u8; 18];
                let rc = unsafe { libc::getentropy(nonce.as_mut_ptr().cast(), nonce.len()) };
                if rc != 0 {
                    return Step::Close;
                }
                match self.scram.first(server, client_first, &nonce) {
                    Ok(ScramStep::Continue(payload)) => {
                        let mut responder = output(&mut self.send, &mut self.overflow);
                        if responder.auth_sasl_continue(payload.as_str()).is_err() {
                            return Step::Close;
                        }
                        self.phase = Phase::AwaitSaslFinal;
                        Step::Continue
                    }
                    _ => auth_failed(&mut self.send),
                }
            }
            Phase::AwaitSaslFinal => {
                let server = match self.login_verifier {
                    LoginVerifier::Role(crate::storage::RoleCredential::Scram(_)) => {
                        self.role_scram.as_ref()
                    }
                    LoginVerifier::Role(crate::storage::RoleCredential::Md5(_)) => None,
                    LoginVerifier::Bootstrap | LoginVerifier::Rejected => auth.scram.as_ref(),
                };
                let Some(server) = server else {
                    return auth_failed(&mut self.send);
                };
                let Ok(client_final) = core::str::from_utf8(payload) else {
                    return Step::Close;
                };
                match self.scram.finish(server, client_final) {
                    Ok(ScramStep::Final(_)) if self.auth_reject => auth_failed(&mut self.send),
                    Ok(ScramStep::Final(sig)) => {
                        {
                            let mut responder = output(&mut self.send, &mut self.overflow);
                            if responder.auth_sasl_final(sig.as_str()).is_err() {
                                return Step::Close;
                            }
                        }
                        self.finish_startup(engine, cancel_key)
                    }
                    _ => auth_failed(&mut self.send),
                }
            }
            _ => unreachable!("process_auth only runs in auth phases"),
        };
        self.recv.consume(total);
        step
    }

    fn finish_query_cycle(&mut self) -> Step {
        self.phase = Phase::Ready;
        self.command_deadline = None;
        self.finish_lock_wait();
        if self.txn.mode == crate::sql::txn::TxnMode::Idle {
            for portal in &mut self.portals {
                portal.active = false;
            }
        }
        self.release_closed_statement_plans();
        match output(&mut self.send, &mut self.overflow).ready_for_query(self.txn.status_byte()) {
            Ok(()) => Step::Continue,
            Err(WireFull) => Step::Close,
        }
    }

    fn process_message(&mut self, engine: &mut Engine) -> Step {
        let step = self.process_message_inner(engine);
        self.release_orphaned_portal_stream();
        step
    }

    /// Releases a suspended portal's stream once its portal is closed or
    /// rebound or its transaction ended, as PostgreSQL drops portals then.
    fn release_orphaned_portal_stream(&mut self) {
        for index in 0..self.result_streams.len() {
            let stream = self.result_streams.get(index);
            let Some(slot) = stream.suspended_portal() else {
                continue;
            };
            let portal = &self.portals[slot];
            let owned = portal.active
                && portal.execution == PortalExecution::Streaming
                && self.txn.is_active()
                && stream
                    .state
                    .is_some_and(|state| state.txid == self.txn.txid);
            if !owned {
                self.result_streams
                    .get_mut(index)
                    .release(&mut self.cursors);
                if self.portals[slot].execution == PortalExecution::Streaming {
                    self.portals[slot].active = false;
                    self.portals[slot].execution = PortalExecution::Fresh;
                }
            }
        }
    }

    fn process_message_inner(&mut self, engine: &mut Engine) -> Step {
        let data = self.recv.readable();
        if data.len() < 5 {
            return Step::NeedMoreData;
        }
        let msg_type = data[0];
        let len = i32::from_be_bytes(data[1..5].try_into().unwrap());
        if !(4..=(self.recv.capacity() - 1) as i32).contains(&len) {
            return Step::Close;
        }
        let total = 1 + len as usize;
        if data.len() < total {
            return Step::NeedMoreData;
        }

        if self.replication == ReplicationMode::Physical
            && !matches!(
                msg_type,
                wire::FMSG_QUERY | wire::FMSG_TERMINATE | wire::FMSG_FLUSH
            )
        {
            let mut responder = output(&mut self.send, &mut self.overflow);
            let _ = responder.error(
                sqlstate::PROTOCOL_VIOLATION,
                "physical replication connections accept only the simple query protocol",
            );
            return Step::Close;
        }

        // A shared step admits ordinary queries and COPY already in progress.
        // A pipelined first message can follow replication startup in this
        // dispatch, so check replication even though subsequent dispatches
        // already acquire the exclusive gate.
        if crate::sql::step_gate::in_shared_step() {
            let ordinary_message = matches!(
                msg_type,
                wire::FMSG_QUERY
                    | wire::FMSG_TERMINATE
                    | wire::FMSG_PARSE
                    | wire::FMSG_BIND
                    | wire::FMSG_DESCRIBE
                    | wire::FMSG_EXECUTE
                    | wire::FMSG_SYNC
                    | wire::FMSG_FLUSH
                    | wire::FMSG_CLOSE
            );
            let copy_message = self.copy.is_some()
                && matches!(
                    msg_type,
                    wire::FMSG_COPY_DATA | wire::FMSG_COPY_DONE | wire::FMSG_COPY_FAIL
                );
            if self.replication != ReplicationMode::None || !(ordinary_message || copy_message) {
                self.park(crate::sql::StatementWait::ExclusiveStep, 0);
                return Step::Parked;
            }
        }

        // Statements closed while portals run them keep their bytes.
        self.sync_portal_statements();

        if self.replication_stream.is_some() {
            let step = self.process_replication_stream_message(engine, msg_type, total);

            if !matches!(step, Step::Close) {
                self.recv.consume(total);
            }
            return step;
        }

        if let Some(refused) = &self.copy_refused {
            engine.bind_query_connection(self.id);
            let _deadline_scope = crate::sql::query::enter_deadline_scope();
            self.txn.restore_statement_deadline(refused.deadline);
            let step = self.process_refused_copy_message(engine, msg_type);
            if !matches!(step, Step::Close) {
                self.recv.consume(total);
            }
            return step;
        }

        if let Some(copy) = &self.copy {
            engine.bind_query_connection(self.id);
            let _deadline_scope = crate::sql::query::enter_deadline_scope();
            self.txn.restore_statement_deadline(copy.deadline);
            let step = self.process_copy_message(engine, msg_type, total);
            if !matches!(step, Step::Close | Step::Parked) {
                self.recv.consume(total);
            }
            return step;
        }

        if self.phase == Phase::SkipToSync {
            self.command_deadline = None;
            let is_sync = msg_type == wire::FMSG_SYNC;
            self.recv.consume(total);
            return if is_sync {
                self.finish_query_cycle()
            } else {
                Step::Continue
            };
        }

        engine.bind_query_connection(self.id);
        let _deadline_scope = crate::sql::query::enter_deadline_scope();
        if let Some(deadline) = self.command_deadline {
            self.txn.restore_statement_deadline(deadline);
        } else if matches!(
            msg_type,
            wire::FMSG_PARSE | wire::FMSG_BIND | wire::FMSG_DESCRIBE | wire::FMSG_EXECUTE
        ) {
            self.txn
                .enter_statement_timeout(crate::sql::StatementTimeoutEntry::Command {
                    timeout_ms: self.guc.statement_timeout_ms(),
                });
            self.command_deadline = Some(crate::sql::query::statement_deadline());
        } else {
            crate::sql::query::disarm_timeout();
        }
        let timeout_error = match msg_type {
            wire::FMSG_QUERY
            | wire::FMSG_SYNC
            | wire::FMSG_FLUSH
            | wire::FMSG_PARSE
            | wire::FMSG_BIND
            | wire::FMSG_DESCRIBE
            | wire::FMSG_EXECUTE
            | wire::FMSG_CLOSE
            | wire::FMSG_FUNCTION_CALL => crate::sql::query::check_timeout().err(),
            _ => None,
        };
        let interrupted_query = msg_type == wire::FMSG_QUERY && timeout_error.is_some();
        let step = if let Some(error) = timeout_error {
            if self.txn.commit_preparing() {
                return if self.abort_parked(engine, error.sqlstate, error.message.as_str()) {
                    Step::Continue
                } else {
                    Step::Close
                };
            }
            self.extended_engine_error(engine, error)
        } else {
            match msg_type {
                wire::FMSG_QUERY => self.handle_query(engine, total),
                wire::FMSG_TERMINATE => Step::Close,
                wire::FMSG_SYNC
                    if self.txn.is_implicit()
                        && crate::sql::step_gate::in_shared_step()
                        && !self.txn.commits_shared() =>
                {
                    // A commit that must run alone waits, unread, for an
                    // exclusive step.
                    self.park(crate::sql::StatementWait::ExclusiveStep, 0);
                    Step::Parked
                }
                wire::FMSG_SYNC => {
                    let lock_timeout_expired = self.lock_timeout_expired();
                    let result = if self.txn.is_implicit() {
                        engine
                            .check_cancellable_commit_wait(
                                &mut self.txn,
                                &self.guc,
                                lock_timeout_expired,
                            )
                            .and_then(|()| {
                                let mut responder = output(&mut self.send, &mut self.overflow);
                                engine.commit_client_transaction(
                                    &mut self.txn,
                                    &self.guc,
                                    crate::sql::CursorCommitContext {
                                        cursors: &mut self.cursors,
                                        plans: &mut self.sqlprep,
                                        arena: &self.arena,
                                    },
                                    &self.arena,
                                    &mut responder,
                                )
                            })
                    } else {
                        Ok(())
                    };
                    if let Err(error) = result {
                        if is_engine_wait(&error) && self.txn.staged_commit().is_some() {
                            let wait = crate::sql::StatementWait::ObjectIo;
                            self.park(wait, engine.statement_wait_generation(wait));
                            engine.park_backend_statement(self.id, self.parked_wait);
                            return Step::Parked;
                        }
                        // The commit runs again once its wait ends.
                        if let Some(parked) = self.park_engine_wait(engine, &error) {
                            return parked;
                        }
                        self.cursors.on_rollback();
                        if output(&mut self.send, &mut self.overflow)
                            .error(error.sqlstate, error.message.as_str())
                            .is_err()
                        {
                            return Step::Close;
                        }
                    }
                    self.finish_query_cycle()
                }
                wire::FMSG_FLUSH => Step::Continue,
                wire::FMSG_PARSE => self.handle_parse(engine, total),
                wire::FMSG_BIND => self.handle_bind(engine, total),
                wire::FMSG_DESCRIBE => self.handle_describe(engine, total),
                wire::FMSG_EXECUTE => self.handle_execute(engine, total),
                wire::FMSG_CLOSE => self.handle_close(total),
                wire::FMSG_FUNCTION_CALL => self.handle_function_call(engine, total),
                _ => {
                    let mut responder = output(&mut self.send, &mut self.overflow);
                    let _ = responder.error(
                        sqlstate::PROTOCOL_VIOLATION,
                        "unknown frontend message type",
                    );
                    Step::Close
                }
            }
        };
        if !matches!(step, Step::Close | Step::Parked)
            && (msg_type != wire::FMSG_QUERY || interrupted_query)
        {
            self.recv.consume(total);
        }
        if msg_type == wire::FMSG_BIND && !matches!(step, Step::Parked) {
            crate::sql::query::disarm_timeout();
            self.abandon_pending_bind();
            self.finish_lock_wait();
        }
        if matches!(step, Step::Continue) && self.phase == Phase::SkipToSync {
            self.command_deadline = None;
            crate::sql::query::disarm_timeout();
            crate::sql::sequence::finish_statement(self.guc.seq_session());
            self.sqlprep.clear_request_type_inputs();
            if self.txn.is_explicit() {
                self.txn.failed = true;
            } else if self.txn.is_active() && self.txn.staged_commit().is_none() {
                engine.rollback_txn(&mut self.txn, &self.guc);
                self.cursors.on_rollback();
            }
            self.finish_lock_wait();
            engine.finish_backend_statement(&self.txn, self.id);
        }
        if matches!(step, Step::Continue)
            && self.phase == Phase::SkipToSync
            && matches!(
                msg_type,
                wire::FMSG_SYNC | wire::FMSG_QUERY | wire::FMSG_FUNCTION_CALL
            )
        {
            return self.finish_query_cycle();
        }
        if !matches!(step, Step::Parked)
            && (matches!(
                msg_type,
                wire::FMSG_QUERY | wire::FMSG_SYNC | wire::FMSG_EXECUTE
            ) || self.phase == Phase::SkipToSync
                || matches!(step, Step::Close))
        {
            self.command_deadline = None;
        }
        step
    }

    fn handle_function_call(&mut self, engine: &mut Engine, total: usize) -> Step {
        if self.txn.staged_commit().is_some() || self.txn.commit_admission().is_some() {
            let admitting = self.txn.commit_admission().is_some();
            let lock_timeout_expired = self.lock_timeout_expired();
            match engine
                .check_cancellable_commit_wait(&mut self.txn, &self.guc, lock_timeout_expired)
                .and_then(|()| engine.finish_pending_transaction(&mut self.txn, &self.guc))
            {
                Ok(()) => {
                    return if output(&mut self.send, &mut self.overflow)
                        .ready_for_query(self.txn.status_byte())
                        .is_ok()
                    {
                        self.finish_lock_wait();
                        Step::Continue
                    } else {
                        Step::Close
                    };
                }
                Err(error)
                    if (error.sqlstate == sqlstate::INTERNAL_IO_WAIT
                        || error.sqlstate == sqlstate::INTERNAL_LOCK_WAIT)
                        && (self.txn.staged_commit().is_some()
                            || self.txn.commit_admission().is_some()) =>
                {
                    let wait = if self.txn.staged_commit().is_some() {
                        crate::sql::StatementWait::ObjectIo
                    } else {
                        crate::sql::StatementWait::of_internal(error.sqlstate)
                    };
                    self.park(wait, engine.statement_wait_generation(wait));
                    engine.park_backend_statement(self.id, self.parked_wait);
                    return Step::Parked;
                }
                Err(error) => {
                    if admitting {
                        return self.function_call_error(
                            engine,
                            error.sqlstate,
                            error.message.as_str(),
                        );
                    }
                    let _ = output(&mut self.send, &mut self.overflow)
                        .error(error.sqlstate, error.message.as_str());
                    return Step::Close;
                }
            }
        }
        if self.lock_timeout_expired() {
            return self.function_call_error(
                engine,
                sqlstate::LOCK_NOT_AVAILABLE,
                "canceling statement due to lock timeout",
            );
        }
        const MAX_FAST_PATH_ARGUMENTS: usize = 3;
        self.arena.reset();
        let payload = &self.recv.readable()[5..total];
        let mut input = MsgIn::new(payload);
        let Ok(function_oid) = input.i32() else {
            return self.protocol_error("malformed FunctionCall message");
        };
        let Some((argument_oids, _result_oid)) =
            Engine::large_object_fast_path_signature(function_oid)
        else {
            let message = stack_format!(96, "function with OID {} does not exist", function_oid);
            return self.function_call_error(
                engine,
                sqlstate::UNDEFINED_FUNCTION,
                message.as_str(),
            );
        };
        let Ok(format_count) = input.i16() else {
            return self.protocol_error("malformed FunctionCall format list");
        };
        if format_count < 0 || format_count as usize > MAX_FAST_PATH_ARGUMENTS {
            return self.protocol_error("invalid FunctionCall format count");
        }
        let mut formats = [0i16; MAX_FAST_PATH_ARGUMENTS];
        for format in &mut formats[..format_count as usize] {
            let Ok(value) = input.i16() else {
                return self.protocol_error("malformed FunctionCall format list");
            };
            if !matches!(value, 0 | 1) {
                return self.protocol_error("invalid FunctionCall format code");
            }
            *format = value;
        }
        let Ok(argument_count) = input.i16() else {
            return self.protocol_error("malformed FunctionCall argument list");
        };
        if argument_count < 0
            || argument_count as usize != argument_oids.len()
            || argument_count as usize > MAX_FAST_PATH_ARGUMENTS
            || !matches!(format_count as usize, 0 | 1)
                && format_count as usize != argument_oids.len()
        {
            return self.protocol_error("FunctionCall argument count does not match the function");
        }
        let mut spans = [(0usize, None); MAX_FAST_PATH_ARGUMENTS];
        for span in &mut spans[..argument_count as usize] {
            let Ok(length) = input.i32() else {
                return self.protocol_error("malformed FunctionCall argument");
            };
            if length == -1 {
                span.1 = None;
                continue;
            }
            let Ok(length) = usize::try_from(length) else {
                return self.protocol_error("invalid FunctionCall argument length");
            };
            let start = payload.len() - input.remaining();
            if input.take(length).is_err() {
                return self.protocol_error("malformed FunctionCall argument");
            }
            *span = (start, Some(length));
        }
        let Ok(result_format) = input.i16() else {
            return self.protocol_error("malformed FunctionCall result format");
        };
        if !input.done() || !matches!(result_format, 0 | 1) {
            return self.protocol_error("invalid FunctionCall result format");
        }
        let mut arguments = [Datum::Null; MAX_FAST_PATH_ARGUMENTS];
        for index in 0..argument_oids.len() {
            let Some(length) = spans[index].1 else {
                continue;
            };
            let bytes = &payload[spans[index].0..spans[index].0 + length];
            let format = match format_count {
                0 => 0,
                1 => formats[0],
                _ => formats[index],
            };
            let decoded = if format == 1 {
                engine.decode_binary_parameter(
                    argument_oids[index],
                    bytes,
                    &self.arena,
                    self.txn.txid,
                    Some(self.guc.seq_session()),
                )
            } else {
                engine.decode_text_parameter(
                    argument_oids[index],
                    bytes,
                    &self.arena,
                    self.txn.txid,
                    Some(self.guc.seq_session()),
                )
            };
            match decoded {
                Ok(value) => arguments[index] = value,
                Err(error) => {
                    if let Some(parked) = self.park_engine_wait(engine, &error) {
                        return parked;
                    }
                    return self.function_call_error(
                        engine,
                        error.sqlstate,
                        error.message.as_str(),
                    );
                }
            }
        }
        let result = {
            let mut responder = output(&mut self.send, &mut self.overflow);
            engine.execute_large_object_fast_path(
                function_oid,
                &arguments[..argument_oids.len()],
                result_format == 1,
                &self.arena,
                &mut self.txn,
                &mut self.sqlprep,
                &self.guc,
                &mut self.cursors,
                &mut responder,
                self.id,
            )
        };
        match result {
            Ok(crate::sql::ExtendedExecutionStatus::Complete(_)) => {
                self.finish_lock_wait();
                Step::Continue
            }
            Ok(crate::sql::ExtendedExecutionStatus::Blocked { wait }) => {
                self.park(wait, engine.statement_wait_generation(wait));
                engine.park_backend_statement(self.id, self.parked_wait);
                Step::Parked
            }
            Err(WireFull) => Step::Close,
        }
    }

    fn function_call_error(
        &mut self,
        engine: &mut Engine,
        state: impl crate::pg::respond::ClientSqlState,
        message: &str,
    ) -> Step {
        self.finish_lock_wait();
        if self.txn.is_explicit() {
            self.txn.failed = true;
        } else {
            engine.rollback_txn(&mut self.txn, &self.guc);
        }
        let mut responder = output(&mut self.send, &mut self.overflow);
        if responder
            .error(state, message)
            .and_then(|()| responder.ready_for_query(self.txn.status_byte()))
            .is_ok()
        {
            Step::Continue
        } else {
            Step::Close
        }
    }

    fn protocol_error(&mut self, message: &str) -> Step {
        let mut responder = output(&mut self.send, &mut self.overflow);
        let _ = responder.error(sqlstate::PROTOCOL_VIOLATION, message);
        Step::Close
    }

    /// Frontend traffic while a COPY FROM STDIN is in flight. CopyData
    /// chunks accumulate into whole lines; the first error stops storing
    /// but keeps draining, as PostgreSQL does; CopyDone settles the
    /// transaction and answers; CopyFail aborts on the client's behalf.
    fn process_copy_message(&mut self, engine: &mut Engine, msg_type: u8, total: usize) -> Step {
        if crate::sql::step_gate::in_shared_step()
            && let Some(copy) = &self.copy
            && !engine.copy_can_share(&copy.setup, &self.txn)
        {
            // Catalog changes between messages can change what COPY calls.
            // Stop before staging input or advancing the end of the COPY.
            return self.park_copy(engine, &SqlError::exclusive_step_wait());
        }
        match msg_type {
            wire::FMSG_COPY_DATA => self.copy_data_chunk(engine, total),
            wire::FMSG_COPY_DONE => self.copy_finish(engine),
            // PostgreSQL has already reported a failed COPY's error, so the
            // client's CopyFail ends it without another.
            wire::FMSG_COPY_FAIL
                if self.copy.as_ref().is_some_and(|copy| copy.failed.is_some()) =>
            {
                self.copy_finish(engine)
            }
            wire::FMSG_COPY_FAIL => {
                let message = MsgIn::new(&self.recv.readable()[5..total])
                    .cstr()
                    .unwrap_or("client sent an invalid CopyFail message");
                let detail = crate::stack_format!(256, "COPY from stdin failed: {message}");
                let extended = self.copy.as_ref().expect("in copy-in mode").extended;
                engine.copy_abort(&mut self.txn, &self.guc);
                self.copy_transition_scratch.clear();
                self.sqlprep.clear_request_type_inputs();
                self.copy = None;
                self.copy_buf.clear();
                engine.finish_backend_statement(&self.txn, self.id);
                let mut responder = output(&mut self.send, &mut self.overflow);
                let sent = responder.error(sqlstate::QUERY_CANCELED, detail.as_str());
                if extended {
                    self.phase = Phase::SkipToSync;
                }
                let sent = if extended {
                    sent
                } else {
                    sent.and_then(|()| responder.ready_for_query(self.txn.status_byte()))
                };
                if sent.is_err() {
                    Step::Close
                } else {
                    Step::Continue
                }
            }
            wire::FMSG_TERMINATE => Step::Close,
            // Flush and Sync during copy-in are ignored, as PostgreSQL does.
            wire::FMSG_SYNC | wire::FMSG_FLUSH => Step::Continue,
            _ => {
                let extended = self.copy.as_ref().expect("in copy-in mode").extended;
                engine.copy_abort(&mut self.txn, &self.guc);
                self.copy_transition_scratch.clear();
                self.sqlprep.clear_request_type_inputs();
                self.copy = None;
                self.copy_buf.clear();
                let mut responder = output(&mut self.send, &mut self.overflow);
                let sent = responder.error(
                    sqlstate::PROTOCOL_VIOLATION,
                    "unexpected message type during COPY from stdin",
                );
                if extended {
                    self.phase = Phase::SkipToSync;
                }
                let sent = if extended {
                    sent
                } else {
                    sent.and_then(|()| responder.ready_for_query(self.txn.status_byte()))
                };
                if sent.is_err() {
                    Step::Close
                } else {
                    Step::Continue
                }
            }
        }
    }

    /// Frontend traffic for a refused COPY FROM STDIN: data is discarded and
    /// the end of the copy reports the refusal.
    fn process_refused_copy_message(&mut self, engine: &mut Engine, msg_type: u8) -> Step {
        match msg_type {
            wire::FMSG_COPY_DATA | wire::FMSG_SYNC | wire::FMSG_FLUSH => Step::Continue,
            wire::FMSG_TERMINATE => Step::Close,
            _ => {
                let refused = self.copy_refused.take().expect("in refused copy-in mode");
                engine.copy_abort(&mut self.txn, &self.guc);
                self.finish_lock_wait();
                if !self.txn.is_active() {
                    self.cursors.on_rollback();
                }
                engine.finish_backend_statement(&self.txn, self.id);
                let error = refused.refusal.error();
                let mut responder = output(&mut self.send, &mut self.overflow);
                let sent = responder.error(error.sqlstate, error.message.as_str());
                if refused.extended {
                    self.phase = Phase::SkipToSync;
                }
                let sent = if refused.extended {
                    sent
                } else {
                    sent.and_then(|()| responder.ready_for_query(self.txn.status_byte()))
                };
                if sent.is_err() {
                    Step::Close
                } else {
                    Step::Continue
                }
            }
        }
    }

    fn process_replication_stream_message(
        &mut self,
        engine: &mut Engine,
        msg_type: u8,
        total: usize,
    ) -> Step {
        match msg_type {
            wire::FMSG_COPY_DATA => {
                let payload = &self.recv.readable()[5..total];
                if payload.first() == Some(&b'h') {
                    return if hot_standby_feedback(payload) {
                        Step::Continue
                    } else {
                        self.fail_replication_stream(
                            engine,
                            sql_err!(
                                sqlstate::PROTOCOL_VIOLATION,
                                "malformed hot standby feedback"
                            ),
                        )
                    };
                }
                let Some(status) = standby_status_update(payload) else {
                    return self.fail_replication_stream(
                        engine,
                        sql_err!(
                            sqlstate::PROTOCOL_VIOLATION,
                            "malformed standby status update (type {:#04X}, length {})",
                            payload.first().copied().unwrap_or(0),
                            payload.len()
                        ),
                    );
                };
                let (cursor_lsn, last_sent_lsn) = self
                    .replication_stream
                    .as_ref()
                    .map(|stream| (stream.cursor_lsn, stream.last_sent_lsn))
                    .expect("active replication stream");
                if status.flush_lsn > last_sent_lsn {
                    return self.fail_replication_stream(
                        engine,
                        sql_err!(
                            sqlstate::PROTOCOL_VIOLATION,
                            "standby acknowledged LSN {:#X} beyond sent LSN {:#X}",
                            status.flush_lsn,
                            last_sent_lsn
                        ),
                    );
                }
                if status.flush_lsn > cursor_lsn {
                    let slot = self
                        .replication_stream
                        .as_ref()
                        .expect("active replication stream")
                        .slot;
                    if let Err(error) =
                        engine.advance_replication_slot(slot.as_str(), status.flush_lsn)
                    {
                        return self.fail_replication_stream(engine, error);
                    }
                    let stream = self
                        .replication_stream
                        .as_mut()
                        .expect("active replication stream");
                    stream.cursor_lsn = status.flush_lsn;
                }
                let stream = self
                    .replication_stream
                    .as_mut()
                    .expect("active replication stream");
                stream.reply_requested = status.reply_requested;
                Step::Continue
            }
            wire::FMSG_COPY_DONE => {
                if total != 5 {
                    return self.fail_replication_stream(
                        engine,
                        sql_err!(sqlstate::PROTOCOL_VIOLATION, "malformed CopyDone message"),
                    );
                }
                self.stop_replication(engine);
                let mut responder = output(&mut self.send, &mut self.overflow);
                if responder.copy_done().is_err() {
                    Step::Close
                } else {
                    self.replication_completion_pending = true;
                    Step::Continue
                }
            }
            wire::FMSG_COPY_FAIL => {
                let mut input = MsgIn::new(&self.recv.readable()[5..total]);
                let Ok(message) = input.cstr() else {
                    return self.fail_replication_stream(
                        engine,
                        sql_err!(sqlstate::PROTOCOL_VIOLATION, "malformed CopyFail message"),
                    );
                };
                if !input.done() {
                    return self.fail_replication_stream(
                        engine,
                        sql_err!(sqlstate::PROTOCOL_VIOLATION, "malformed CopyFail message"),
                    );
                }
                let detail = crate::stack_format!(
                    256,
                    "logical replication terminated by client: {message}"
                );
                self.stop_replication(engine);
                let mut responder = output(&mut self.send, &mut self.overflow);
                if responder
                    .error(sqlstate::QUERY_CANCELED, detail.as_str())
                    .and_then(|()| responder.ready_for_query(self.txn.status_byte()))
                    .is_err()
                {
                    Step::Close
                } else {
                    Step::Continue
                }
            }
            wire::FMSG_FLUSH => Step::Continue,
            wire::FMSG_TERMINATE => Step::Close,
            _ => self.fail_replication_stream(
                engine,
                sql_err!(
                    sqlstate::PROTOCOL_VIOLATION,
                    "unexpected message type during logical replication"
                ),
            ),
        }
    }

    /// Emits at most one complete transaction each reactor turn. A full send
    /// buffer leaves the durable cursor unchanged, so reconnect/retry cannot
    /// skip a transaction.
    pub(crate) fn pump_replication(&mut self, engine: &mut Engine) -> After {
        if !self.transport_output_empty() {
            return After::Continue;
        }
        let Some(stream) = self.replication_stream.as_mut() else {
            return After::Continue;
        };
        let mark = self.send.mark();
        let mut responder = output(&mut self.send, &mut self.overflow);
        let now = Instant::now();
        match engine.emit_replication_transaction_for_origin(
            stream.scan_lsn,
            crate::sql::ReplicationEmission {
                publications: self.replication_publications.as_slice(),
                binary: stream.options.binary,
                messages: stream.options.messages,
                origin: stream.options.origin,
                protocol: stream.options.proto_version,
            },
            &mut self.copy_buf,
            &mut responder,
        ) {
            Ok(Some((lsn, emitted))) => {
                stream.scan_lsn = lsn;
                stream.scan_more = true;
                if emitted {
                    stream.last_sent_lsn = lsn;
                    stream.last_message_at = now;
                    engine.record_replication_slot_transaction(
                        stream.slot.as_str(),
                        lsn,
                        self.send.len().saturating_sub(mark),
                    );
                }
                After::Continue
            }
            Ok(None) => {
                stream.scan_more = false;
                if !stream.reply_requested
                    && now.duration_since(stream.last_message_at) < REPLICATION_KEEPALIVE_INTERVAL
                {
                    return After::Continue;
                }
                let (_, wal_end) = engine.replication_identity();
                if responder
                    .copy_data(&|message| {
                        message.u8(b'k');
                        message.i64(wal_end as i64);
                        message.i64(crate::sql::datetime::now_micros());
                        message.u8(u8::from(stream.reply_requested));
                    })
                    .is_err()
                {
                    self.send.truncate_to(mark);
                    return After::Close;
                }
                stream.last_sent_lsn = stream.last_sent_lsn.max(wal_end);
                stream.last_message_at = now;
                stream.reply_requested = false;
                After::Continue
            }
            Err(error) => {
                self.send.truncate_to(mark);
                self.start_termination();
                if output(&mut self.send, &mut self.overflow)
                    .error(error.sqlstate, error.message.as_str())
                    .is_ok()
                {
                    After::Continue
                } else {
                    After::Close
                }
            }
        }
    }

    pub(crate) fn stop_replication(&mut self, engine: &mut Engine) {
        if let Some(stream) = self.replication_stream.take() {
            engine.deactivate_replication_slot(stream.slot.as_str());
        }
        self.replication_publications.clear();
    }

    fn fail_replication_stream(&mut self, engine: &mut Engine, error: SqlError) -> Step {
        self.stop_replication(engine);
        self.start_termination();
        if output(&mut self.send, &mut self.overflow)
            .error(error.sqlstate, error.message.as_str())
            .is_ok()
        {
            Step::Continue
        } else {
            Step::Close
        }
    }

    /// A filtered transaction schedules the next scan even if no socket
    /// event will arrive. Buffered output waits for socket write readiness.
    pub(crate) fn replication_poll_remaining(&self) -> Option<Duration> {
        let stream = self.replication_stream.as_ref()?;
        if !self.transport_output_empty() {
            return None;
        }
        if stream.scan_more || stream.reply_requested {
            return Some(Duration::ZERO);
        }
        Some(
            REPLICATION_KEEPALIVE_INTERVAL
                .saturating_sub(Instant::now().duration_since(stream.last_message_at)),
        )
    }

    fn copy_data_chunk(&mut self, engine: &mut Engine, total: usize) -> Step {
        loop {
            let copy = self.copy.as_mut().expect("in copy-in mode");
            if copy.failed.is_some() {
                self.copy_buf.clear();
                copy.data_offset = 0;
                return Step::Continue;
            }
            if copy.rows_this_turn >= crate::sql::ROWS_PER_WORKER_TURN {
                self.park(crate::sql::StatementWait::WorkerTurn, 0);
                engine.park_backend_statement(self.id, self.parked_wait);
                return Step::Parked;
            }
            // A frame can hold many rows, and a row can straddle frames.
            // Keep the frame in recv while its successive windows are read.
            if !copy.waiting {
                let start = 5 + copy.data_offset;
                let bytes = (total - start).min(self.copy_buf.capacity() - self.copy_buf.len());
                assert!(
                    self.copy_buf
                        .append(&self.recv.readable()[start..start + bytes]),
                    "COPY input window fits its buffer"
                );
                copy.data_offset += bytes;
            }
            let step = if copy.setup.fmt.binary {
                self.copy_binary_chunk(engine)
            } else {
                self.copy_text_chunk(engine)
            };
            if !matches!(step, Step::Continue) {
                return step;
            }
            let copy = self.copy.as_mut().expect("in copy-in mode");
            if copy.data_offset == total - 5
                && (copy.rows_this_turn < crate::sql::ROWS_PER_WORKER_TURN
                    || self.copy_buf.is_empty())
            {
                copy.data_offset = 0;
                return Step::Continue;
            }
        }
    }

    fn copy_text_chunk(&mut self, engine: &mut Engine) -> Step {
        let lock_timeout_expired = self.lock_timeout_expired();
        let copy = self.copy.as_mut().expect("in copy-in mode");
        let csv = copy.setup.fmt.csv;
        let (quote, escape) = (copy.setup.fmt.quote, copy.setup.fmt.escape);
        while copy.rows_this_turn < crate::sql::ROWS_PER_WORKER_TURN {
            // A CSV row can carry a newline inside a quoted field, so its end is
            // found quote-aware, not at the first newline.
            let readable = self.copy_buf.readable();
            let line_end = if csv {
                crate::sql::copy::csv_row_len(readable, quote, escape)
            } else {
                readable.iter().position(|&b| b == b'\n')
            };
            let Some(line_end) = line_end else {
                // No complete row; if the buffer is full without one, the row
                // cannot ever complete.
                if self.copy_buf.len() == self.copy_buf.capacity() && copy.failed.is_none() {
                    copy.failed = Some(crate::sql_err!(
                        sqlstate::PROGRAM_LIMIT_EXCEEDED,
                        "COPY row exceeds copy_line_bytes ({})",
                        self.copy_buf.capacity()
                    ));
                }
                return Step::Continue;
            };
            // A resumed row keeps the sequence values its statement arena
            // retains for replay.
            if copy.waiting {
                self.arena.recycle_front();
            } else {
                self.arena.reset();
            }
            {
                let line = &self.copy_buf.readable()[..line_end];
                if copy.header_pending {
                    copy.line = copy.line.saturating_add(1);
                    let frame = crate::sql::error_context::CopyFrame::new(copy.line, false);
                    if matches!(copy.setup.fmt.header, crate::sql::ast::CopyHeader::Match)
                        && let Err(error) =
                            engine.copy_match_header(&copy.setup, line, &frame, &self.arena)
                    {
                        fail_copy(copy, &mut self.copy_error_context, error);
                    }
                    copy.header_pending = false;
                } else if copy.end_seen || copy.failed.is_some() {
                    // Draining: data after the end marker or an error is read
                    // and dropped, never stored.
                } else if crate::sql::copy::is_end_marker(line) {
                    copy.end_seen = true;
                } else {
                    let attempt = crate::sql::StreamedAttempt::after(
                        core::mem::take(&mut copy.waiting),
                        lock_timeout_expired,
                    );
                    let resumed = attempt != crate::sql::StreamedAttempt::First;
                    if !resumed {
                        copy.line = copy.line.saturating_add(1).saturating_add(if csv {
                            crate::sql::copy::csv_quoted_newlines(line, quote, escape)
                        } else {
                            0
                        });
                    }
                    let frame = crate::sql::error_context::CopyFrame::new(copy.line, false);
                    let (outcome, conversion) = {
                        let mut responder = output(&mut self.send, &mut self.overflow);
                        let outcome = engine.copy_row_line(
                            &copy.setup,
                            line,
                            &frame,
                            crate::sql::CopyRowContext::new(
                                &mut self.txn,
                                &self.guc,
                                &mut self.cursors,
                                &mut self.sqlprep,
                                &self.arena,
                                &mut responder,
                                &mut self.copy_transition_scratch,
                                attempt,
                            ),
                        );
                        (outcome, frame.conversion())
                    };
                    match outcome {
                        Ok(crate::sql::exec::CopyRowOutcome::Stored) => copy.count += 1,
                        Ok(crate::sql::exec::CopyRowOutcome::Filtered) => {}
                        Err(error) if is_engine_wait(&error) => {
                            copy.waiting = true;
                            return self.park_copy(engine, &error);
                        }
                        Err(error) => record_copy_input_error(
                            &mut self.send,
                            copy,
                            &mut self.copy_error_context,
                            error,
                            conversion,
                        ),
                    }
                    if resumed {
                        // The row's wait, and its lock_timeout, are over.
                        self.parked_deadline = None;
                    }
                }
            }
            self.copy_buf.consume(line_end + 1);
            copy.rows_this_turn += 1;
        }
        Step::Continue
    }

    /// Parks a COPY whose row or end waits; its message runs it again.
    fn park_copy(&mut self, engine: &mut Engine, error: &SqlError) -> Step {
        let wait = crate::sql::StatementWait::of_internal(error.sqlstate);
        self.park(wait, engine.statement_wait_generation(wait));
        engine.park_backend_statement(self.id, self.parked_wait);
        Step::Parked
    }

    /// COPY FROM BINARY: consume the file header once, then decode each
    /// length-framed row until the -1 trailer. A row spanning several CopyData
    /// chunks is assembled in `copy_buf` before it is decoded.
    fn copy_binary_chunk(&mut self, engine: &mut Engine) -> Step {
        use crate::sql::copy::{BinaryFrame, BinaryHeader, binary_frame, binary_header};
        let lock_timeout_expired = self.lock_timeout_expired();
        let copy = self.copy.as_mut().expect("in copy-in mode");
        if copy.binary_header_pending {
            match binary_header(self.copy_buf.readable()) {
                BinaryHeader::Incomplete => {
                    if self.copy_buf.len() == self.copy_buf.capacity() && copy.failed.is_none() {
                        copy.failed = Some(crate::sql_err!(
                            sqlstate::BAD_COPY_FILE_FORMAT,
                            "COPY binary header exceeds the buffer"
                        ));
                    }
                    return Step::Continue;
                }
                BinaryHeader::Bad => {
                    if copy.failed.is_none() {
                        copy.failed = Some(crate::sql_err!(
                            sqlstate::BAD_COPY_FILE_FORMAT,
                            "COPY file signature not recognized"
                        ));
                    }
                    copy.binary_header_pending = false;
                    self.copy_buf.clear();
                    return Step::Continue;
                }
                BinaryHeader::Done(len) => {
                    copy.binary_header_pending = false;
                    self.copy_buf.consume(len);
                }
            }
        }
        while copy.rows_this_turn < crate::sql::ROWS_PER_WORKER_TURN {
            match binary_frame(self.copy_buf.readable()) {
                BinaryFrame::Incomplete => {
                    if self.copy_buf.len() == self.copy_buf.capacity() && copy.failed.is_none() {
                        copy.failed = Some(crate::sql_err!(
                            sqlstate::PROGRAM_LIMIT_EXCEEDED,
                            "COPY binary row exceeds copy_line_bytes ({})",
                            self.copy_buf.capacity()
                        ));
                    }
                    return Step::Continue;
                }
                BinaryFrame::Bad => {
                    if copy.failed.is_none() {
                        copy.failed = Some(crate::sql_err!(
                            sqlstate::BAD_COPY_FILE_FORMAT,
                            "malformed COPY binary field length"
                        ));
                    }
                    self.copy_buf.clear();
                    return Step::Continue;
                }
                BinaryFrame::Trailer => {
                    copy.end_seen = true;
                    self.copy_buf.consume(2);
                    copy.rows_this_turn += 1;
                }
                BinaryFrame::Row(len) => {
                    if copy.waiting {
                        self.arena.recycle_front();
                    } else {
                        self.arena.reset();
                    }
                    if !copy.end_seen && copy.failed.is_none() {
                        let attempt = crate::sql::StreamedAttempt::after(
                            core::mem::take(&mut copy.waiting),
                            lock_timeout_expired,
                        );
                        let resumed = attempt != crate::sql::StreamedAttempt::First;
                        if !resumed {
                            copy.line = copy.line.saturating_add(1);
                        }
                        let row = &self.copy_buf.readable()[..len];
                        let frame = crate::sql::error_context::CopyFrame::new(copy.line, true);
                        let outcome = {
                            let mut responder = output(&mut self.send, &mut self.overflow);
                            engine.copy_row_binary(
                                &copy.setup,
                                row,
                                &frame,
                                crate::sql::CopyRowContext::new(
                                    &mut self.txn,
                                    &self.guc,
                                    &mut self.cursors,
                                    &mut self.sqlprep,
                                    &self.arena,
                                    &mut responder,
                                    &mut self.copy_transition_scratch,
                                    attempt,
                                ),
                            )
                        };
                        match outcome {
                            Ok(crate::sql::exec::CopyRowOutcome::Stored) => copy.count += 1,
                            Ok(crate::sql::exec::CopyRowOutcome::Filtered) => {}
                            Err(error) if is_engine_wait(&error) => {
                                copy.waiting = true;
                                return self.park_copy(engine, &error);
                            }
                            Err(e) => fail_copy(copy, &mut self.copy_error_context, e),
                        }
                        if resumed {
                            // The row's wait, and its lock_timeout, are over.
                            self.parked_deadline = None;
                        }
                    }
                    self.copy_buf.consume(len);
                    copy.rows_this_turn += 1;
                }
            }
        }
        Step::Continue
    }

    fn copy_finish(&mut self, engine: &mut Engine) -> Step {
        let copy = self.copy.as_ref().expect("in copy-in mode");
        // The last buffered line may write a row before this message commits.
        if crate::sql::step_gate::in_shared_step()
            && !copy.extended
            && self.txn.is_implicit()
            && self.txn.isolation == crate::sql::ast::TransactionIsolation::Serializable
        {
            return self.park_copy(engine, &SqlError::exclusive_step_wait());
        }
        let lock_timeout_expired = self.lock_timeout_expired();
        if let Err(error) =
            engine.check_cancellable_commit_wait(&mut self.txn, &self.guc, lock_timeout_expired)
        {
            self.cursors.on_rollback();
            self.copy.as_mut().expect("in copy-in mode").failed = Some(error);
        }
        // Binary rows are fully consumed as they complete in copy_binary_chunk;
        // any leftover at CopyDone is a truncated stream, but the count already
        // reflects the rows that landed, so nothing more is decoded here.
        let binary = self
            .copy
            .as_ref()
            .expect("in copy-in mode")
            .setup
            .fmt
            .binary;
        let ending = self
            .copy
            .as_ref()
            .is_some_and(|copy| copy.waiting && self.copy_buf.is_empty());
        // A final line without a trailing newline is still a line (text/CSV).
        if !binary && !self.copy_buf.is_empty() {
            let copy = self.copy.as_mut().expect("in copy-in mode");
            if copy.waiting {
                self.arena.recycle_front();
            } else {
                self.arena.reset();
            }
            let line = self.copy_buf.readable();
            if copy.header_pending {
                copy.line = copy.line.saturating_add(1);
                let frame = crate::sql::error_context::CopyFrame::new(copy.line, false);
                if matches!(copy.setup.fmt.header, crate::sql::ast::CopyHeader::Match)
                    && let Err(error) =
                        engine.copy_match_header(&copy.setup, line, &frame, &self.arena)
                {
                    fail_copy(copy, &mut self.copy_error_context, error);
                }
                copy.header_pending = false;
            } else if !copy.end_seen
                && copy.failed.is_none()
                && !crate::sql::copy::is_end_marker(line)
            {
                let attempt = crate::sql::StreamedAttempt::after(
                    core::mem::take(&mut copy.waiting),
                    lock_timeout_expired,
                );
                let resumed = attempt != crate::sql::StreamedAttempt::First;
                if !resumed {
                    copy.line = copy.line.saturating_add(1);
                }
                let frame = crate::sql::error_context::CopyFrame::new(copy.line, false);
                let (outcome, conversion) = {
                    let mut responder = output(&mut self.send, &mut self.overflow);
                    let outcome = engine.copy_row_line(
                        &copy.setup,
                        line,
                        &frame,
                        crate::sql::CopyRowContext::new(
                            &mut self.txn,
                            &self.guc,
                            &mut self.cursors,
                            &mut self.sqlprep,
                            &self.arena,
                            &mut responder,
                            &mut self.copy_transition_scratch,
                            attempt,
                        ),
                    );
                    (outcome, frame.conversion())
                };
                match outcome {
                    Ok(crate::sql::exec::CopyRowOutcome::Stored) => copy.count += 1,
                    Ok(crate::sql::exec::CopyRowOutcome::Filtered) => {}
                    Err(error) if is_engine_wait(&error) => {
                        copy.waiting = true;
                        return self.park_copy(engine, &error);
                    }
                    Err(error) => record_copy_input_error(
                        &mut self.send,
                        copy,
                        &mut self.copy_error_context,
                        error,
                        conversion,
                    ),
                }
                if resumed {
                    // The row's wait, and its lock_timeout, are over.
                    self.parked_deadline = None;
                }
            }
            self.copy_buf.clear();
        }
        // The end of the data waited before; it runs again, resumed.
        if ending {
            self.arena.recycle_front();
        } else {
            self.arena.reset();
        }
        let mut copy = self.copy.take().expect("in copy-in mode");
        copy.waiting = false;
        let extended = copy.extended;
        let outcome = match copy.failed.take() {
            Some(e) => {
                if self.txn.is_active() {
                    engine.copy_abort(&mut self.txn, &self.guc);
                }
                Err(e)
            }
            None => {
                let mut responder = output(&mut self.send, &mut self.overflow);
                engine
                    .copy_finish(
                        &copy.setup,
                        &mut self.txn,
                        &self.guc,
                        crate::sql::CursorCommitContext {
                            cursors: &mut self.cursors,
                            plans: &mut self.sqlprep,
                            arena: &self.arena,
                        },
                        &mut responder,
                        &mut self.copy_transition_scratch,
                        if extended {
                            crate::sql::CopyFinishMode::Statement { rows: copy.count }
                        } else {
                            crate::sql::CopyFinishMode::ImplicitTransaction { rows: copy.count }
                        },
                        crate::sql::StreamedAttempt::after(ending, lock_timeout_expired),
                    )
                    .map(|()| copy.count)
            }
        };
        if let Err(error) = &outcome
            && is_engine_wait(error)
            && self.txn.commit_pending()
        {
            let wait = if self.txn.staged_commit().is_some() {
                crate::sql::StatementWait::ObjectIo
            } else {
                crate::sql::StatementWait::of_internal(error.sqlstate)
            };
            copy.waiting = true;
            self.copy = Some(copy);
            self.park(wait, engine.statement_wait_generation(wait));
            engine.park_backend_statement(self.id, self.parked_wait);
            return Step::Parked;
        }
        // A trigger at the end of the data waited and rolled back to its
        // start: the end runs again.
        if let Err(error) = &outcome
            && is_engine_wait(error)
            && self.txn.is_active()
        {
            copy.waiting = true;
            self.copy = Some(copy);
            return self.park_copy(engine, error);
        }
        self.copy_transition_scratch.clear();
        // The routine input plans the COPY's rows prepared end with it.
        self.sqlprep.clear_request_type_inputs();
        self.finish_lock_wait();
        let failed = outcome.is_err();
        if failed && !self.txn.is_active() {
            self.cursors.on_rollback();
        }
        engine.finish_backend_statement(&self.txn, self.id);
        let mut responder = output(&mut self.send, &mut self.overflow);
        let sent = match outcome {
            Ok(count) => {
                if copy.ignored > 0
                    && !matches!(
                        copy.setup.log_verbosity,
                        crate::sql::ast::CopyLogVerbosity::Silent
                    )
                {
                    responder
                        .notice(
                            sqlstate::SUCCESSFUL_COMPLETION,
                            if copy.ignored == 1 {
                                crate::stack_format!(
                                    96,
                                    "{} row was skipped due to data type incompatibility",
                                    copy.ignored
                                )
                            } else {
                                crate::stack_format!(
                                    96,
                                    "{} rows were skipped due to data type incompatibility",
                                    copy.ignored
                                )
                            }
                            .as_str(),
                        )
                        .and_then(|()| {
                            responder
                                .command_complete(crate::stack_format!(32, "COPY {count}").as_str())
                        })
                } else {
                    responder.command_complete(crate::stack_format!(32, "COPY {count}").as_str())
                }
            }
            Err(e) => {
                if let Ok(context) = core::str::from_utf8(self.copy_error_context.readable())
                    && !context.is_empty()
                {
                    crate::sql::error_context::restore(&e, context, None);
                }
                self.copy_error_context.clear();
                if let Some(diagnostic) = copy.failed_diagnostic.take() {
                    crate::sql::eval::stash_full_diagnostic(diagnostic);
                }
                responder.error(e.sqlstate, e.message.as_str())
            }
        };
        if extended && failed {
            self.phase = Phase::SkipToSync;
        }
        let sent = if extended {
            sent
        } else {
            sent.and_then(|()| responder.ready_for_query(self.txn.status_byte()))
        };
        if sent.is_err() {
            Step::Close
        } else {
            Step::Continue
        }
    }

    fn handle_parse(&mut self, engine: &mut Engine, total: usize) -> Step {
        let payload = &self.recv.readable()[5..total];
        let parse = || -> Result<(&str, &str, usize, &[u8]), wire::Malformed> {
            let mut m = MsgIn::new(payload);
            let name = m.cstr()?;
            let query = m.cstr()?;
            let n_types = usize::from(m.u16()?);
            let oid_bytes = m.take(n_types.checked_mul(4).ok_or(wire::Malformed)?)?;
            if !m.done() {
                return Err(wire::Malformed);
            }
            Ok((name, query, n_types, oid_bytes))
        };
        let Ok((name, query, n_types, param_oid_bytes)) = parse() else {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                sqlstate::PROTOCOL_VIOLATION,
                "malformed Parse message",
            );
        };

        // PostgreSQL drops the unnamed statement before parsing its successor.
        if name.is_empty() {
            self.sqlprep.remove("");
        }
        // Validate now so Parse errors surface at Parse, like PostgreSQL.
        if self.sqlprep.request_input_waiting()
            || self.guc.seq_session().retains_statement_effects()
        {
            self.arena.recycle_front();
        } else {
            self.arena.reset();
        }
        crate::sql::eval::begin_statement_analysis();
        let (n_params, statement_kind) = {
            let mut parser = match Parser::new(query, &self.arena) {
                Ok(p) => p,
                Err(e) => return ext_parse_err(&mut self.send, &mut self.phase, &e, query),
            };
            let first = match parser.next_stmt() {
                Ok(first) => first,
                Err(e) => return ext_parse_err(&mut self.send, &mut self.phase, &e, query),
            };
            let statement_kind = first.as_ref().map_or(
                crate::sql::ProtocolStatement::Utility,
                crate::sql::ProtocolStatement::for_statement,
            );
            // PostgreSQL parses the whole string before counting commands, so
            // a later syntax error wins over the multiple-command error.
            let mut statements = usize::from(first.is_some());
            loop {
                match parser.next_stmt() {
                    Ok(None) => break,
                    Ok(Some(_)) => statements += 1,
                    Err(e) => {
                        return ext_parse_err(&mut self.send, &mut self.phase, &e, query);
                    }
                }
            }
            if statements > 1 {
                return ext_err(
                    &mut self.send,
                    &mut self.phase,
                    sqlstate::SYNTAX_ERROR,
                    "cannot insert multiple commands into a prepared statement",
                );
            }
            // A declared type beyond the highest `$n` the text uses still
            // declares a parameter, as PostgreSQL's Parse keeps it.
            ((parser.max_param() as usize).max(n_types), statement_kind)
        };
        if n_params > MAX_BIND_PARAMS {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                crate::sql::eval::sqlstate::PROGRAM_LIMIT_EXCEEDED,
                crate::stack_format!(96, "too many parameters (the limit is {})", MAX_BIND_PARAMS)
                    .as_str(),
            );
        }
        if let Err(error) =
            engine.begin_extended_parse(&mut self.txn, &self.guc, self.id, statement_kind)
        {
            // Its snapshot waits for a commit that is installing.
            if let Some(parked) = self.park_engine_wait(engine, &error) {
                return parked;
            }
            if self.txn.is_explicit() {
                self.txn.failed = true;
            } else {
                engine.rollback_txn(&mut self.txn, &self.guc);
                self.cursors.on_rollback();
            }
            return self.extended_engine_error(engine, error);
        }

        if SqlName::parse(name).is_err() {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                "42622",
                "statement name too long",
            );
        }
        let lock_timeout_expired = self.lock_timeout_expired();
        let bound_inputs = {
            let mut responder = output(&mut self.send, &mut self.overflow);
            engine.admit_type_input_source(
                crate::sql::type_inputs::Source::RootCommand { statement: 0 },
                query,
                &self.arena,
                &mut self.txn,
                &mut self.sqlprep,
                &mut self.cursors,
                &self.guc,
                &mut responder,
                self.id,
                lock_timeout_expired,
                crate::sql::StatementTimeoutEntry::Nested,
            )
        };
        let bound_inputs = match bound_inputs {
            Ok(Ok(inputs)) => inputs.encoded,
            Ok(Err(error)) => {
                if let Some(parked) = self.park_engine_wait(engine, &error) {
                    return parked;
                }
                self.sqlprep.clear_request_type_inputs();
                if self.txn.is_explicit() {
                    self.txn.failed = true;
                } else {
                    engine.rollback_txn(&mut self.txn, &self.guc);
                    self.cursors.on_rollback();
                }
                return self.extended_engine_error(engine, error);
            }
            Err(WireFull) => return Step::Close,
        };
        // PostgreSQL fixes every parameter type at Parse and reports one it
        // cannot determine (`42P18`) there; Bind and Describe reuse the types.
        // Its parse analysis then converts the statement's literals.
        let mut result_types = [0i32; crate::sql::exec::MAX_PROJ];
        let stored = engine
            .infer_param_types(
                query,
                &self.arena,
                &self.txn,
                n_params,
                param_oid_bytes,
                crate::sql::type_inputs::BoundInputs::Admitted(bound_inputs),
            )
            .and_then(|oids| {
                let (inputs, results) = engine.analyze_protocol_statement(
                    query,
                    &self.arena,
                    &self.txn,
                    &self.cursors,
                    &self.guc,
                    oids,
                    bound_inputs,
                    &mut result_types,
                )?;
                self.sqlprep.store(crate::sql::prep::NewPrepared {
                    name,
                    origin: crate::sql::prep::PreparedOrigin::Protocol,
                    source: query,
                    text: query,
                    parameter_types: oids,
                    result_types: results.map(|count| &result_types[..count]),
                    inputs,
                    kind: statement_kind,
                })
            });
        if let Err(error) = stored {
            if let Some(parked) = self.park_engine_wait(engine, &error) {
                return parked;
            }
            self.sqlprep.clear_request_type_inputs();
            if self.txn.is_explicit() {
                self.txn.failed = true;
            } else {
                engine.rollback_txn(&mut self.txn, &self.guc);
                self.cursors.on_rollback();
            }
            return self.extended_engine_error(engine, error);
        }
        self.sqlprep.clear_request_type_inputs();
        self.release_closed_statement_plans();
        self.finish_lock_wait();

        let mut responder = output(&mut self.send, &mut self.overflow);
        match responder.parse_complete() {
            Ok(()) => Step::Continue,
            Err(WireFull) => Step::Close,
        }
    }

    /// Ends an extended-protocol message (Parse, Bind, Describe, Execute)
    /// with an engine error, or parks it on an engine wait (a row lock, an
    /// installing commit, an object read): the retained message runs again
    /// when the wait ends, and the client never sees the wait. It is the
    /// one way these messages report an engine error.
    fn extended_engine_error(&mut self, engine: &mut Engine, error: SqlError) -> Step {
        if let Some(parked) = self.park_engine_wait(engine, &error) {
            return parked;
        }
        let mut responder = Responder::new(&mut self.send);
        if responder
            .error(error.sqlstate, error.message.as_str())
            .is_err()
        {
            return Step::Close;
        }
        self.phase = Phase::SkipToSync;
        Step::Continue
    }

    /// Parks the message being processed when `error` is an engine wait,
    /// before anything undoes the work the message runs again.
    fn park_engine_wait(&mut self, engine: &mut Engine, error: &SqlError) -> Option<Step> {
        if !is_engine_wait(error) {
            return None;
        }
        let wait = crate::sql::StatementWait::of_internal(error.sqlstate);
        self.park(wait, engine.statement_wait_generation(wait));
        engine.park_backend_statement(self.id, self.parked_wait);
        Some(Step::Parked)
    }

    fn handle_bind(&mut self, engine: &mut Engine, total: usize) -> Step {
        enum BindProblem {
            Malformed,
            UnsupportedFormat,
            TooManyResultCols,
        }
        type BindParts<'a> = (&'a str, &'a str, usize, &'a [u8], ResultFmt);
        let payload = &self.recv.readable()[5..total];
        let parse = || -> Result<BindParts<'_>, BindProblem> {
            let mut m = MsgIn::new(payload);
            let portal = m.cstr().map_err(|_| BindProblem::Malformed)?;
            let statement = m.cstr().map_err(|_| BindProblem::Malformed)?;
            let parameters_start = payload.len() - m.remaining();
            let n_fmt = usize::from(m.u16().map_err(|_| BindProblem::Malformed)?);
            let format_bytes = m
                .take(n_fmt.checked_mul(2).ok_or(BindProblem::Malformed)?)
                .map_err(|_| BindProblem::Malformed)?;
            for code in format_bytes.as_chunks::<2>().0 {
                match i16::from_be_bytes(*code) {
                    0 | 1 => {}
                    _ => return Err(BindProblem::UnsupportedFormat),
                }
            }
            let n_params = usize::from(m.u16().map_err(|_| BindProblem::Malformed)?);
            if n_fmt != 0 && n_fmt != 1 && n_fmt != n_params {
                return Err(BindProblem::Malformed);
            }
            for _ in 0..n_params {
                let len = m.i32().map_err(|_| BindProblem::Malformed)?;
                if len < -1 {
                    return Err(BindProblem::Malformed);
                }
                if len >= 0 {
                    m.take(len as usize).map_err(|_| BindProblem::Malformed)?;
                }
            }
            let parameters_end = payload.len() - m.remaining();
            let n_rfmt = usize::from(m.u16().map_err(|_| BindProblem::Malformed)?);
            if n_rfmt > MAX_RESULT_COLS {
                return Err(BindProblem::TooManyResultCols);
            }
            let mut rcodes = [false; MAX_RESULT_COLS];
            for slot in rcodes.iter_mut().take(n_rfmt) {
                let binary = match m.i16().map_err(|_| BindProblem::Malformed)? {
                    0 => false,
                    1 => true,
                    _ => return Err(BindProblem::UnsupportedFormat),
                };
                *slot = binary;
            }
            let result_formats = ResultFmt::new(rcodes, n_rfmt as u16);
            if !m.done() {
                return Err(BindProblem::Malformed);
            }
            Ok((
                portal,
                statement,
                n_params,
                &payload[parameters_start..parameters_end],
                result_formats,
            ))
        };
        let (portal_name, stmt_name, n_params, parameter_data, result_formats) = match parse() {
            Ok(x) => x,
            Err(BindProblem::Malformed) => {
                return ext_err(
                    &mut self.send,
                    &mut self.phase,
                    sqlstate::PROTOCOL_VIOLATION,
                    "malformed Bind message",
                );
            }
            Err(BindProblem::UnsupportedFormat) => {
                return ext_err(
                    &mut self.send,
                    &mut self.phase,
                    sqlstate::PROTOCOL_VIOLATION,
                    "unsupported Bind format code",
                );
            }
            Err(BindProblem::TooManyResultCols) => {
                return ext_err(
                    &mut self.send,
                    &mut self.phase,
                    crate::sql::eval::sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "too many result columns requested in binary format",
                );
            }
        };

        let Some(stmt_slot) = self.sqlprep.find(stmt_name) else {
            return ext_sql_err(
                &mut self.send,
                &mut self.phase,
                &crate::sql::prep::missing(stmt_name),
            );
        };
        let required = self.sqlprep.statement(stmt_slot).parameter_count();
        if n_params != required {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                sqlstate::PROTOCOL_VIOLATION,
                crate::stack_format!(
                    160,
                    "bind message supplies {n_params} parameters, but prepared statement \"{stmt_name}\" requires {required}"
                )
                .as_str(),
            );
        }
        if self.pending_bind.is_some() || self.guc.seq_session().retains_statement_effects() {
            self.arena.recycle_front();
        } else {
            self.arena.reset();
        }
        let timeout = self.lock_timeout_expired();
        let resumed = self.parked;
        let mut snapshot = match engine.begin_extended_bind(
            &mut self.txn,
            &self.guc,
            self.id,
            timeout,
            self.sqlprep.statement(stmt_slot).kind,
            n_params != 0,
        ) {
            Ok(snapshot) => snapshot,
            Err(error) => return self.extended_engine_error(engine, error),
        };
        if !result_formats.matches_column_count(1) || result_formats.any_binary() {
            // A per-column result-format list needs the query's described
            // shape. Probe that same typed boundary before a portal exists,
            // discard its provisional response, and retain only a valid
            // format state for execution.
            let prepared = self.sqlprep.statement(stmt_slot);
            let text = prepared.text;
            let param_oids = match engine.infer_param_types(
                text,
                &self.arena,
                &self.txn,
                n_params,
                prepared.parameter_oid_bytes(),
                prepared.inputs,
            ) {
                Ok(oids) => oids,
                Err(error) => return self.extended_engine_error(engine, error),
            };
            let mark = self.send.mark();
            let described = {
                let mut responder = Responder::for_describe(&mut self.send, result_formats);
                crate::sql::exec::with_bound_parameter_types(param_oids, || {
                    engine.describe(
                        text,
                        &self.arena,
                        &self.txn,
                        Some(&self.cursors),
                        &self.guc,
                        &mut responder,
                        prepared.inputs,
                    )
                })
            };
            match described {
                Ok(true) => {}
                Ok(false) => {
                    self.phase = Phase::SkipToSync;
                    return Step::Continue;
                }
                Err(WireFull) => return Step::Close,
            }
            let columns = match self.send.filled_mut().get(mark..) {
                Some(message @ [wire::MSG_ROW_DESCRIPTION, _, _, _, _, high, low, ..]) => {
                    let columns = usize::from(u16::from_be_bytes([*high, *low]));
                    let payload = &message[5..];
                    let mut at = 2usize;
                    for _ in 0..columns {
                        let Some(name_len) = payload[at..].iter().position(|byte| *byte == 0)
                        else {
                            return Step::Close;
                        };
                        at += name_len + 1;
                        if at + 18 > payload.len() {
                            return Step::Close;
                        }
                        at += 18;
                    }
                    columns
                }
                Some([wire::MSG_NO_DATA, _, _, _, _]) => 0,
                _ => return Step::Close,
            };
            self.send.truncate_to(mark);
            if !result_formats.matches_column_count(columns) {
                return ext_err(
                    &mut self.send,
                    &mut self.phase,
                    sqlstate::PROTOCOL_VIOLATION,
                    crate::stack_format!(
                        96,
                        "bind message has {} result formats but query has {columns} columns",
                        result_formats.count(),
                    )
                    .as_str(),
                );
            }
        }
        let existing = self
            .portals
            .iter()
            .position(|portal| portal.active && portal.name.as_str() == portal_name);
        if !portal_name.is_empty() && existing.is_some() {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                sqlstate::DUPLICATE_CURSOR,
                crate::stack_format!(96, "cursor \"{portal_name}\" already exists").as_str(),
            );
        }
        let slot = self
            .pending_bind
            .or(existing)
            .or_else(|| self.portals.iter().position(|portal| !portal.active));
        let Some(slot) = slot else {
            return ext_err(&mut self.send, &mut self.phase, "54000", "too many portals");
        };
        let Ok(sql_name) = SqlName::parse(portal_name) else {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                "42622",
                "portal name too long",
            );
        };
        if self.pending_bind.is_none() {
            let encoded = match decode_bind_parameters(
                engine,
                self.sqlprep.statement(stmt_slot),
                parameter_data,
                &self.arena,
                &self.txn,
                self.guc.seq_session(),
            ) {
                Ok(encoded) => encoded,
                Err(error) => return self.extended_engine_error(engine, error),
            };
            // `GetCachedPlan` counts the plan Bind chooses.
            let plan_choice = self
                .sqlprep
                .choose_plan_at(stmt_slot, self.guc.plan_cache_mode());
            let portal = &mut self.portals[slot];
            portal.plan_choice = plan_choice;
            let plan = if n_params == 0 {
                self.sqlprep.statement(stmt_slot).owner
            } else {
                match self.sqlprep.reserve_plan_ids(1) {
                    Ok(plan) => crate::sql::type_input_plans::Owner::ProtocolPortal(plan),
                    Err(error) => {
                        return self.extended_engine_error(engine, error);
                    }
                }
            };
            if matches!(
                portal.plan,
                crate::sql::type_input_plans::Owner::ProtocolPortal(_)
            ) {
                self.sqlprep.routine_inputs.retire(portal.plan);
            }
            portal.plan = plan;
            portal.active = false;
            portal.params.clear();
            if !portal.params.append(encoded) {
                return ext_err(
                    &mut self.send,
                    &mut self.phase,
                    "54000",
                    "parameters exceed portal_bytes",
                );
            }
            portal.n_params = n_params as u16;
            portal.statement = stmt_slot;
            self.pending_bind = Some(slot);
        }
        let (params, param_oids) = match restore_portal_parameters(
            self.portals[slot].params.readable(),
            n_params,
            &self.arena,
        ) {
            Ok(parameters) => parameters,
            Err(error) => {
                return self.extended_engine_error(engine, error);
            }
        };
        // Planning may run statements that use the pool, so it reads the
        // statement from the arena.
        let prepared = self.sqlprep.statement(stmt_slot);
        let copied = self
            .arena
            .alloc_str(prepared.text)
            .map_err(|_| crate::sql::eval::arena_full())
            .and_then(|text| Ok((text, prepared.inputs.copy_into(&self.arena)?)));
        let (text, inputs) = match copied {
            Ok(copied) => copied,
            Err(error) => return self.extended_engine_error(engine, error),
        };
        let planned = crate::sql::type_input_plans::with_owner(self.portals[slot].plan, || {
            let mut responder = output(&mut self.send, &mut self.overflow);
            engine.admit_extended_plan(
                text,
                params,
                param_oids,
                inputs,
                &self.arena,
                &mut self.txn,
                &mut self.sqlprep,
                &mut self.cursors,
                &self.guc,
                &mut responder,
                &mut snapshot,
                resumed,
            )
        });
        match planned {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return self.extended_engine_error(engine, error),
            Err(WireFull) => return Step::Close,
        }
        self.pending_bind = None;
        if n_params == 0 {
            self.sqlprep.set_planner_ready(stmt_slot);
        }
        let portal = &mut self.portals[slot];
        portal.active = true;
        portal.name = sql_name;
        portal.statement = stmt_slot;
        portal.n_params = n_params as u16;
        portal.result_formats = result_formats;
        portal.result.clear();
        portal.execution = PortalExecution::Fresh;
        portal.completion.clear();
        portal.returned_rows = false;

        let mut responder = output(&mut self.send, &mut self.overflow);
        match responder.bind_complete() {
            Ok(()) => Step::Continue,
            Err(WireFull) => Step::Close,
        }
    }

    fn handle_describe(&mut self, engine: &mut Engine, total: usize) -> Step {
        let payload = &self.recv.readable()[5..total];
        let mut m = MsgIn::new(payload);
        let (Ok(kind), Ok(name)) = (m.u8(), m.cstr()) else {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                sqlstate::PROTOCOL_VIOLATION,
                "malformed Describe message",
            );
        };
        let mut portal_formats = ResultFmt::ALL_TEXT;
        let stmt_slot = match kind {
            b'S' => self.sqlprep.find(name),
            b'P' => {
                let protocol_portal = self
                    .portals
                    .iter()
                    .position(|p| p.active && p.name.as_str() == name)
                    .map(|i| {
                        portal_formats = self.portals[i].result_formats;
                        self.portals[i].statement
                    });
                if protocol_portal.is_none() {
                    // SQL cursors expose their declaration's text/binary format.
                    if let Some((description, formats)) = self
                        .cursors
                        .fetch_description(name, crate::pg::respond::ResultFmt::ALL_TEXT)
                    {
                        let mut responder = output(&mut self.send, &mut self.overflow);
                        return match responder.cursor_row_description(description, formats) {
                            Ok(()) => Step::Continue,
                            Err(WireFull) => Step::Close,
                        };
                    }
                }
                protocol_portal
            }
            _ => {
                return ext_err(
                    &mut self.send,
                    &mut self.phase,
                    sqlstate::PROTOCOL_VIOLATION,
                    "Describe expects 'S' or 'P'",
                );
            }
        };
        let Some(slot) = stmt_slot else {
            let error = if kind == b'S' {
                crate::sql::prep::missing(name)
            } else {
                missing_portal(name)
            };
            return ext_sql_err(&mut self.send, &mut self.phase, &error);
        };

        engine.bind_query_connection(self.id);
        if let Err(error) = engine.restore_protocol_session(&self.txn, &self.guc) {
            return self.extended_engine_error(engine, error);
        }
        self.arena.reset();
        let prepared = self.sqlprep.statement(slot);
        let text = prepared.text;
        let param_oids = match engine.infer_param_types(
            text,
            &self.arena,
            &self.txn,
            prepared.parameter_count(),
            prepared.parameter_oid_bytes(),
            prepared.inputs,
        ) {
            Ok(oids) => oids,
            Err(error) => {
                return self.extended_engine_error(engine, error);
            }
        };
        let mut responder = Responder::for_describe(&mut self.send, portal_formats);
        if kind == b'S' && responder.parameter_description(param_oids).is_err() {
            return Step::Close;
        }
        crate::sql::exec::with_bound_parameter_types(param_oids, || {
            match engine.describe(
                text,
                &self.arena,
                &self.txn,
                Some(&self.cursors),
                &self.guc,
                &mut responder,
                prepared.inputs,
            ) {
                Ok(true) => Step::Continue,
                Ok(false) => {
                    self.phase = Phase::SkipToSync;
                    Step::Continue
                }
                Err(WireFull) => Step::Close,
            }
        })
    }

    fn handle_execute(&mut self, engine: &mut Engine, total: usize) -> Step {
        let payload = &self.recv.readable()[5..total];
        let mut m = MsgIn::new(payload);
        let (Ok(name), Ok(max_rows)) = (m.cstr(), m.i32()) else {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                sqlstate::PROTOCOL_VIOLATION,
                "malformed Execute message",
            );
        };
        let Some(portal_slot) = self
            .portals
            .iter()
            .position(|p| p.active && p.name.as_str() == name)
        else {
            return ext_sql_err(&mut self.send, &mut self.phase, &missing_portal(name));
        };

        if max_rows < 0 {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                sqlstate::PROTOCOL_VIOLATION,
                "Execute message has a negative row limit",
            );
        }
        if self.portals[portal_slot].execution == PortalExecution::Complete {
            let portal = &self.portals[portal_slot];
            let mut responder = output(&mut self.send, &mut self.overflow);
            return if portal.completion.as_str().is_empty() {
                match responder.empty_query_response() {
                    Ok(()) => Step::Continue,
                    Err(WireFull) => Step::Close,
                }
            } else {
                let tag = command_tag_rows(portal.completion.as_str(), 0);
                match responder.command_complete(tag.as_str()) {
                    Ok(()) => Step::Continue,
                    Err(WireFull) => Step::Close,
                }
            };
        }

        if self.portals[portal_slot].execution == PortalExecution::Streaming {
            return self.continue_portal_stream(engine, total, portal_slot, max_rows);
        }
        let respool = self.portals[portal_slot].execution == PortalExecution::Respool;
        let need_run = respool || self.portals[portal_slot].execution == PortalExecution::Fresh;
        let mut paged =
            max_rows > 0 || self.portals[portal_slot].execution == PortalExecution::Paging;

        if need_run {
            if self.guc.seq_session().retains_statement_effects()
                || self.txn.retains_statement_progress()
            {
                self.arena.recycle_front();
            } else {
                self.arena.reset();
            }
            let lock_timeout_expired = self.lock_timeout_expired();
            let send_mark = self.output_mark();
            // Bind owns this slot even after its prepared name is closed.
            let statement = self.portals[portal_slot].statement;
            if engine.is_copy_statement(self.sqlprep.statement(statement).text, &self.arena) {
                // COPY uses CopyData framing, not DataRow/PortalSuspended.
                // Stream it even when Execute carries a nonzero max_rows.
                paged = false;
            }
            // The statement may prepare or close statements, so it runs from
            // an arena copy.
            let prepared = self.sqlprep.statement(statement);
            let copied = self
                .arena
                .alloc_str(prepared.text)
                .map_err(|_| crate::sql::eval::arena_full())
                .and_then(|text| Ok((text, prepared.inputs.copy_into(&self.arena)?)));
            let (text, inputs) = match copied {
                Ok(copied) => copied,
                Err(error) => return self.extended_engine_error(engine, error),
            };
            let portal = &mut self.portals[portal_slot];
            let (params, param_oids) = match restore_portal_parameters(
                portal.params.readable(),
                usize::from(portal.n_params),
                &self.arena,
            ) {
                Ok(parameters) => parameters,
                Err(error) => {
                    return self.extended_engine_error(engine, error);
                }
            };

            // Paged execution goes through the portal's result buffer so
            // later Execute messages can continue draining it.
            let rfmt = portal.result_formats;
            let stream_early = !engine.publication_required() || simple_query_can_stream(text);
            let stream_available = self.result_streams.free().is_some();
            let mut completion = None;
            let mut transport_failed = false;
            let plan_choice = portal.plan_choice;
            let result = crate::sql::type_input_plans::with_owner(portal.plan, || {
                crate::sql::eval::with_plan_choice(
                    plan_choice == crate::sql::prep::PlanChoice::Custom,
                    params,
                    || {
                        if paged {
                            portal.result.clear();
                            let mut responder = Responder::for_execute(&mut portal.result, rfmt)
                                .for_portal_page(stream_available)
                                .respool(respool);
                            engine.execute_extended_selected(
                                text,
                                &self.arena,
                                params,
                                param_oids,
                                &mut self.txn,
                                &mut self.sqlprep,
                                &mut self.cursors,
                                &self.guc,
                                &mut responder,
                                self.id,
                                lock_timeout_expired,
                                inputs,
                                crate::sql::StatementTimeoutEntry::Nested,
                            )
                        } else {
                            let writer =
                                match (stream_early, self.tls.as_mut(), self.stream.as_mut()) {
                                    (false, _, _) | (true, _, None) => ClientWriter::None,
                                    (true, Some(session), Some(socket)) => {
                                        ClientWriter::Tls { session, socket }
                                    }
                                    (true, None, Some(socket)) => {
                                        ClientWriter::Fd(socket.as_raw_fd())
                                    }
                                };
                            let mut responder = Responder::for_execute(&mut self.send, rfmt)
                                .with_output(
                                    OutputSink::new(
                                        &mut self.overflow,
                                        Some(engine.result_spool()),
                                        writer,
                                    )
                                    .guard_publication(engine.publication_required()),
                                )
                                .allow_promotion(stream_available)
                                .respool(respool);
                            let result = engine.execute_extended_selected(
                                text,
                                &self.arena,
                                params,
                                param_oids,
                                &mut self.txn,
                                &mut self.sqlprep,
                                &mut self.cursors,
                                &self.guc,
                                &mut responder,
                                self.id,
                                lock_timeout_expired,
                                inputs,
                                crate::sql::StatementTimeoutEntry::Nested,
                            );
                            completion = responder.completion_tag();
                            transport_failed = responder.transport_failed();
                            result
                        }
                    },
                )
            });
            if transport_failed {
                if engine.take_pending_copy().is_some()
                    | engine.take_pending_copy_refusal().is_some()
                {
                    engine.copy_abort(&mut self.txn, &self.guc);
                }
                return Step::Close;
            }
            if let Ok(crate::sql::ExtendedExecutionStatus::Blocked {
                wait: crate::sql::StatementWait::ClientOutput,
            }) = result
            {
                // The first overflow of a restartable result: reopen it as a
                // stream while its parameters are still in statement memory.
                let pending = engine
                    .take_pending_result_stream()
                    .expect("a promoted statement records its source");
                // A paged attempt stopped at its first row in its own buffer.
                let discarded = if paged {
                    portal.result.clear();
                    true
                } else {
                    truncate_connection_output(
                        &mut self.send,
                        &mut self.overflow,
                        pending.output_mark,
                    )
                };
                let opened = {
                    let mut responder = Responder::for_execute(&mut self.send, rfmt).with_output(
                        OutputSink::new(&mut self.overflow, None, ClientWriter::None).for_stream(),
                    );
                    let index = self.result_streams.free();
                    match discarded
                        .then_some(())
                        .ok_or_else(promoted_output_sent)
                        .and_then(|()| index.ok_or_else(no_free_stream))
                        .and_then(|index| {
                            engine.open_result_stream(
                                self.result_streams.get_mut(index),
                                crate::sql::cursor::StreamProtocol::Extended {
                                    portal: portal_slot,
                                },
                                paged.then_some(max_rows as u64),
                                pending.fetch,
                                pending.copy,
                                text,
                                params,
                                param_oids,
                                inputs,
                                pending.owner,
                                pending.deadline,
                                &mut self.txn,
                                &mut self.cursors,
                                &self.guc,
                                &mut responder,
                                self.id,
                            )
                        }) {
                        Ok(()) => Ok(Some(true)),
                        // Nothing of the stream was queued: run the Execute
                        // again with its output spooled.
                        Err(error) if crate::sql::stream_open_respools(&error) => {
                            if let Some(index) = index {
                                self.result_streams
                                    .get_mut(index)
                                    .release(&mut self.cursors);
                            }
                            Ok(None)
                        }
                        Err(error) => engine
                            .fail_result_stream(
                                index.map(|index| self.result_streams.get_mut(index)),
                                error,
                                &mut self.txn,
                                &mut self.cursors,
                                &self.guc,
                                &mut responder,
                            )
                            .map(|_| Some(false)),
                    }
                };
                return match opened {
                    Ok(Some(true)) => {
                        self.portals[portal_slot].execution = PortalExecution::Streaming;
                        self.continue_portal_stream(engine, total, portal_slot, max_rows)
                    }
                    Ok(Some(false)) => self.finish_failed_portal_stream(engine, portal_slot),
                    Ok(None) => {
                        self.portals[portal_slot].execution = PortalExecution::Respool;
                        self.handle_execute(engine, total)
                    }
                    Err(WireFull) => Step::Close,
                };
            }
            let pending_copy = engine.take_pending_copy();
            let pending_refusal = engine.take_pending_copy_refusal();
            if !matches!(
                result,
                Ok(crate::sql::ExtendedExecutionStatus::Blocked { .. })
            ) {
                self.sqlprep.clear_request_type_inputs();
            }
            if matches!(
                result,
                Ok(crate::sql::ExtendedExecutionStatus::Blocked { .. })
            ) {
                self.arena.recycle_front();
            } else {
                self.arena.reset();
            }
            match result {
                Ok(crate::sql::ExtendedExecutionStatus::Complete(true)) => {
                    self.finish_lock_wait();
                    if pending_copy.is_none() && pending_refusal.is_none() {
                        engine.finish_backend_statement(&self.txn, self.id);
                    }
                }
                Ok(crate::sql::ExtendedExecutionStatus::Complete(false)) => {
                    self.finish_lock_wait();
                    engine.finish_backend_statement(&self.txn, self.id);
                    if pending_copy.is_some() || pending_refusal.is_some() {
                        engine.copy_abort(&mut self.txn, &self.guc);
                        self.copy_transition_scratch.clear();
                    }
                    if paged {
                        // Forward the buffered error output.
                        let portal = &mut self.portals[portal_slot];
                        let bytes_ok = spooled_output(
                            &mut self.send,
                            &mut self.overflow,
                            engine.result_spool(),
                        )
                        .raw(portal.result.readable())
                        .is_ok();
                        portal.result.clear();
                        if !bytes_ok {
                            return Step::Close;
                        }
                    }
                    self.phase = Phase::SkipToSync;
                    return Step::Continue;
                }
                Ok(crate::sql::ExtendedExecutionStatus::Blocked { wait }) => {
                    self.park(wait, engine.statement_wait_generation(wait));
                    engine.park_backend_statement(self.id, self.parked_wait);
                    if !self.txn.retains_statement_progress() && !self.txn.commit_pending() {
                        if paged {
                            self.portals[portal_slot].result.clear();
                        } else if !self.truncate_output(send_mark) {
                            // A restart would repeat rows the client already has.
                            return if self.abort_parked(
                                engine,
                                sqlstate::FEATURE_NOT_SUPPORTED,
                                "statement cannot wait after part of its result was sent",
                            ) {
                                Step::Continue
                            } else {
                                Step::Close
                            };
                        }
                    }
                    return Step::Parked;
                }
                Err(WireFull) => {
                    if pending_copy.is_some() || pending_refusal.is_some() {
                        engine.copy_abort(&mut self.txn, &self.guc);
                        self.copy_transition_scratch.clear();
                    }
                    return Step::Close;
                }
            }
            if let Some((refusal, deadline)) = pending_refusal {
                if paged {
                    let portal = &mut self.portals[portal_slot];
                    let bytes_ok =
                        spooled_output(&mut self.send, &mut self.overflow, engine.result_spool())
                            .raw(portal.result.readable())
                            .is_ok();
                    portal.result.clear();
                    if !bytes_ok {
                        engine.copy_abort(&mut self.txn, &self.guc);
                        return Step::Close;
                    }
                }
                self.copy_refused = Some(RefusedCopy {
                    refusal,
                    deadline,
                    extended: true,
                });
                self.copy_buf.clear();
                return Step::Continue;
            }
            if let Some((setup, deadline)) = pending_copy {
                if paged {
                    let portal = &mut self.portals[portal_slot];
                    let bytes_ok =
                        spooled_output(&mut self.send, &mut self.overflow, engine.result_spool())
                            .raw(portal.result.readable())
                            .is_ok();
                    portal.result.clear();
                    if !bytes_ok {
                        engine.copy_abort(&mut self.txn, &self.guc);
                        self.copy_transition_scratch.clear();
                        return Step::Close;
                    }
                }
                let header_pending = !matches!(setup.fmt.header, crate::sql::ast::CopyHeader::None);
                let binary_header_pending = setup.fmt.binary;
                self.copy_transition_scratch.clear();
                self.copy_error_context.clear();
                self.copy = Some(CopyInProgress {
                    setup,
                    deadline,
                    count: 0,
                    ignored: 0,
                    line: 0,
                    failed: None,
                    failed_diagnostic: None,
                    end_seen: false,
                    header_pending,
                    binary_header_pending,
                    extended: true,
                    waiting: false,
                    data_offset: 0,
                    rows_this_turn: 0,
                });
                self.copy_buf.clear();
                return Step::Continue;
            }
            if paged {
                self.portals[portal_slot].execution = PortalExecution::Paging;
            } else {
                let portal = &mut self.portals[portal_slot];
                portal.completion = completion.unwrap_or_default();
                portal.execution = PortalExecution::Complete;
                self.apply_protocol_reset(engine);
                return Step::Continue;
            }
        }

        // Drain up to max_rows DataRow messages from the portal buffer.
        let portal = &mut self.portals[portal_slot];
        let mut sent = 0i32;
        loop {
            if max_rows > 0 && sent == max_rows {
                let mut responder = output(&mut self.send, &mut self.overflow);
                return match resp_portal_suspended(&mut responder) {
                    Ok(()) => Step::Continue,
                    Err(WireFull) => Step::Close,
                };
            }
            let data = portal.result.readable();
            if data.len() < 5 {
                break;
            }
            let msg_type = data[0];
            let len = i32::from_be_bytes(data[1..5].try_into().unwrap()) as usize;
            let total_msg = 1 + len;
            if data.len() < total_msg {
                break;
            }
            if msg_type == wire::MSG_COMMAND_COMPLETE {
                let Some(tag) = command_completion_in(&data[..total_msg]) else {
                    return Step::Close;
                };
                portal.completion = crate::util::StackStr::from_str(tag);
                let mut responder = output(&mut self.send, &mut self.overflow);
                let result = if portal.returned_rows {
                    let page_tag = command_tag_rows(tag, sent as u64);
                    responder.command_complete(page_tag.as_str())
                } else {
                    responder.raw(&data[..total_msg])
                };
                portal.execution = PortalExecution::Complete;
                self.apply_protocol_reset(engine);
                return match result {
                    Ok(()) => Step::Continue,
                    Err(WireFull) => Step::Close,
                };
            }
            // A page can exceed the send buffer; the overflow keeps it whole.
            let mut responder = Responder::new(&mut self.send).with_output(OutputSink::new(
                &mut self.overflow,
                Some(engine.result_spool()),
                ClientWriter::None,
            ));
            if responder.raw(&data[..total_msg]).is_err() {
                // The spool cannot hold this page: the rows already queued
                // stay, then the named error, and input skips to Sync.
                let mark = responder.mark();
                let reported = responder.replace_with_overflow_error(mark);
                portal.result.clear();
                portal.active = false;
                portal.execution = PortalExecution::Fresh;
                self.phase = Phase::SkipToSync;
                return match reported {
                    Ok(()) => Step::Continue,
                    Err(WireFull) => Step::Close,
                };
            }
            if msg_type == wire::MSG_DATA_ROW {
                sent += 1;
                portal.returned_rows = true;
            }
            portal.result.consume(total_msg);
        }
        Step::Continue
    }

    fn handle_close(&mut self, total: usize) -> Step {
        let payload = &self.recv.readable()[5..total];
        let mut m = MsgIn::new(payload);
        let (Ok(kind), Ok(name)) = (m.u8(), m.cstr()) else {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                sqlstate::PROTOCOL_VIOLATION,
                "malformed Close message",
            );
        };
        match kind {
            b'S' => {
                self.sqlprep.remove(name);
            }
            b'P' => {
                if let Some(i) = self
                    .portals
                    .iter()
                    .position(|p| p.active && p.name.as_str() == name)
                {
                    self.portals[i].active = false;
                }
            }
            _ => {
                return ext_err(
                    &mut self.send,
                    &mut self.phase,
                    sqlstate::PROTOCOL_VIOLATION,
                    "Close expects 'S' or 'P'",
                );
            }
        }
        self.release_closed_statement_plans();
        let mut responder = output(&mut self.send, &mut self.overflow);
        match responder.close_complete() {
            Ok(()) => Step::Continue,
            Err(WireFull) => Step::Close,
        }
    }

    fn handle_query(&mut self, engine: &mut Engine, total: usize) -> Step {
        if self.replication == ReplicationMode::Logical {
            engine.invalidate_replication_snapshot(self.id);
        }
        // The query text borrows recv, and execution writes into send and
        // allocates from the arena — all disjoint fields.
        let payload = &self.recv.readable()[5..total];
        let Ok(text) = MsgIn::new(payload).cstr() else {
            let mut responder = output(&mut self.send, &mut self.overflow);
            let _ = responder.error(sqlstate::PROTOCOL_VIOLATION, "malformed Query message");
            return Step::Close;
        };
        let identify_system = is_identify_system(text);
        if is_replication_command(self.replication, text) {
            return self.handle_replication_query(engine, identify_system, total);
        }
        if crate::sql::query_rerun_keeps_arena(&self.sqlprep, &self.guc, &self.txn)
            || self.result_streams.is_active()
        {
            self.arena.recycle_front();
        } else {
            self.arena.reset();
        }
        let mark = self.output_mark();
        loop {
            // A promoted statement resumes as a result stream; statements
            // after it then run as usual.
            if let Some(crate::sql::cursor::StreamProtocol::Simple { statement }) =
                self.result_streams.protocol()
                && let Some(step) = self.continue_query_stream(engine, total, statement)
            {
                return step;
            }
            let text = query_text(&self.recv, total);
            // A full send buffer spills into the overflow area; the worker never
            // waits for this client. Bytes may leave during the statement only
            // when they cannot precede an object-store publication.
            let stream_early = !engine.publication_required() || simple_query_can_stream(text);
            let stream_available = self.result_streams.free().is_some();
            let (result, transport_failed) = {
                let lock_timeout_expired = self.lock_timeout_expired();
                let writer = match (stream_early, self.tls.as_mut(), self.stream.as_mut()) {
                    (false, _, _) | (true, _, None) => ClientWriter::None,
                    (true, Some(session), Some(socket)) => ClientWriter::Tls { session, socket },
                    (true, None, Some(socket)) => ClientWriter::Fd(socket.as_raw_fd()),
                };
                let mut responder = Responder::new(&mut self.send)
                    .with_output(
                        OutputSink::new(&mut self.overflow, Some(engine.result_spool()), writer)
                            .guard_publication(engine.publication_required()),
                    )
                    .allow_promotion(stream_available)
                    .respool(self.respool_statement == Some(self.resume_statement));
                let result = engine.execute_simple_from_selected(
                    text,
                    self.resume_statement,
                    &self.arena,
                    &mut self.txn,
                    &mut self.sqlprep,
                    &mut self.cursors,
                    &self.guc,
                    &mut responder,
                    self.id,
                    lock_timeout_expired,
                );
                (result, responder.transport_failed())
            };
            if transport_failed {
                return Step::Close;
            }
            if let Ok(crate::sql::ExecutionStatus::Blocked {
                completed_statements,
                output_mark,
                wait: crate::sql::StatementWait::ClientOutput,
            }) = result
            {
                if let Some(step) =
                    self.open_query_stream(engine, total, completed_statements, output_mark)
                {
                    return step;
                }
                continue;
            }
            break self.finish_query(engine, total, mark, result);
        }
    }

    fn finish_query(
        &mut self,
        engine: &mut Engine,
        total: usize,
        mark: OutputMark,
        result: Result<crate::sql::ExecutionStatus, WireFull>,
    ) -> Step {
        let status = self.txn.status_byte();
        let step = match result {
            Ok(crate::sql::ExecutionStatus::Complete) => {
                self.sqlprep.clear_request_type_inputs();
                self.finish_lock_wait();
                self.resume_statement = 0;
                self.respool_statement = None;
                // A COPY FROM STDIN holds its query cycle open: the
                // connection enters copy-in mode and ReadyForQuery waits
                // for CopyDone.
                if let Some((refusal, deadline)) = engine.take_pending_copy_refusal() {
                    self.copy_refused = Some(RefusedCopy {
                        refusal,
                        deadline,
                        extended: false,
                    });
                    self.copy_buf.clear();
                    self.recv.consume(total);
                    return Step::Continue;
                }
                if let Some((setup, deadline)) = engine.take_pending_copy() {
                    let header_pending =
                        !matches!(setup.fmt.header, crate::sql::ast::CopyHeader::None);
                    let binary_header_pending = setup.fmt.binary;
                    self.copy_transition_scratch.clear();
                    self.copy_error_context.clear();
                    self.copy = Some(CopyInProgress {
                        setup,
                        deadline,
                        count: 0,
                        ignored: 0,
                        line: 0,
                        failed: None,
                        failed_diagnostic: None,
                        end_seen: false,
                        header_pending,
                        binary_header_pending,
                        extended: false,
                        waiting: false,
                        data_offset: 0,
                        rows_this_turn: 0,
                    });
                    self.copy_buf.clear();
                    self.recv.consume(total);
                    return Step::Continue;
                }
                engine.finish_backend_statement(&self.txn, self.id);
                match output(&mut self.send, &mut self.overflow).ready_for_query(status) {
                    Ok(()) => Step::Continue,
                    Err(WireFull) => Step::Close,
                }
            }
            Ok(crate::sql::ExecutionStatus::Blocked {
                completed_statements,
                output_mark,
                wait,
            }) => {
                self.resume_statement = completed_statements;
                self.park(wait, engine.statement_wait_generation(wait));
                engine.park_backend_statement(self.id, self.parked_wait);
                self.arena.recycle_front();
                if !self.truncate_output(output_mark) {
                    // A restart would repeat rows the client already has.
                    return if self.abort_parked(
                        engine,
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "statement cannot wait after part of its result was sent",
                    ) {
                        Step::Continue
                    } else {
                        Step::Close
                    };
                }
                return Step::Parked;
            }
            Err(WireFull) => {
                // Even the private output reserve is full: end the statement
                // with an explicit error after the queued output.
                self.sqlprep.clear_request_type_inputs();
                if engine.take_pending_copy().is_some()
                    | engine.take_pending_copy_refusal().is_some()
                {
                    engine.copy_abort(&mut self.txn, &self.guc);
                    self.copy_transition_scratch.clear();
                }
                crate::sql::sequence::finish_statement(self.guc.seq_session());
                self.finish_lock_wait();
                self.resume_statement = 0;
                self.respool_statement = None;
                if self.txn.is_explicit() {
                    self.txn.failed = true;
                } else if self.txn.is_active() {
                    engine.rollback_txn(&mut self.txn, &self.guc);
                }
                if !self.txn.is_active() {
                    self.cursors.on_rollback();
                }
                engine.finish_backend_statement(&self.txn, self.id);
                let status = self.txn.status_byte();
                let mut responder = output(&mut self.send, &mut self.overflow);
                let recovered = responder
                    .replace_with_overflow_error(mark)
                    .and_then(|()| responder.ready_for_query(status));
                match recovered {
                    Ok(()) => Step::Continue,
                    Err(WireFull) => Step::Close,
                }
            }
        };
        if matches!(result, Ok(crate::sql::ExecutionStatus::Complete))
            && self.txn.mode == crate::sql::txn::TxnMode::Idle
        {
            for portal in &mut self.portals {
                portal.active = false;
            }
            self.release_closed_statement_plans();
        }
        self.apply_protocol_reset(engine);
        self.arena.reset();
        self.recv.consume(total);
        step
    }

    /// Delivers rows of a portal's result stream: a running one resumes
    /// after its wait, and a suspended paged portal starts its next Execute
    /// with `max_rows` as the new row limit.
    fn continue_portal_stream(
        &mut self,
        engine: &mut Engine,
        total: usize,
        slot: usize,
        max_rows: i32,
    ) -> Step {
        let formats = self.portals[slot].result_formats;
        let text = self.sqlprep.statement(self.portals[slot].statement).text;
        let Some(index) = self.result_streams.portal(slot) else {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                sqlstate::INTERNAL_ERROR,
                "portal result stream is not open",
            );
        };
        if self.result_streams.get(index).suspended_portal() == Some(slot)
            && let Err(error) = engine.resume_portal_stream(
                self.result_streams.get_mut(index),
                (max_rows > 0).then_some(max_rows as u64),
                text,
                &self.txn,
                &self.guc,
                self.id,
            )
        {
            return self.extended_engine_error(engine, error);
        }
        if !self.result_streams.get(index).is_active() {
            return ext_err(
                &mut self.send,
                &mut self.phase,
                sqlstate::INTERNAL_ERROR,
                "portal result stream is not open",
            );
        }
        let stream_early = !engine.publication_required() || simple_query_can_stream(text);
        let lock_timeout_expired = self.lock_timeout_expired();
        let (step, transport_failed, completion) = {
            let writer = match (stream_early, self.tls.as_mut(), self.stream.as_mut()) {
                (false, _, _) | (true, _, None) => ClientWriter::None,
                (true, Some(session), Some(socket)) => ClientWriter::Tls { session, socket },
                (true, None, Some(socket)) => ClientWriter::Fd(socket.as_raw_fd()),
            };
            let mut responder = Responder::for_execute(&mut self.send, formats).with_output(
                OutputSink::new(&mut self.overflow, None, writer)
                    .for_stream()
                    .guard_publication(engine.publication_required()),
            );
            let step = engine.continue_result_stream(
                self.result_streams.get_mut(index),
                &mut self.arena,
                &mut self.txn,
                &mut self.sqlprep,
                &mut self.cursors,
                &self.guc,
                &mut responder,
                self.id,
                lock_timeout_expired,
            );
            (
                step,
                responder.transport_failed(),
                responder.completion_tag(),
            )
        };
        if transport_failed {
            return Step::Close;
        }
        match step {
            Err(WireFull) => Step::Close,
            Ok(crate::sql::StreamStep::Complete) => {
                self.finish_lock_wait();
                engine.finish_backend_statement(&self.txn, self.id);
                self.sqlprep.clear_request_type_inputs();
                self.arena.reset();
                let portal = &mut self.portals[slot];
                portal.completion = completion.unwrap_or_default();
                portal.execution = PortalExecution::Complete;
                self.apply_protocol_reset(engine);
                Step::Continue
            }
            Ok(crate::sql::StreamStep::Suspended) => {
                self.finish_lock_wait();
                engine.finish_backend_statement(&self.txn, self.id);
                self.sqlprep.clear_request_type_inputs();
                self.arena.reset();
                Step::Continue
            }
            Ok(crate::sql::StreamStep::Wait(wait)) => {
                self.park(wait, engine.statement_wait_generation(wait));
                engine.park_backend_statement(self.id, self.parked_wait);
                self.arena.recycle_front();
                Step::Parked
            }
            Ok(crate::sql::StreamStep::Failed) => self.finish_failed_portal_stream(engine, slot),
            Ok(crate::sql::StreamStep::Respool) => {
                self.portals[slot].execution = PortalExecution::Respool;
                self.handle_execute(engine, total)
            }
        }
    }

    /// Ends an Execute whose result stream failed after its delivered rows;
    /// input is skipped until Sync.
    fn finish_failed_portal_stream(&mut self, engine: &mut Engine, slot: usize) -> Step {
        self.finish_lock_wait();
        engine.finish_backend_statement(&self.txn, self.id);
        self.sqlprep.clear_request_type_inputs();
        self.arena.reset();
        let portal = &mut self.portals[slot];
        portal.active = false;
        portal.execution = PortalExecution::Fresh;
        self.phase = Phase::SkipToSync;
        Step::Continue
    }

    /// Reopens the promoted statement of the Query at the front of `recv` as
    /// a result stream. Returns the step when opening failed.
    fn open_query_stream(
        &mut self,
        engine: &mut Engine,
        total: usize,
        statement: usize,
        output_mark: OutputMark,
    ) -> Option<Step> {
        let pending = engine
            .take_pending_result_stream()
            .expect("a promoted statement records its source");
        debug_assert!(output_mark.precedes(pending.output_mark));
        let discarded = self.truncate_output(pending.output_mark);
        let text = query_text(&self.recv, total);
        let source = &text[pending.source_start..pending.source_end];
        let failed = {
            let mut responder = Responder::new(&mut self.send).with_output(
                OutputSink::new(&mut self.overflow, None, ClientWriter::None).for_stream(),
            );
            let index = self.result_streams.free();
            let opened = if discarded && let Some(index) = index {
                engine.open_result_stream(
                    self.result_streams.get_mut(index),
                    crate::sql::cursor::StreamProtocol::Simple { statement },
                    None,
                    pending.fetch,
                    pending.copy,
                    source,
                    &[],
                    &[],
                    crate::sql::type_inputs::BoundInputs::Admitted(&[]),
                    pending.owner,
                    pending.deadline,
                    &mut self.txn,
                    &mut self.cursors,
                    &self.guc,
                    &mut responder,
                    self.id,
                )
            } else if discarded {
                Err(no_free_stream())
            } else {
                Err(promoted_output_sent())
            };
            match opened {
                Ok(()) => return None,
                // Nothing of the stream was queued: run the statement again
                // with its output spooled.
                Err(error) if crate::sql::stream_open_respools(&error) => {
                    if let Some(index) = index {
                        self.result_streams
                            .get_mut(index)
                            .release(&mut self.cursors);
                    }
                    self.resume_statement = statement;
                    self.respool_statement = Some(statement);
                    return None;
                }
                Err(error) => engine.fail_result_stream(
                    index.map(|index| self.result_streams.get_mut(index)),
                    error,
                    &mut self.txn,
                    &mut self.cursors,
                    &self.guc,
                    &mut responder,
                ),
            }
        };
        Some(match failed {
            Ok(_) => self.finish_failed_query_stream(engine, total),
            Err(WireFull) => Step::Close,
        })
    }

    /// Delivers rows of the Query's result stream. Returns the step when the
    /// stream parked or failed, or `None` once its CommandComplete is queued.
    fn continue_query_stream(
        &mut self,
        engine: &mut Engine,
        total: usize,
        statement: usize,
    ) -> Option<Step> {
        let text = query_text(&self.recv, total);
        let stream_early = !engine.publication_required() || simple_query_can_stream(text);
        let lock_timeout_expired = self.lock_timeout_expired();
        let Some(stream) = self.result_streams.active_mut() else {
            return Some(self.finish_failed_query_stream(engine, total));
        };
        let (step, transport_failed, held) = {
            let writer = match (stream_early, self.tls.as_mut(), self.stream.as_mut()) {
                (false, _, _) | (true, _, None) => ClientWriter::None,
                (true, Some(session), Some(socket)) => ClientWriter::Tls { session, socket },
                (true, None, Some(socket)) => ClientWriter::Fd(socket.as_raw_fd()),
            };
            let mut responder = Responder::new(&mut self.send).with_output(
                OutputSink::new(&mut self.overflow, None, writer)
                    .for_stream()
                    .guard_publication(engine.publication_required()),
            );
            // The statement's tag waits for the Query's later statements or
            // its commit, like any other simple-query statement's.
            responder.hold_command_complete();
            let step = engine.continue_result_stream(
                stream,
                &mut self.arena,
                &mut self.txn,
                &mut self.sqlprep,
                &mut self.cursors,
                &self.guc,
                &mut responder,
                self.id,
                lock_timeout_expired,
            );
            (
                step,
                responder.transport_failed(),
                responder.take_held_command_complete(),
            )
        };
        if transport_failed {
            return Some(Step::Close);
        }
        match step {
            Err(WireFull) => Some(Step::Close),
            Ok(crate::sql::StreamStep::Complete) => {
                self.txn.held_command_complete = held.map(|tag| (statement, tag));
                self.resume_statement = statement + 1;
                None
            }
            Ok(crate::sql::StreamStep::Suspended) => {
                unreachable!("a simple Query stream has no row limit")
            }
            Ok(crate::sql::StreamStep::Respool) => {
                self.resume_statement = statement;
                self.respool_statement = Some(statement);
                None
            }
            Ok(crate::sql::StreamStep::Wait(wait)) => {
                self.resume_statement = statement;
                self.park(wait, engine.statement_wait_generation(wait));
                engine.park_backend_statement(self.id, self.parked_wait);
                self.arena.recycle_front();
                Some(Step::Parked)
            }
            Ok(crate::sql::StreamStep::Failed) => {
                Some(self.finish_failed_query_stream(engine, total))
            }
        }
    }

    /// Ends a Query whose result stream failed after its delivered rows.
    fn finish_failed_query_stream(&mut self, engine: &mut Engine, total: usize) -> Step {
        self.sqlprep.clear_request_type_inputs();
        self.finish_lock_wait();
        self.resume_statement = 0;
        self.respool_statement = None;
        engine.finish_backend_statement(&self.txn, self.id);
        let status = self.txn.status_byte();
        let step = match output(&mut self.send, &mut self.overflow).ready_for_query(status) {
            Ok(()) => Step::Continue,
            Err(WireFull) => Step::Close,
        };
        if self.txn.mode == crate::sql::txn::TxnMode::Idle {
            for portal in &mut self.portals {
                portal.active = false;
            }
            self.release_closed_statement_plans();
        }
        self.apply_protocol_reset(engine);
        self.arena.reset();
        self.recv.consume(total);
        step
    }

    fn handle_replication_query(
        &mut self,
        engine: &mut Engine,
        identify_system: bool,
        total: usize,
    ) -> Step {
        if identify_system {
            let (system_id, lsn) = engine.replication_identity();
            let system_id = stack_format!(32, "{system_id}");
            let lsn = stack_format!(32, "0/{lsn:X}");
            let columns = [
                crate::sql::types::ColDesc::new("systemid", crate::sql::types::oid::TEXT, -1),
                crate::sql::types::ColDesc::new("timeline", crate::sql::types::oid::INT8, 8),
                crate::sql::types::ColDesc::new("xlogpos", crate::sql::types::oid::TEXT, -1),
                crate::sql::types::ColDesc::new("dbname", crate::sql::types::oid::TEXT, -1),
            ];
            let values = [
                Datum::Text(system_id.as_str()),
                Datum::Int8(1),
                Datum::Text(lsn.as_str()),
                if self.replication == ReplicationMode::Logical {
                    Datum::Text(self.database.as_str())
                } else {
                    Datum::Null
                },
            ];
            let mut responder = output(&mut self.send, &mut self.overflow);
            if responder
                .row_description(&columns)
                .and_then(|()| responder.data_row(&values))
                .and_then(|()| responder.command_complete("IDENTIFY_SYSTEM"))
                .and_then(|()| responder.ready_for_query(b'I'))
                .is_err()
            {
                return Step::Close;
            }
            self.recv.consume(total);
            return Step::Continue;
        }
        if self.replication == ReplicationMode::Logical {
            let command = {
                let payload = &self.recv.readable()[5..total];
                let Ok(text) = MsgIn::new(payload).cstr() else {
                    let mut responder = output(&mut self.send, &mut self.overflow);
                    let _ =
                        responder.error(sqlstate::PROTOCOL_VIOLATION, "malformed Query message");
                    return Step::Close;
                };
                parse_logical_replication_command(text)
            };
            match command {
                Ok(LogicalReplicationCommand::CreateSlot {
                    name,
                    export_snapshot,
                    behavior,
                }) => {
                    let restart_lsn = match engine.create_replication_slot(name, behavior) {
                        Ok(lsn) => lsn,
                        Err(error) => {
                            let mut responder = output(&mut self.send, &mut self.overflow);
                            if responder
                                .error(error.sqlstate, error.message.as_str())
                                .and_then(|()| responder.ready_for_query(b'I'))
                                .is_err()
                            {
                                return Step::Close;
                            }
                            self.recv.consume(total);
                            return Step::Continue;
                        }
                    };
                    let lsn = stack_format!(32, "0/{restart_lsn:X}");
                    let columns = [
                        crate::sql::types::ColDesc::new(
                            "slot_name",
                            crate::sql::types::oid::TEXT,
                            -1,
                        ),
                        crate::sql::types::ColDesc::new(
                            "consistent_point",
                            crate::sql::types::oid::TEXT,
                            -1,
                        ),
                        crate::sql::types::ColDesc::new(
                            "snapshot_name",
                            crate::sql::types::oid::TEXT,
                            -1,
                        ),
                        crate::sql::types::ColDesc::new(
                            "output_plugin",
                            crate::sql::types::oid::TEXT,
                            -1,
                        ),
                    ];
                    let snapshot_name = if export_snapshot {
                        match engine.export_replication_snapshot(self.id, restart_lsn) {
                            Ok(name) => Some(name),
                            Err(error) => {
                                let _ = engine.drop_replication_slot(name);
                                let mut responder = output(&mut self.send, &mut self.overflow);
                                if responder
                                    .error(error.sqlstate, error.message.as_str())
                                    .and_then(|()| responder.ready_for_query(b'I'))
                                    .is_err()
                                {
                                    return Step::Close;
                                }
                                self.recv.consume(total);
                                return Step::Continue;
                            }
                        }
                    } else {
                        None
                    };
                    let values = [
                        Datum::Text(name.as_str()),
                        Datum::Text(lsn.as_str()),
                        snapshot_name
                            .as_ref()
                            .map_or(Datum::Null, |name| Datum::Text(name.as_str())),
                        Datum::Text("pgoutput"),
                    ];
                    let mut responder = output(&mut self.send, &mut self.overflow);
                    if responder
                        .row_description(&columns)
                        .and_then(|()| responder.data_row(&values))
                        .and_then(|()| responder.command_complete("CREATE_REPLICATION_SLOT"))
                        .and_then(|()| responder.ready_for_query(b'I'))
                        .is_err()
                    {
                        return Step::Close;
                    }
                    self.recv.consume(total);
                    return Step::Continue;
                }
                Ok(LogicalReplicationCommand::DropSlot { name, wait }) => {
                    // Read before trying, so a release in between still wakes.
                    let releases = engine.replication_slot_releases();
                    if let Err(error) = engine.drop_replication_slot(name) {
                        if wait && error.sqlstate == sqlstate::OBJECT_IN_USE {
                            self.park(crate::sql::StatementWait::ReplicationSlot, releases);
                            return Step::Parked;
                        }
                        let mut responder = output(&mut self.send, &mut self.overflow);
                        if responder
                            .error(error.sqlstate, error.message.as_str())
                            .and_then(|()| responder.ready_for_query(b'I'))
                            .is_err()
                        {
                            return Step::Close;
                        }
                        self.recv.consume(total);
                        return Step::Continue;
                    }
                    let mut responder = output(&mut self.send, &mut self.overflow);
                    if responder
                        .command_complete("DROP_REPLICATION_SLOT")
                        .and_then(|()| responder.ready_for_query(b'I'))
                        .is_err()
                    {
                        return Step::Close;
                    }
                    self.recv.consume(total);
                    return Step::Continue;
                }
                Ok(LogicalReplicationCommand::AlterSlot { name, behavior }) => {
                    if let Err(error) = engine.alter_replication_slot(name, behavior) {
                        let mut responder = output(&mut self.send, &mut self.overflow);
                        if responder
                            .error(error.sqlstate, error.message.as_str())
                            .and_then(|()| responder.ready_for_query(b'I'))
                            .is_err()
                        {
                            return Step::Close;
                        }
                        self.recv.consume(total);
                        return Step::Continue;
                    }
                    let mut responder = output(&mut self.send, &mut self.overflow);
                    if responder
                        .command_complete("ALTER_REPLICATION_SLOT")
                        .and_then(|()| responder.ready_for_query(b'I'))
                        .is_err()
                    {
                        return Step::Close;
                    }
                    self.recv.consume(total);
                    return Step::Continue;
                }
                Ok(LogicalReplicationCommand::Start {
                    name,
                    publication,
                    requested_lsn,
                    options,
                }) => {
                    self.replication_publications.clear();
                    if let Err(error) = parse_pgoutput_publication_names(
                        publication,
                        &mut self.replication_publications,
                    ) {
                        let mut responder = output(&mut self.send, &mut self.overflow);
                        let _ = responder
                            .error(error.sqlstate, error.message.as_str())
                            .and_then(|()| responder.ready_for_query(b'I'));
                        self.recv.consume(total);
                        return Step::Continue;
                    }
                    if let Err(error) = engine
                        .validate_replication_publications(self.replication_publications.as_slice())
                    {
                        let mut responder = output(&mut self.send, &mut self.overflow);
                        let _ = responder
                            .error(error.sqlstate, error.message.as_str())
                            .and_then(|()| responder.ready_for_query(b'I'));
                        self.recv.consume(total);
                        return Step::Continue;
                    }
                    let cursor_lsn = match engine.activate_replication_slot(name.as_str(), self.id)
                    {
                        Ok(lsn) => lsn,
                        Err(error) => {
                            let mut responder = output(&mut self.send, &mut self.overflow);
                            let _ = responder
                                .error(error.sqlstate, error.message.as_str())
                                .and_then(|()| responder.ready_for_query(b'I'));
                            self.recv.consume(total);
                            return Step::Continue;
                        }
                    };
                    let mut responder = output(&mut self.send, &mut self.overflow);
                    if responder.copy_both_response().is_err() {
                        engine.deactivate_replication_slot(name.as_str());
                        return Step::Close;
                    }
                    self.replication_stream = Some(ReplicationStream {
                        slot: name.sql_name(),
                        options,
                        cursor_lsn,
                        scan_lsn: cursor_lsn.max(requested_lsn),
                        scan_more: true,
                        last_sent_lsn: cursor_lsn.max(requested_lsn),
                        last_message_at: Instant::now(),
                        reply_requested: false,
                    });
                    if matches!(self.pump_replication(engine), After::Close) {
                        self.stop_replication(engine);
                        return Step::Close;
                    }
                    self.recv.consume(total);
                    return Step::Continue;
                }
                Err(error) => {
                    let mut responder = output(&mut self.send, &mut self.overflow);
                    if responder
                        .error(error.sqlstate, error.message.as_str())
                        .and_then(|()| responder.ready_for_query(b'I'))
                        .is_err()
                    {
                        return Step::Close;
                    }
                    self.recv.consume(total);
                    return Step::Continue;
                }
            }
        }
        let message = match self.replication {
            ReplicationMode::Physical => "physical replication is not supported",
            ReplicationMode::Logical => "unsupported logical replication command",
            ReplicationMode::None => unreachable!("only replication connections reach this path"),
        };
        let mut responder = output(&mut self.send, &mut self.overflow);
        if responder
            .error(sqlstate::FEATURE_NOT_SUPPORTED, message)
            .and_then(|()| responder.ready_for_query(b'I'))
            .is_err()
        {
            return Step::Close;
        }
        self.recv.consume(total);
        Step::Continue
    }

    /// Writes queued output until the socket would block, refilling the send
    /// buffer from the overflow at message boundaries. Output after the
    /// publication hold stays queued. `Err` means the connection is broken.
    fn flush(&mut self) -> Result<(), ()> {
        if self.stream.is_none() {
            return Err(());
        }
        loop {
            if self.send.is_empty() {
                let _ = self.overflow.refill(&mut self.send);
            }
            let allowed = self.flushable_bytes().min(self.send.len());
            if allowed == 0 {
                break;
            }
            let data = &self.send.readable()[..allowed];
            let socket = self.stream.as_mut().unwrap();
            let accepted = if let Some(tls) = self.tls.as_mut() {
                // rustls reports a full record buffer as a zero-byte write;
                // its ciphertext stays queued and `wants_write` keeps write
                // interest registered until the socket accepts it.
                match tls.queue_nonblocking(socket, data) {
                    Ok(n) => n,
                    Err(_) => return Err(()),
                }
            } else {
                match socket.write(data) {
                    Ok(0) => return Err(()),
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => 0,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return Err(()),
                }
            };
            if accepted == 0 {
                break;
            }
            self.send.consume(accepted);
            self.overflow.record_written(accepted);
            let _ = self.overflow.refill(&mut self.send);
        }
        if let Some(tls) = self.tls.as_mut() {
            tls.flush_nonblocking(self.stream.as_mut().unwrap())
                .map_err(|_| ())?;
        }
        Ok(())
    }
}

/// A promoted attempt's output reached the client; the stream cannot start.
/// A promoted statement found every result stream held, though one was free
/// when it started.
fn no_free_stream() -> SqlError {
    sql_err!(
        sqlstate::INTERNAL_ERROR,
        "promoted statement found no free result stream"
    )
}

fn promoted_output_sent() -> SqlError {
    sql_err!(
        sqlstate::INTERNAL_ERROR,
        "promoted statement output reached the client before its stream opened"
    )
}

/// Discards a connection's unsent output after `mark`; false if some of it
/// already left.
fn truncate_connection_output(
    send: &mut FixedBuf,
    overflow: &mut ResultOverflow,
    mark: OutputMark,
) -> bool {
    match mark.excess(send.len() + overflow.len(), overflow.written()) {
        Some(excess) => super::overflow::truncate_output(send, Some(overflow), excess),
        None => false,
    }
}

/// The SQL text of the Query message of `total` bytes at the front of `recv`,
/// already validated by its handler.
fn query_text(recv: &FixedBuf, total: usize) -> &str {
    MsgIn::new(&recv.readable()[5..total])
        .cstr()
        .expect("validated Query text")
}

fn is_identify_system(text: &str) -> bool {
    text.trim()
        .trim_end_matches(';')
        .trim_end()
        .eq_ignore_ascii_case("identify_system")
}

/// A streaming simple query cannot contain a commit-capable statement.  Keep
/// this deliberately narrow: unsupported forms stay buffered behind the
/// object-store publication barrier instead of relying on a best-effort
/// classification.
fn simple_query_can_stream(text: &str) -> bool {
    let statement = text.trim().trim_end_matches(';').trim_end();
    if statement.is_empty() || statement.contains(';') {
        return false;
    }
    let Some(first) = statement.split_ascii_whitespace().next() else {
        return false;
    };
    first.eq_ignore_ascii_case("select")
        || first.eq_ignore_ascii_case("show")
        || first.eq_ignore_ascii_case("values")
        || first.eq_ignore_ascii_case("table")
}

/// Logical replication uses replication commands and ordinary SQL on the same
/// simple-query connection. Physical mode has no SQL database session, so all
/// of its simple queries are replication commands.
fn is_replication_command(mode: ReplicationMode, text: &str) -> bool {
    mode == ReplicationMode::Physical
        || (mode == ReplicationMode::Logical
            && (is_identify_system(text)
                || text
                    .trim_start()
                    .get(..17)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("start_replication"))
                || text
                    .trim_start()
                    .get(..23)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("create_replication_slot"))
                || text
                    .trim_start()
                    .get(..21)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("drop_replication_slot"))
                || text
                    .trim_start()
                    .get(..22)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("alter_replication_slot"))))
}

enum LogicalReplicationCommand<'a> {
    CreateSlot {
        name: crate::storage::ReplicationSlotName,
        export_snapshot: bool,
        behavior: crate::storage::ReplicationSlotBehavior,
    },
    DropSlot {
        name: crate::storage::ReplicationSlotName,
        /// Wait for an active slot's release instead of failing.
        wait: bool,
    },
    AlterSlot {
        name: crate::storage::ReplicationSlotName,
        behavior: crate::storage::ReplicationSlotBehavior,
    },
    Start {
        name: crate::storage::ReplicationSlotName,
        publication: &'a str,
        requested_lsn: u64,
        options: PgoutputNegotiation,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PgoutputNegotiation {
    binary: bool,
    messages: bool,
    streaming: crate::storage::SubscriptionStreaming,
    two_phase: bool,
    origin: crate::storage::SubscriptionOrigin,
    proto_version: super::pgoutput::ProtocolVersion,
}

fn parse_logical_replication_command(
    text: &str,
) -> Result<LogicalReplicationCommand<'_>, SqlError> {
    let text = text.trim().trim_end_matches(';').trim_end();
    let mut input = text;
    let command = take_replication_word(&mut input).unwrap_or_default();
    if command.eq_ignore_ascii_case("drop_replication_slot") {
        let name = take_replication_slot_name(&mut input)?.ok_or_else(|| {
            sql_err!(
                sqlstate::SYNTAX_ERROR,
                "DROP_REPLICATION_SLOT requires a slot name"
            )
        })?;
        let option = take_replication_word(&mut input);
        if option.is_some_and(|option| !option.eq_ignore_ascii_case("wait"))
            || take_replication_word(&mut input).is_some()
        {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "invalid DROP_REPLICATION_SLOT input"
            ));
        }
        return Ok(LogicalReplicationCommand::DropSlot {
            name,
            wait: option.is_some(),
        });
    }
    if command.eq_ignore_ascii_case("alter_replication_slot") {
        let name = take_replication_slot_name(&mut input)?.ok_or_else(|| {
            sql_err!(
                sqlstate::SYNTAX_ERROR,
                "ALTER_REPLICATION_SLOT requires a slot name"
            )
        })?;
        let behavior = parse_alter_slot_options(input)?;
        return Ok(LogicalReplicationCommand::AlterSlot { name, behavior });
    }
    if command.eq_ignore_ascii_case("start_replication") {
        let slot_keyword = take_replication_word(&mut input)
            .ok_or_else(|| sql_err!(sqlstate::SYNTAX_ERROR, "START_REPLICATION requires SLOT"))?;
        let name = take_replication_slot_name(&mut input)?.ok_or_else(|| {
            sql_err!(
                sqlstate::SYNTAX_ERROR,
                "START_REPLICATION requires a slot name"
            )
        })?;
        let logical = take_replication_word(&mut input).ok_or_else(|| {
            sql_err!(sqlstate::SYNTAX_ERROR, "START_REPLICATION requires LOGICAL")
        })?;
        let lsn = take_replication_word(&mut input)
            .ok_or_else(|| sql_err!(sqlstate::SYNTAX_ERROR, "START_REPLICATION requires an LSN"))?;
        if !slot_keyword.eq_ignore_ascii_case("slot") || !logical.eq_ignore_ascii_case("logical") {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "invalid START_REPLICATION input"
            ));
        }
        let requested_lsn = parse_lsn(lsn)
            .ok_or_else(|| sql_err!(sqlstate::SYNTAX_ERROR, "invalid START_REPLICATION LSN"))?;
        let (publication, options) = parse_pgoutput_options(input)?;
        return Ok(LogicalReplicationCommand::Start {
            name,
            publication,
            requested_lsn,
            options,
        });
    }
    if !command.eq_ignore_ascii_case("create_replication_slot") {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "expected CREATE_REPLICATION_SLOT"
        ));
    }
    let name = take_replication_slot_name(&mut input)?.ok_or_else(|| {
        sql_err!(
            sqlstate::SYNTAX_ERROR,
            "CREATE_REPLICATION_SLOT requires a slot name"
        )
    })?;
    let kind = take_replication_word(&mut input).ok_or_else(|| {
        sql_err!(
            sqlstate::SYNTAX_ERROR,
            "CREATE_REPLICATION_SLOT requires LOGICAL pgoutput"
        )
    })?;
    let plugin = take_replication_word(&mut input).ok_or_else(|| {
        sql_err!(
            sqlstate::SYNTAX_ERROR,
            "CREATE_REPLICATION_SLOT requires LOGICAL pgoutput"
        )
    })?;
    let plugin_quoted = plugin.starts_with('"');
    let plugin = plugin
        .strip_prefix('"')
        .and_then(|plugin| plugin.strip_suffix('"'))
        .unwrap_or(plugin);
    let plugin_matches = if plugin_quoted {
        plugin == "pgoutput"
    } else {
        plugin.eq_ignore_ascii_case("pgoutput")
    };
    if !kind.eq_ignore_ascii_case("logical") || !plugin_matches {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "only LOGICAL pgoutput replication slots are supported"
        ));
    }
    let (export_snapshot, behavior) = parse_create_slot_options(input)?;
    Ok(LogicalReplicationCommand::CreateSlot {
        name,
        export_snapshot,
        behavior,
    })
}

fn replication_option_bool(option: &str, value: Option<&str>) -> Result<bool, SqlError> {
    let Some(value) = value else {
        return Ok(true);
    };
    let value = value.trim_matches('\'');
    if ["true", "on", "yes", "1"]
        .iter()
        .any(|candidate| value.eq_ignore_ascii_case(candidate))
    {
        Ok(true)
    } else if ["false", "off", "no", "0"]
        .iter()
        .any(|candidate| value.eq_ignore_ascii_case(candidate))
    {
        Ok(false)
    } else {
        Err(sql_err!(
            sqlstate::INVALID_PARAMETER_VALUE,
            "invalid {} option value",
            option
        ))
    }
}

fn parse_create_slot_options(
    input: &str,
) -> Result<(bool, crate::storage::ReplicationSlotBehavior), SqlError> {
    let input = input.trim();
    if input.is_empty() {
        return Ok((true, crate::storage::ReplicationSlotBehavior::DEFAULT));
    }
    if !input.starts_with('(') {
        let mut export_snapshot = true;
        let mut behavior = crate::storage::ReplicationSlotBehavior::DEFAULT;
        let mut saw_snapshot = false;
        let mut saw_two_phase = false;
        for option in input.split_ascii_whitespace() {
            if option.eq_ignore_ascii_case("export_snapshot") {
                if saw_snapshot {
                    return Err(sql_err!(
                        sqlstate::SYNTAX_ERROR,
                        "duplicate SNAPSHOT option"
                    ));
                }
                export_snapshot = true;
                saw_snapshot = true;
            } else if option.eq_ignore_ascii_case("noexport_snapshot") {
                if saw_snapshot {
                    return Err(sql_err!(
                        sqlstate::SYNTAX_ERROR,
                        "duplicate SNAPSHOT option"
                    ));
                }
                export_snapshot = false;
                saw_snapshot = true;
            } else if option.eq_ignore_ascii_case("two_phase") {
                if saw_two_phase {
                    return Err(sql_err!(
                        sqlstate::SYNTAX_ERROR,
                        "duplicate TWO_PHASE option"
                    ));
                }
                behavior.two_phase = true;
                saw_two_phase = true;
            } else {
                return Err(sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "logical replication slot option \"{}\" is not supported",
                    option
                ));
            }
        }
        return Ok((export_snapshot, behavior));
    }
    let Some(inner) = input
        .strip_prefix('(')
        .and_then(|value| value.strip_suffix(')'))
    else {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "logical replication slot option is not supported"
        ));
    };
    let mut export_snapshot = true;
    let mut behavior = crate::storage::ReplicationSlotBehavior::DEFAULT;
    let mut saw_snapshot = false;
    let mut saw_two_phase = false;
    let mut saw_failover = false;
    for raw in inner.split(',') {
        let mut words = raw.split_ascii_whitespace();
        let option = words.next().ok_or_else(|| {
            sql_err!(
                sqlstate::SYNTAX_ERROR,
                "empty logical replication slot option"
            )
        })?;
        let value = words.next();
        if words.next().is_some() {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "invalid {} replication slot option",
                option
            ));
        }
        if option.eq_ignore_ascii_case("snapshot") {
            if core::mem::replace(&mut saw_snapshot, true) {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "duplicate SNAPSHOT option"
                ));
            }
            let value = value.ok_or_else(|| {
                sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "SNAPSHOT requires 'export', 'use', or 'nothing'"
                )
            })?;
            if value.eq_ignore_ascii_case("'export'") {
                export_snapshot = true;
            } else if value.eq_ignore_ascii_case("'nothing'") {
                export_snapshot = false;
            } else if value.eq_ignore_ascii_case("'use'") {
                // The caller already established the transaction snapshot on
                // this replication connection. The slot starts at the current
                // frontier without exporting a second snapshot.
                export_snapshot = false;
            } else {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "invalid SNAPSHOT option value"
                ));
            }
        } else if option.eq_ignore_ascii_case("two_phase") {
            if core::mem::replace(&mut saw_two_phase, true) {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "duplicate TWO_PHASE option"
                ));
            }
            behavior.two_phase = replication_option_bool(option, value)?;
        } else if option.eq_ignore_ascii_case("failover") {
            if core::mem::replace(&mut saw_failover, true) {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "duplicate FAILOVER option"
                ));
            }
            behavior.failover = replication_option_bool(option, value)?;
        } else {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "logical replication slot option \"{}\" is not supported",
                option
            ));
        }
    }
    Ok((export_snapshot, behavior))
}

fn parse_alter_slot_options(
    input: &str,
) -> Result<crate::storage::ReplicationSlotBehavior, SqlError> {
    let input = input.trim();
    let Some(inner) = input
        .strip_prefix('(')
        .and_then(|value| value.strip_suffix(')'))
    else {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "ALTER_REPLICATION_SLOT requires parenthesized options"
        ));
    };
    if inner.split(',').any(|option| {
        option
            .split_ascii_whitespace()
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("snapshot"))
    }) {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "ALTER_REPLICATION_SLOT does not accept SNAPSHOT"
        ));
    }
    let (_, behavior) = parse_create_slot_options(input)?;
    Ok(behavior)
}

fn take_replication_word<'a>(input: &mut &'a str) -> Option<&'a str> {
    *input = input.trim_start_matches(char::is_whitespace);
    if input.is_empty() {
        return None;
    }
    let end = input.find(char::is_whitespace).unwrap_or(input.len());
    let (word, rest) = input.split_at(end);
    *input = rest;
    Some(word)
}

fn take_replication_slot_name(
    input: &mut &str,
) -> Result<Option<crate::storage::ReplicationSlotName>, SqlError> {
    *input = input.trim_start_matches(char::is_whitespace);
    if input.is_empty() {
        return Ok(None);
    }
    let value = if let Some(quoted) = input.strip_prefix('"') {
        let end = quoted.find('"').ok_or_else(|| {
            sql_err!(
                sqlstate::SYNTAX_ERROR,
                "unterminated quoted replication slot name"
            )
        })?;
        let value = &quoted[..end];
        *input = &quoted[end + 1..];
        if input
            .chars()
            .next()
            .is_some_and(|character| !character.is_whitespace())
        {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "invalid replication slot name terminator"
            ));
        }
        value
    } else {
        take_replication_word(input).expect("nonempty input has one word")
    };
    crate::storage::ReplicationSlotName::parse(value).map(Some)
}

fn parse_lsn(value: &str) -> Option<u64> {
    let (high, low) = value.split_once('/')?;
    if !high.is_empty()
        && !low.is_empty()
        && high.len() <= 8
        && low.len() <= 8
        && high.bytes().all(|byte| byte.is_ascii_hexdigit())
        && low.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        let high = u32::from_str_radix(high, 16).ok()?;
        let low = u32::from_str_radix(low, 16).ok()?;
        Some((u64::from(high) << 32) | u64::from(low))
    } else {
        None
    }
}

/// Parses pgoutput's parenthesized option list without accepting ignored
/// keys. Values are SQL-style single-quoted strings; the bounded publication
/// name is copied only after every option has been validated.
fn parse_pgoutput_options(input: &str) -> Result<(&str, PgoutputNegotiation), SqlError> {
    let mut input = input.trim();
    let Some(body) = input.strip_prefix('(') else {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "START_REPLICATION requires pgoutput options"
        ));
    };
    input = body;
    let mut publication = None;
    let mut proto_version = None;
    let mut binary = false;
    let mut saw_binary = false;
    let mut messages = false;
    let mut saw_messages = false;
    let mut streaming = crate::storage::SubscriptionStreaming::Off;
    let mut saw_streaming = false;
    let mut two_phase = false;
    let mut saw_two_phase = false;
    let mut origin = crate::storage::SubscriptionOrigin::None;
    let mut saw_origin = false;
    loop {
        input = input.trim_start();
        if let Some(rest) = input.strip_prefix(')') {
            if !rest.trim().is_empty() {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "trailing START_REPLICATION input"
                ));
            }
            break;
        }
        let key;
        let quoted_key;
        if let Some(quoted) = input.strip_prefix('"') {
            let end = quoted.find('"').ok_or_else(|| {
                sql_err!(sqlstate::SYNTAX_ERROR, "unterminated pgoutput option name")
            })?;
            key = &quoted[..end];
            quoted_key = true;
            input = quoted[end + 1..].trim_start();
        } else {
            let key_end = input
                .find(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
                .unwrap_or(input.len());
            if key_end == 0 {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "invalid pgoutput option name"
                ));
            }
            key = &input[..key_end];
            quoted_key = false;
            input = input[key_end..].trim_start();
        }
        if let Some(rest) = input.strip_prefix('=') {
            input = rest.trim_start();
        }
        let (value, rest) = take_pgoutput_option_value(input)?;
        input = rest.trim_start();
        if let Some(rest) = input.strip_prefix(',') {
            input = rest;
        } else if !input.starts_with(')') {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "pgoutput options require commas"
            ));
        }
        let key_is = |expected: &str| {
            if quoted_key {
                key == expected
            } else {
                key.eq_ignore_ascii_case(expected)
            }
        };
        if key_is("proto_version") {
            if proto_version.replace(value).is_some() {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "duplicate pgoutput proto_version"
                ));
            }
        } else if key_is("publication_names") {
            if publication.replace(value).is_some() {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "duplicate pgoutput publication_names"
                ));
            }
        } else if key_is("binary") {
            if saw_binary {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "duplicate pgoutput binary option"
                ));
            }
            binary = pgoutput_bool("binary", value)?;
            saw_binary = true;
        } else if key_is("messages") {
            if saw_messages {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "duplicate pgoutput messages option"
                ));
            }
            messages = pgoutput_bool("messages", value)?;
            saw_messages = true;
        } else if key_is("two_phase") {
            if saw_two_phase {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "duplicate pgoutput two_phase option"
                ));
            }
            two_phase = pgoutput_bool("two_phase", value)?;
            saw_two_phase = true;
        } else if key_is("streaming") {
            if saw_streaming {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "duplicate pgoutput streaming option"
                ));
            }
            streaming = if value.eq_ignore_ascii_case("off") {
                crate::storage::SubscriptionStreaming::Off
            } else if value.eq_ignore_ascii_case("on") {
                crate::storage::SubscriptionStreaming::On
            } else if value.eq_ignore_ascii_case("parallel") {
                crate::storage::SubscriptionStreaming::Parallel
            } else {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "invalid pgoutput streaming value"
                ));
            };
            saw_streaming = true;
        } else if key_is("origin") {
            if saw_origin {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "duplicate pgoutput origin option"
                ));
            }
            origin = if value.eq_ignore_ascii_case("none") {
                crate::storage::SubscriptionOrigin::None
            } else if value.eq_ignore_ascii_case("any") {
                crate::storage::SubscriptionOrigin::Any
            } else {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "invalid pgoutput origin value"
                ));
            };
            saw_origin = true;
        } else {
            return Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "unsupported pgoutput option \"{}\"",
                key
            ));
        }
    }
    let proto_version = proto_version
        .and_then(super::pgoutput::ProtocolVersion::parse)
        .ok_or_else(|| {
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "pgoutput requires proto_version '1', '2', '3', or '4'"
            )
        })?;
    let publication = publication.ok_or_else(|| {
        sql_err!(
            sqlstate::SYNTAX_ERROR,
            "START_REPLICATION requires publication_names"
        )
    })?;
    if publication.trim().is_empty() {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "START_REPLICATION requires publication_names"
        ));
    }
    if publication.trim_end().ends_with(',') {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "publication_names contains an empty name"
        ));
    }
    if streaming != crate::storage::SubscriptionStreaming::Off
        && proto_version < super::pgoutput::ProtocolVersion::V2
    {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "pgoutput streaming requires protocol version 2 or later"
        ));
    }
    if two_phase && proto_version < super::pgoutput::ProtocolVersion::V3 {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "pgoutput two_phase requires protocol version 3 or later"
        ));
    }
    if streaming == crate::storage::SubscriptionStreaming::Parallel
        && proto_version < super::pgoutput::ProtocolVersion::V4
    {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "parallel pgoutput streaming requires protocol version 4"
        ));
    }
    Ok((
        publication,
        PgoutputNegotiation {
            binary,
            messages,
            streaming,
            two_phase,
            origin,
            proto_version,
        },
    ))
}

fn pgoutput_bool(option: &str, value: &str) -> Result<bool, SqlError> {
    if value.eq_ignore_ascii_case("true")
        || value.eq_ignore_ascii_case("on")
        || value.eq_ignore_ascii_case("yes")
        || value == "1"
    {
        Ok(true)
    } else if value.eq_ignore_ascii_case("false")
        || value.eq_ignore_ascii_case("off")
        || value.eq_ignore_ascii_case("no")
        || value == "0"
    {
        Ok(false)
    } else {
        Err(sql_err!(
            sqlstate::INVALID_PARAMETER_VALUE,
            "invalid pgoutput {} value",
            option
        ))
    }
}

/// Takes a standard SQL single-quoted option value. The returned text retains
/// doubled apostrophes so the publication-name parser can decode them without
/// allocating a second command buffer.
fn take_pgoutput_option_value(input: &str) -> Result<(&str, &str), SqlError> {
    let Some(value) = input.strip_prefix('\'') else {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "pgoutput option values must be quoted"
        ));
    };
    let mut at = 0;
    while at < value.len() {
        let Some(quote) = value[at..].find('\'') else {
            break;
        };
        let quote = at + quote;
        if value[quote + 1..].starts_with('\'') {
            at = quote + 2;
            continue;
        }
        return Ok((&value[..quote], &value[quote + 1..]));
    }
    Err(sql_err!(
        sqlstate::SYNTAX_ERROR,
        "unterminated pgoutput option value"
    ))
}

#[cfg(test)]
fn parse_publication_names(
    input: &str,
    publications: &mut FixedVec<SqlName>,
) -> Result<(), SqlError> {
    parse_publication_names_impl(input, publications, false)
}

fn parse_pgoutput_publication_names(
    input: &str,
    publications: &mut FixedVec<SqlName>,
) -> Result<(), SqlError> {
    parse_publication_names_impl(input, publications, true)
}

fn parse_publication_names_impl(
    input: &str,
    publications: &mut FixedVec<SqlName>,
    sql_quoted: bool,
) -> Result<(), SqlError> {
    use core::fmt::Write;

    let mut input = input.trim();
    if input.is_empty() {
        return Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "START_REPLICATION requires publication_names"
        ));
    }
    loop {
        input = input.trim_start();
        if input.is_empty() {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "publication_names contains an empty name"
            ));
        }
        let mut name = StackStr::<64>::new();
        let rest = if let Some(quoted) = input.strip_prefix('"') {
            let mut quoted = quoted;
            loop {
                let Some(character) = quoted.chars().next() else {
                    return Err(sql_err!(
                        sqlstate::SYNTAX_ERROR,
                        "unterminated quoted publication name"
                    ));
                };
                quoted = &quoted[character.len_utf8()..];
                if sql_quoted
                    && character == '\''
                    && let Some(rest) = quoted.strip_prefix('\'')
                {
                    quoted = rest;
                    let _ = name.write_char('\'');
                    continue;
                }
                if character == '"' {
                    if let Some(rest) = quoted.strip_prefix('"') {
                        quoted = rest;
                        let _ = name.write_char('"');
                        continue;
                    }
                    break quoted;
                }
                let _ = name.write_char(character);
            }
        } else {
            let end = input.find(',').unwrap_or(input.len());
            let token = input[..end].trim_end();
            if token.is_empty()
                || !token.chars().enumerate().all(|(index, character)| {
                    if index == 0 {
                        character == '_' || character.is_alphabetic() || !character.is_ascii()
                    } else {
                        character == '_'
                            || character == '$'
                            || character.is_alphanumeric()
                            || !character.is_ascii()
                    }
                })
            {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "invalid unquoted publication name"
                ));
            }
            for character in token.chars() {
                let _ = name.write_char(character.to_ascii_lowercase());
            }
            &input[end..]
        };
        if name.as_str().is_empty() {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "publication_names contains an empty name"
            ));
        }
        if name.is_truncated() {
            return Err(sql_err!(
                sqlstate::NAME_TOO_LONG,
                "publication name is longer than 63 bytes"
            ));
        }
        publications
            .push(SqlName::parse(name.as_str())?)
            .map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "publication_names exceeds configured publication capacity"
                )
            })?;
        let rest = rest.trim_start();
        if rest.is_empty() {
            return Ok(());
        }
        let Some(rest) = rest.strip_prefix(',') else {
            return Err(sql_err!(
                sqlstate::SYNTAX_ERROR,
                "publication_names require commas"
            ));
        };
        input = rest;
    }
}

fn decode_bind_parameters<'a>(
    engine: &Engine,
    prepared: crate::sql::prep::PreparedStatement<'_>,
    raw: &'a [u8],
    arena: &'a Arena,
    txn: &TxnState,
    sequence_session: &crate::sql::guc::SeqSession,
) -> Result<&'a [u8], SqlError> {
    let count = prepared.parameter_count();
    let oids = engine.infer_param_types(
        prepared.text,
        arena,
        txn,
        count,
        prepared.parameter_oid_bytes(),
        prepared.inputs,
    )?;
    let values = arena
        .alloc_slice_with(count, |_| Datum::Null)
        .map_err(|_| crate::sql::eval::arena_full())?;
    let mut message = MsgIn::new(raw);
    let formats = usize::from(message.u16().expect("validated Bind format count"));
    let codes = message.take(formats * 2).expect("validated Bind formats");
    assert_eq!(
        usize::from(message.u16().expect("validated Bind parameter count")),
        count
    );
    for (index, value) in values.iter_mut().enumerate() {
        let length = message.i32().expect("validated Bind parameter length");
        if length == -1 {
            *value = engine.coerce_parameter_null(
                oids[index],
                arena,
                txn.txid,
                Some(sequence_session),
            )?;
            continue;
        }
        let bytes = message
            .take(length as usize)
            .expect("validated Bind parameter value");
        let binary = match formats {
            0 => false,
            1 => codes == [0, 1],
            _ => codes[index * 2..index * 2 + 2] == [0, 1],
        };
        *value = if binary {
            engine.decode_binary_parameter(
                oids[index],
                bytes,
                arena,
                txn.txid,
                Some(sequence_session),
            )?
        } else {
            engine.decode_text_parameter(
                oids[index],
                bytes,
                arena,
                txn.txid,
                Some(sequence_session),
            )?
        };
    }
    let row = crate::sql::exec::encode_projected_pub(values, arena)?;
    let type_bytes = count
        .checked_mul(4)
        .ok_or_else(crate::sql::eval::arena_full)?;
    let length = type_bytes
        .checked_add(row.len())
        .ok_or_else(crate::sql::eval::arena_full)?;
    let image = arena
        .alloc_slice_with(length, |_| 0u8)
        .map_err(|_| crate::sql::eval::arena_full())?;
    for (bytes, oid) in image[..type_bytes]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(oids)
    {
        *bytes = oid.to_be_bytes();
    }
    image[type_bytes..].copy_from_slice(row);
    Ok(image)
}

type PortalParameters<'a> = (&'a [Datum<'a>], &'a [i32]);

fn restore_portal_parameters<'a>(
    raw: &'a [u8],
    count: usize,
    arena: &'a Arena,
) -> Result<PortalParameters<'a>, SqlError> {
    let (types, row) = raw.split_at(count * 4);
    let oids = arena
        .alloc_slice_with(count, |index| {
            i32::from_be_bytes(
                types[index * 4..index * 4 + 4]
                    .try_into()
                    .expect("stored parameter OID"),
            )
        })
        .map_err(|_| crate::sql::eval::arena_full())?;
    let values = arena
        .alloc_slice_with(count, |_| Datum::Null)
        .map_err(|_| crate::sql::eval::arena_full())?;
    let width = crate::sql::exec::decode_projected_row_into(row, arena, values)?;
    if width != count {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "stored portal parameter count changed"
        ));
    }
    Ok((values, oids))
}

#[derive(Debug)]
enum Step {
    Continue,
    NeedMoreData,
    Parked,
    Close,
}

/// The connection half of a COPY FROM STDIN: the engine's setup, the rows
/// stored so far, the first error (data after it drains unparsed, as
/// PostgreSQL does), and whether the classic `\.` end marker was seen.
struct RefusedCopy {
    refusal: crate::sql::exec::CopyRefusal,
    deadline: i64,
    extended: bool,
}

struct CopyInProgress {
    setup: crate::sql::exec::CopySetup,
    deadline: i64,
    count: u64,
    ignored: u64,
    line: u64,
    failed: Option<crate::sql::eval::SqlError>,
    /// `failed`'s DETAIL and HINT, kept until it is reported.
    failed_diagnostic: Option<crate::sql::eval::Diagnostic>,
    end_seen: bool,
    /// CSV/text HEADER: the first data line is column names to skip, not a row.
    header_pending: bool,
    /// Binary format: the file header (signature + flags) is still to consume.
    binary_header_pending: bool,
    /// Extended-query COPY completes with CommandComplete/ErrorResponse only;
    /// ReadyForQuery belongs to a later Sync. Simple-query COPY sends it here.
    extended: bool,
    /// A row or the end of the data waited: it rolled back, its input stays
    /// staged in `copy_buf`, and the parked message runs it again without
    /// staging that message's data a second time.
    waiting: bool,
    /// Payload bytes of the retained CopyData frame already staged or read.
    data_offset: usize,
    rows_this_turn: usize,
}

/// An engine wait (a row lock, an installing commit, an object read): it
/// parks the message that raised it, which runs again when the wait ends.
fn is_engine_wait(error: &SqlError) -> bool {
    error.sqlstate == sqlstate::INTERNAL_IO_WAIT || error.sqlstate == sqlstate::INTERNAL_LOCK_WAIT
}

/// Fails the COPY with `error`, keeping its context for the report at the
/// end of the copy: the worker-local context snapshot does not outlive the
/// input message that raised it.
fn fail_copy(copy: &mut CopyInProgress, context: &mut FixedBuf, error: SqlError) {
    context.clear();
    crate::sql::error_context::take(&error, |reported| {
        if let Some(reported) = reported {
            // The capture bounds a context to the buffer's size.
            let _ = context.append(reported.context.as_bytes());
        }
    });
    copy.failed_diagnostic = crate::sql::eval::take_diagnostic();
    copy.failed = Some(error);
}

/// `ON_ERROR ignore` skips a soft failure from an input conversion, as
/// `NextCopyFrom` does. An exception in a domain expression fails the load.
fn record_copy_input_error(
    send: &mut FixedBuf,
    copy: &mut CopyInProgress,
    context: &mut FixedBuf,
    error: SqlError,
    conversion: Option<crate::sql::error_context::CopyConversion>,
) {
    let (true, Some(conversion)) = (
        matches!(
            copy.setup.on_error,
            crate::sql::ast::CopyErrorAction::Ignore
        ) && error.sqlstate.can_report_input_failure(),
        conversion,
    ) else {
        fail_copy(copy, context, error);
        return;
    };
    // The skipped error is not reported.
    crate::sql::error_context::take(&error, |_| ());
    let _ = crate::sql::eval::take_diagnostic();
    copy.ignored = copy.ignored.saturating_add(1);
    if matches!(
        copy.setup.log_verbosity,
        crate::sql::ast::CopyLogVerbosity::Verbose
    ) && Responder::new(send)
        .notice(
            sqlstate::SUCCESSFUL_COMPLETION,
            conversion.skipped_notice().as_str(),
        )
        .is_err()
    {
        copy.failed = Some(crate::sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "COPY verbose diagnostics exceed the send buffer"
        ));
        return;
    }
    if let Some(limit) = copy.setup.reject_limit
        && copy.ignored > limit
    {
        // Raised while the skipped row's column is still current.
        context.clear();
        let _ = context.append(conversion.context().as_str().as_bytes());
        copy.failed_diagnostic = None;
        copy.failed = Some(crate::sql_err!(
            sqlstate::INVALID_TEXT_REPRESENTATION,
            "skipped more than REJECT_LIMIT ({}) rows due to data type incompatibility",
            limit
        ));
    }
}

fn resp_portal_suspended(responder: &mut Responder) -> Result<(), crate::pg::wire::WireFull> {
    responder.portal_suspended()
}

fn command_completion_in(mut bytes: &[u8]) -> Option<&str> {
    while bytes.len() >= 5 {
        let length = i32::from_be_bytes(bytes[1..5].try_into().ok()?);
        let total = usize::try_from(length).ok()?.checked_add(1)?;
        if length < 4 || total > bytes.len() {
            return None;
        }
        if bytes[0] == wire::MSG_COMMAND_COMPLETE {
            let payload = &bytes[5..total];
            let tag = payload.strip_suffix(&[0])?;
            return core::str::from_utf8(tag).ok();
        }
        bytes = &bytes[total..];
    }
    None
}

fn command_tag_rows(
    tag: &str,
    rows: u64,
) -> crate::util::StackStr<{ crate::pg::respond::COMMAND_TAG_MAX }> {
    use core::fmt::Write as _;

    let Some((prefix, count)) = tag.rsplit_once(' ') else {
        return crate::util::StackStr::from_str(tag);
    };
    if count.is_empty() || !count.bytes().all(|byte| byte.is_ascii_digit()) {
        return crate::util::StackStr::from_str(tag);
    }
    let mut result = crate::util::StackStr::new();
    let _ = write!(result, "{prefix} {rows}");
    result
}

/// Decodes a binary-format parameter using its declared type OID
/// (network byte order per the protocol's binary representations). `arena`
/// backs the values (e.g. NUMERIC) that need it.
pub(crate) fn decode_binary_param<'a>(
    oid: i32,
    bytes: &'a [u8],
    arena: &'a crate::mem::arena::Arena,
) -> Result<Datum<'a>, &'static str> {
    use crate::sql::types::oid as oids;
    let wrong = "binary parameter length does not match its type";
    match oid {
        oids::BOOL => {
            let b: [u8; 1] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Bool(b[0] != 0))
        }
        oids::INT2 => {
            let b: [u8; 2] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Int4(i32::from(i16::from_be_bytes(b))))
        }
        oids::OID => {
            let b: [u8; 4] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Oid(u32::from_be_bytes(b)))
        }
        oids::XID => {
            let b: [u8; 4] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Oid(u32::from_be_bytes(b)))
        }
        oids::TID => {
            let b: [u8; 6] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Tid(crate::sql::types::Tid {
                block: u32::from_be_bytes(b[..4].try_into().unwrap()),
                offset: u16::from_be_bytes(b[4..].try_into().unwrap()),
            }))
        }
        oids::CID => {
            let b: [u8; 4] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Cid(u32::from_be_bytes(b)))
        }
        oids::XID8 => {
            let b: [u8; 8] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Xid8(u64::from_be_bytes(b)))
        }
        oids::INT4
        | oids::REGPROC
        | oids::REGPROCEDURE
        | oids::REGOPER
        | oids::REGOPERATOR
        | oids::REGCLASS
        | oids::REGTYPE
        | oids::REGNAMESPACE
        | oids::REGROLE
        | oids::REGCONFIG
        | oids::REGDICTIONARY
        | oids::REGCOLLATION => {
            let b: [u8; 4] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Int4(i32::from_be_bytes(b)))
        }
        oids::INT8 => {
            let b: [u8; 8] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Int8(i64::from_be_bytes(b)))
        }
        oids::MONEY => {
            let b: [u8; 8] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Money(i64::from_be_bytes(b)))
        }
        oids::FLOAT4 => {
            let b: [u8; 4] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Float4(f32::from_be_bytes(b)))
        }
        oids::FLOAT8 => {
            let b: [u8; 8] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Float8(f64::from_be_bytes(b)))
        }
        oids::TEXT | oids::NAME | oids::VARCHAR | oids::BPCHAR | oids::UNKNOWN | 0 => {
            core::str::from_utf8(bytes)
                .map(Datum::Text)
                .map_err(|_| "invalid UTF-8 in binary text parameter")
        }
        oids::DATE => {
            let b: [u8; 4] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Date(i32::from_be_bytes(b)))
        }
        oids::TIMESTAMP => {
            let b: [u8; 8] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Timestamp(i64::from_be_bytes(b)))
        }
        oids::TIMESTAMPTZ => {
            let b: [u8; 8] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Timestamptz(i64::from_be_bytes(b)))
        }
        oids::UUID => {
            let b: [u8; 16] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Uuid(b))
        }
        oids::BYTEA => Ok(Datum::Bytea(bytes)),
        oids::TIME => {
            let b: [u8; 8] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Time(i64::from_be_bytes(b)))
        }
        oids::TIMETZ => {
            let b: [u8; 12] = bytes.try_into().map_err(|_| wrong)?;
            let time = i64::from_be_bytes(b[..8].try_into().expect("fixed length"));
            // PostgreSQL's binary `timetz` zone is seconds west of UTC;
            // Datum stores seconds east to match SQL rendering and EXTRACT.
            let west = i32::from_be_bytes(b[8..].try_into().expect("fixed length"));
            let east = west
                .checked_neg()
                .ok_or("binary timetz offset out of range")?;
            Ok(Datum::Timetz(time, east))
        }
        oids::INTERVAL => {
            // 8-byte microseconds, 4-byte days, 4-byte months (all big-endian).
            let b: [u8; 16] = bytes.try_into().map_err(|_| wrong)?;
            let micros = i64::from_be_bytes(b[0..8].try_into().unwrap());
            let days = i32::from_be_bytes(b[8..12].try_into().unwrap());
            let months = i32::from_be_bytes(b[12..16].try_into().unwrap());
            Ok(Datum::Interval(crate::sql::types::Interval {
                months,
                days,
                micros,
            }))
        }
        oids::JSON => core::str::from_utf8(bytes)
            .map(|t| Datum::Json {
                text: t,
                jsonb: false,
            })
            .map_err(|_| "invalid UTF-8 in binary json parameter"),
        oids::XML => core::str::from_utf8(bytes)
            .map(Datum::Text)
            .map_err(|_| "invalid UTF-8 in binary xml parameter"),
        oids::JSONB => {
            // jsonb send format: a 1-byte version (0x01) then the JSON text.
            let (&ver, rest) = bytes.split_first().ok_or(wrong)?;
            if ver != 1 {
                return Err("unsupported jsonb binary version");
            }
            core::str::from_utf8(rest)
                .map(|t| Datum::Json {
                    text: t,
                    // The common decoder applies jsonb's parser and
                    // canonicalizer after this wire-level version check.
                    jsonb: false,
                })
                .map_err(|_| "invalid UTF-8 in binary jsonb parameter")
        }
        oids::JSONPATH => {
            let (&version, text) = bytes.split_first().ok_or(wrong)?;
            if version != 1 {
                return Err("unsupported jsonpath binary version");
            }
            core::str::from_utf8(text)
                .map(Datum::Text)
                .map_err(|_| "invalid UTF-8 in binary jsonpath parameter")
        }
        oids::NUMERIC => {
            let mut buffer = crate::util::StackStr::<96>::new();
            binary_numeric_to_str(bytes, &mut buffer)?;
            crate::sql::numeric::Numeric::parse(buffer.as_str(), arena)
                .map(Datum::Numeric)
                .map_err(|_| "binary numeric out of range")
        }
        oids::INET | oids::CIDR => {
            // family (2 = v4, 3 = v6), mask bits, is_cidr flag, address byte
            // count, then the address bytes.
            if bytes.len() < 4 {
                return Err("truncated binary inet/cidr parameter");
            }
            let (family, address_bytes, max_bits) = match (bytes[0], bytes[3] as usize) {
                (2, 4) => (4, 4, 32),
                (3, 16) => (6, 16, 128),
                (2 | 3, _) => return Err("binary inet/cidr address length does not match family"),
                _ => return Err("invalid binary inet/cidr address family"),
            };
            if bytes.len() != 4 + address_bytes {
                return Err("malformed binary inet/cidr parameter");
            }
            if bytes[1] > max_bits {
                return Err("binary inet/cidr mask exceeds address family width");
            }
            let mut addr = [0u8; 16];
            addr[..address_bytes].copy_from_slice(&bytes[4..4 + address_bytes]);
            Ok(if oid == oids::CIDR {
                Datum::Cidr(
                    crate::sql::net::NetAddr::new_cidr(family, bytes[1], addr)
                        .ok_or("binary cidr parameter has host bits set")?,
                )
            } else {
                Datum::Inet(
                    crate::sql::net::NetAddr::new(family, bytes[1], addr)
                        .ok_or("malformed binary inet/cidr parameter")?,
                )
            })
        }
        oids::MACADDR => {
            let b: [u8; 6] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Macaddr(b))
        }
        oids::MACADDR8 => {
            let b: [u8; 8] = bytes.try_into().map_err(|_| wrong)?;
            Ok(Datum::Macaddr8(b))
        }
        // Structured and geometric values share the typed COPY receive codec.
        _ => match crate::sql::types::ColType::from_oid(oid) {
            Some(
                ctype @ (crate::sql::types::ColType::Array(_)
                | crate::sql::types::ColType::Int2Vector
                | crate::sql::types::ColType::OidVector
                | crate::sql::types::ColType::Range(_)
                | crate::sql::types::ColType::Multirange(_)
                | crate::sql::types::ColType::Bit { .. }
                | crate::sql::types::ColType::PgSnapshot
                | crate::sql::types::ColType::TxidSnapshot
                | crate::sql::types::ColType::Geometry(_)),
            ) => crate::sql::exec::decode_binary_field(ctype, bytes, arena)
                .map_err(|_| "invalid binary composite parameter"),
            _ => Err("binary format for this parameter type is not implemented (use text)"),
        },
    }
}

/// Renders a PostgreSQL binary NUMERIC (base-10000 digit groups) into its
/// decimal string form so the existing text parser can build the value.
fn binary_numeric_to_str(
    bytes: &[u8],
    out: &mut crate::util::StackStr<96>,
) -> Result<(), &'static str> {
    use core::fmt::Write as _;
    let wrong = "binary parameter length does not match its type";
    if bytes.len() < 8 {
        return Err(wrong);
    }
    let rd = |o: usize| i16::from_be_bytes([bytes[o], bytes[o + 1]]);
    let ndigits = rd(0) as u16 as usize;
    let weight = rd(2) as i32;
    let sign = rd(4) as u16;
    let dscale = rd(6) as u16;
    let special = matches!(sign, 0xC000 | 0xD000 | 0xF000);
    if bytes.len() != 8 + ndigits * 2
        || !matches!(sign, 0x0000 | 0x4000 | 0xC000 | 0xD000 | 0xF000)
        || dscale & !0x3fff != 0
        || (special && ndigits != 0)
        || (0..ndigits).any(|index| !(0..10_000).contains(&rd(8 + index * 2)))
    {
        return Err(wrong);
    }
    let dscale = dscale as usize;
    if sign == 0xC000 {
        let _ = out.write_str("NaN");
        return finish_numeric(out, wrong);
    }
    if sign == 0xD000 {
        let _ = out.write_str("Infinity");
        return finish_numeric(out, wrong);
    }
    if sign == 0xF000 {
        let _ = out.write_str("-Infinity");
        return finish_numeric(out, wrong);
    }
    let digit = |i: i32| -> i16 {
        if i >= 0 && (i as usize) < ndigits {
            rd(8 + i as usize * 2)
        } else {
            0
        }
    };
    if sign == 0x4000 {
        let _ = out.write_char('-');
    }
    // Integer part: groups at weight..=0 (a leading group prints unpadded).
    if weight < 0 {
        let _ = out.write_char('0');
    } else {
        for i in 0..=weight {
            let d = digit(i);
            if i == 0 {
                let _ = write!(out, "{d}");
            } else {
                let _ = write!(out, "{d:04}");
            }
        }
    }
    // Fractional part: exactly `dscale` decimal digits from the groups past the
    // integer part.
    if dscale > 0 {
        let _ = out.write_char('.');
        let mut written = 0usize;
        let mut gi = weight + 1;
        while written < dscale {
            let d = digit(gi);
            // Each group is 4 decimal digits; emit only up to dscale.
            let take = (dscale - written).min(4);
            let group = alloc_group_digits(d);
            let s = core::str::from_utf8(&group[..take]).expect("ascii digits");
            let _ = out.write_str(s);
            written += take;
            gi += 1;
        }
    }
    finish_numeric(out, wrong)
}

fn finish_numeric(
    out: &crate::util::StackStr<96>,
    wrong: &'static str,
) -> Result<(), &'static str> {
    if out.is_truncated() {
        Err(wrong)
    } else {
        Ok(())
    }
}

/// The four decimal digits of one base-10000 group, zero-padded.
fn alloc_group_digits(d: i16) -> [u8; 4] {
    let v = d.clamp(0, 9999) as u16;
    [
        b'0' + (v / 1000) as u8,
        b'0' + (v / 100 % 10) as u8,
        b'0' + (v / 10 % 10) as u8,
        b'0' + (v % 10) as u8,
    ]
}

/// Writes an error and puts the connection into extended-protocol error
/// recovery (discard until Sync). Free function so callers can hold
/// borrows of other connection fields.
fn ext_parse_err(
    send: &mut FixedBuf,
    phase: &mut Phase,
    error: &crate::sql::parser::ParseError,
    query: &str,
) -> Step {
    let mut responder = Responder::new(send);
    if crate::sql::report_parse_error(&mut responder, error, query).is_err() {
        return Step::Close;
    }
    *phase = Phase::SkipToSync;
    Step::Continue
}

/// Ends an extended-protocol message with an error whose code the caller
/// spells. An engine error goes through [`Conn::extended_engine_error`]
/// instead, which parks an engine wait.
fn ext_err(send: &mut FixedBuf, phase: &mut Phase, code: &str, message: &str) -> Step {
    let mut responder = Responder::new(send);
    if responder.error(code, message).is_err() {
        return Step::Close;
    }
    *phase = Phase::SkipToSync;
    Step::Continue
}

fn ext_sql_err(send: &mut FixedBuf, phase: &mut Phase, error: &SqlError) -> Step {
    let mut responder = Responder::new(send);
    if responder
        .error(error.sqlstate, error.message.as_str())
        .is_err()
    {
        return Step::Close;
    }
    *phase = Phase::SkipToSync;
    Step::Continue
}

/// PostgreSQL's error for a portal name that is not defined.
fn missing_portal(name: &str) -> SqlError {
    crate::sql_err!(
        crate::sql::eval::sqlstate::UNDEFINED_CURSOR,
        "portal \"{}\" does not exist",
        name
    )
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
#[path = "conn/bind_inputs_tests.rs"]
mod bind_inputs_tests;

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
#[path = "conn/result_output_tests.rs"]
mod result_output_tests;
#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
#[path = "conn/sleep_tests.rs"]
mod sleep_tests;

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;

    fn frontend(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut message = Vec::with_capacity(payload.len() + 5);
        message.push(kind);
        message.extend_from_slice(&((payload.len() + 4) as i32).to_be_bytes());
        message.extend_from_slice(payload);
        message
    }

    /// The type bytes of the backend messages in `bytes`.
    fn backend_kinds(mut bytes: &[u8]) -> Vec<u8> {
        let mut kinds = Vec::new();
        while bytes.len() >= 5 {
            kinds.push(bytes[0]);
            let length = i32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
            bytes = &bytes[1 + length..];
        }
        kinds
    }

    fn has_backend_message(mut bytes: &[u8], kind: u8) -> bool {
        while bytes.len() >= 5 {
            if bytes[0] == kind {
                return true;
            }
            let length = i32::from_be_bytes(bytes[1..5].try_into().unwrap());
            if length < 4 || bytes.len() < 1 + length as usize {
                return false;
            }
            bytes = &bytes[1 + length as usize..];
        }
        false
    }

    #[test]
    fn copy_input_batches_frames_larger_than_the_row_buffer() {
        let rows = crate::sql::ROWS_PER_WORKER_TURN + 3;
        for binary in [false, true] {
            let mut config = Config::default_dev();
            config.data_dir = std::env::temp_dir()
                .join(format!(
                    "pos3ql-copy-batches-{}-{binary}",
                    std::process::id()
                ))
                .to_string_lossy()
                .into_owned();
            config.remove_test_data_dir_on_drop();
            config.max_tables = 8;
            config.row_overlay_slots = rows * 2;
            config.copy_line_bytes = 64;
            config.wal_bytes = 4 << 20;
            config.wal_buffer_bytes = 1 << 20;
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut conn = Conn::new(&config, &mut budget).unwrap();
            conn.enter_ready_for_tests(&engine);
            let mut reader = Conn::new(&config, &mut budget).unwrap();
            reader.id = 2;
            reader.enter_ready_for_tests(&engine);

            assert!(conn.recv.append(&frontend(
                wire::FMSG_QUERY,
                b"CREATE TABLE frame_rows (n integer PRIMARY KEY, label text)\0",
            )));
            assert!(matches!(conn.process_message(&mut engine), Step::Continue));
            conn.send.clear();
            let setup = if binary {
                b"COPY frame_rows FROM STDIN (FORMAT binary)\0".as_slice()
            } else {
                b"COPY frame_rows FROM STDIN (FORMAT csv)\0".as_slice()
            };
            assert!(conn.recv.append(&frontend(wire::FMSG_QUERY, setup)));
            assert!(matches!(conn.process_message(&mut engine), Step::Continue));
            assert!(conn.copy.is_some());
            conn.send.clear();

            let mut data = Vec::new();
            let label = b"one\ntwo";
            if binary {
                data.extend_from_slice(b"PGCOPY\n\xff\r\n\0");
                data.extend_from_slice(&[0; 8]);
                for n in 1..=rows as i32 {
                    data.extend_from_slice(&2i16.to_be_bytes());
                    data.extend_from_slice(&4i32.to_be_bytes());
                    data.extend_from_slice(&n.to_be_bytes());
                    data.extend_from_slice(&(label.len() as i32).to_be_bytes());
                    data.extend_from_slice(label);
                }
                data.extend_from_slice(&(-1i16).to_be_bytes());
            } else {
                use core::fmt::Write as _;
                let mut text = String::new();
                for n in 1..=rows {
                    writeln!(&mut text, "{n},\"one\ntwo\"").unwrap();
                }
                data = text.into_bytes();
            }
            // Split the first header or quoted CSV row across frames.
            assert!(
                conn.recv
                    .append(&frontend(wire::FMSG_COPY_DATA, &data[..7]))
            );
            assert!(matches!(conn.process_message(&mut engine), Step::Continue));
            assert!(
                conn.recv
                    .append(&frontend(wire::FMSG_COPY_DATA, &data[7..]))
            );
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(&mut engine)),
                Step::Parked
            ));
            assert_eq!(conn.parked_wait, crate::sql::StatementWait::WorkerTurn);
            assert_eq!(
                conn.copy.as_ref().unwrap().count,
                crate::sql::ROWS_PER_WORKER_TURN as u64
            );
            assert!(reader.recv.append(&frontend(
                wire::FMSG_QUERY,
                b"SELECT count(*) FROM frame_rows\0",
            )));
            assert!(matches!(
                reader.process_message(&mut engine),
                Step::Continue
            ));
            let empty_row = [b'D', 0, 0, 0, 11, 0, 1, 0, 0, 0, 1, b'0'];
            assert!(
                reader
                    .send
                    .readable()
                    .windows(empty_row.len())
                    .any(|bytes| bytes == empty_row)
            );
            assert!(conn.parked_retry_ready(&engine, false));
            crate::mem::guard::forbid_alloc(|| conn.retry_parked(&mut engine, &[0; 16], false))
                .expect("ready for another batch");
            assert!(conn.recv.is_empty());
            assert_eq!(conn.copy.as_ref().unwrap().count, rows as u64);
            assert!(!has_backend_message(
                conn.send.readable(),
                wire::MSG_ERROR_RESPONSE
            ));

            assert!(conn.recv.append(&frontend(wire::FMSG_COPY_DONE, b"")));
            assert!(matches!(conn.process_message(&mut engine), Step::Continue));
            let tag = format!("COPY {rows}\0");
            assert!(
                conn.send
                    .readable()
                    .windows(tag.len())
                    .any(|bytes| bytes == tag.as_bytes())
            );
        }
    }

    #[test]
    fn a_result_stream_resumes_its_position_after_a_worker_turn() {
        let mut config = Config::default_dev();
        config.data_dir = std::env::temp_dir()
            .join(format!("pos3ql-result-turns-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        config.remove_test_data_dir_on_drop();
        config.max_tables = 8;
        config.row_overlay_slots = 128;
        config.conn_send_buffer_bytes = 64 << 10;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut conn = Conn::new(&config, &mut budget).unwrap();
        conn.enter_ready_for_tests(&engine);

        let batch = crate::sql::ROWS_PER_WORKER_TURN;
        let sql = format!(
            "SELECT g FROM generate_series(1, {batch}) g \
             UNION ALL SELECT -1 FROM generate_series(1, 1)\0"
        );
        assert!(
            conn.recv
                .append(&frontend(wire::FMSG_QUERY, sql.as_bytes()))
        );
        assert!(matches!(
            crate::mem::guard::forbid_alloc(|| conn.process_message(&mut engine)),
            Step::Parked
        ));
        assert_eq!(conn.parked_wait, crate::sql::StatementWait::WorkerTurn);
        let kinds = backend_kinds(conn.send.readable());
        assert_eq!(kinds.len(), batch + 1);
        assert_eq!(kinds[0], wire::MSG_ROW_DESCRIPTION);
        assert!(kinds[1..].iter().all(|&kind| kind == wire::MSG_DATA_ROW));
        conn.send.clear();
        crate::mem::guard::forbid_alloc(|| conn.retry_parked(&mut engine, &[0; 16], false))
            .expect("ready for another batch");
        assert_eq!(backend_kinds(conn.send.readable()), b"DCZ");
        assert!(conn.send.readable().windows(2).any(|bytes| bytes == b"-1"));
    }

    #[test]
    fn insert_union_all_uses_a_retained_source() {
        let mut config = Config::default_dev();
        config.data_dir = std::env::temp_dir()
            .join(format!("pos3ql-insert-append-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        config.remove_test_data_dir_on_drop();
        config.max_tables = 8;
        config.row_overlay_slots = 128;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut conn = Conn::new(&config, &mut budget).unwrap();
        conn.enter_ready_for_tests(&engine);
        let source = "SELECT g FROM generate_series(1, 3) g \
                      UNION ALL SELECT g FROM generate_series(4, 6) g";
        let arena = Arena::new(&mut budget, "append plan", 512 << 10).unwrap();
        let select = crate::sql::parser::parse_query(source, &arena).unwrap();
        let reader = crate::sql::query::RetainedSelect::open_write_source(
            engine.test_storage_mut(),
            0,
            select,
            &[],
            &arena,
            &mut Responder::new(&mut conn.send),
        )
        .unwrap();
        assert!(reader.is_some());
        drop(reader);
        conn.send.clear();

        let sql = format!(
            "CREATE TABLE append_target (n integer PRIMARY KEY); \
             INSERT INTO append_target {source}; SELECT sum(n) FROM append_target\0"
        );
        assert!(
            conn.recv
                .append(&frontend(wire::FMSG_QUERY, sql.as_bytes()))
        );
        assert!(matches!(conn.process_message(&mut engine), Step::Continue));
        let messages = conn.send.readable();
        assert!(!has_backend_message(messages, wire::MSG_ERROR_RESPONSE));
        assert!(messages.windows(11).any(|bytes| bytes == b"INSERT 0 6\0"));
        let sum_row = [b'D', 0, 0, 0, 12, 0, 1, 0, 0, 0, 2, b'2', b'1'];
        assert!(
            messages
                .windows(sum_row.len())
                .any(|bytes| bytes == sum_row)
        );
    }

    #[test]
    fn protocol_deadlines_survive_message_boundaries_without_leaking_to_other_connections() {
        fn message(conn: &mut Conn, engine: &mut Engine, kind: u8, payload: &[u8]) {
            let bytes = frontend(kind, payload);
            conn.send.clear();
            assert!(conn.recv.append(&bytes));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(engine)),
                Step::Continue
            ));
            assert!(conn.recv.is_empty());
        }
        let _deadline_scope = crate::sql::query::enter_deadline_scope();
        crate::sql::query::restore_statement_deadline(i64::MAX);
        for mode in [
            crate::config::TransactionMode::Mvcc,
            crate::config::TransactionMode::Locking,
        ] {
            let mut config = Config::default_dev();
            config.data_dir = std::env::temp_dir()
                .join(format!(
                    "pos3ql-protocol-deadlines-{}-{mode:?}",
                    std::process::id()
                ))
                .to_string_lossy()
                .into_owned();
            config.remove_test_data_dir_on_drop();
            config.transaction_mode = mode;
            config.max_tables = 4;
            config.max_connections = 2;
            config.row_overlay_slots = 64;
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut conn = Conn::new(&config, &mut budget).unwrap();
            let mut other = Conn::new(&config, &mut budget).unwrap();
            conn.id = 1;
            other.id = 2;
            conn.enter_ready_for_tests(&engine);
            other.enter_ready_for_tests(&engine);
            conn.guc
                .set_config("statement_timeout", Some("1s"), false)
                .unwrap();
            for boundary in [wire::FMSG_PARSE, wire::FMSG_BIND, wire::FMSG_DESCRIBE] {
                message(
                    &mut conn,
                    &mut engine,
                    wire::FMSG_PARSE,
                    b"s\0SELECT 7\0\0\0",
                );
                assert!(!has_backend_message(
                    conn.send.readable(),
                    wire::MSG_ERROR_RESPONSE
                ));
                let parse_deadline = conn.command_deadline.expect("Parse owns the timer");
                assert_ne!(parse_deadline, 0);
                if boundary != wire::FMSG_PARSE {
                    message(&mut conn, &mut engine, wire::FMSG_SYNC, &[]);
                    assert_eq!(conn.command_deadline, None);
                    if boundary == wire::FMSG_BIND {
                        message(
                            &mut conn,
                            &mut engine,
                            wire::FMSG_BIND,
                            b"p\0s\0\0\0\0\0\0\0",
                        );
                    } else {
                        message(&mut conn, &mut engine, wire::FMSG_DESCRIBE, b"Ss\0");
                    }
                    assert!(conn.command_deadline.is_some());
                }
                conn.command_deadline = Some(i64::MAX);
                message(&mut conn, &mut engine, wire::FMSG_DESCRIBE, b"Ss\0");
                assert_eq!(conn.command_deadline, Some(i64::MAX));
                assert!(!has_backend_message(
                    conn.send.readable(),
                    wire::MSG_ERROR_RESPONSE
                ));
                message(&mut other, &mut engine, wire::FMSG_QUERY, b"SELECT 9\0");
                assert!(!has_backend_message(
                    other.send.readable(),
                    wire::MSG_ERROR_RESPONSE
                ));
                assert_eq!(crate::sql::query::statement_deadline(), i64::MAX);
                conn.command_deadline = Some(i64::MIN);
                if boundary == wire::FMSG_BIND {
                    message(&mut conn, &mut engine, wire::FMSG_EXECUTE, b"p\0\0\0\0\0");
                } else {
                    message(
                        &mut conn,
                        &mut engine,
                        wire::FMSG_BIND,
                        b"p\0s\0\0\0\0\0\0\0",
                    );
                }
                assert!(has_backend_message(
                    conn.send.readable(),
                    wire::MSG_ERROR_RESPONSE
                ));
                assert!(
                    conn.send
                        .readable()
                        .windows(5)
                        .any(|value| value == b"57014")
                );
                assert_eq!(conn.phase, Phase::SkipToSync);
                assert_eq!(conn.command_deadline, None);
                assert_eq!(crate::sql::query::statement_deadline(), i64::MAX);
                message(&mut conn, &mut engine, wire::FMSG_SYNC, &[]);
                message(&mut conn, &mut engine, wire::FMSG_QUERY, b"SELECT 7\0");
                assert!(!has_backend_message(
                    conn.send.readable(),
                    wire::MSG_ERROR_RESPONSE
                ));
                message(&mut conn, &mut engine, wire::FMSG_CLOSE, b"Ss\0");
            }
            for (kind, payload) in [
                (wire::FMSG_PARSE, &b"t\0SELECT 8\0\0\0"[..]),
                (wire::FMSG_BIND, &b"p\0s\0\0\0\0\0\0\0"[..]),
                (wire::FMSG_DESCRIBE, &b"Ss\0"[..]),
                (wire::FMSG_EXECUTE, &b"missing\0\0\0\0\0"[..]),
                (wire::FMSG_FLUSH, &b""[..]),
                (wire::FMSG_CLOSE, &b"Ss\0"[..]),
                (wire::FMSG_SYNC, &b""[..]),
                (wire::FMSG_QUERY, &b"SELECT 99\0"[..]),
            ] {
                message(
                    &mut conn,
                    &mut engine,
                    wire::FMSG_PARSE,
                    b"s\0SELECT 7\0\0\0",
                );
                conn.command_deadline = Some(i64::MIN);
                message(&mut conn, &mut engine, kind, payload);
                assert!(has_backend_message(
                    conn.send.readable(),
                    wire::MSG_ERROR_RESPONSE
                ));
                assert!(
                    conn.send
                        .readable()
                        .windows(5)
                        .any(|value| value == b"57014")
                );
                assert!(!has_backend_message(
                    conn.send.readable(),
                    wire::MSG_DATA_ROW
                ));
                assert_eq!(conn.command_deadline, None);
                if matches!(kind, wire::FMSG_SYNC | wire::FMSG_QUERY) {
                    assert_eq!(conn.phase, Phase::Ready);
                    assert!(conn.portals.iter().all(|portal| !portal.active));
                    assert!(has_backend_message(
                        conn.send.readable(),
                        wire::MSG_READY_FOR_QUERY
                    ));
                } else {
                    assert_eq!(conn.phase, Phase::SkipToSync);
                    message(&mut conn, &mut engine, wire::FMSG_SYNC, &[]);
                }
                message(&mut conn, &mut engine, wire::FMSG_CLOSE, b"Ss\0");
            }
            message(
                &mut conn,
                &mut engine,
                wire::FMSG_PARSE,
                b"paged\0VALUES(1),(2)\0\0\0",
            );
            message(
                &mut conn,
                &mut engine,
                wire::FMSG_BIND,
                b"pp\0paged\0\0\0\0\0\0\0",
            );
            message(
                &mut conn,
                &mut engine,
                wire::FMSG_EXECUTE,
                b"pp\0\0\0\0\x01",
            );
            assert!(has_backend_message(
                conn.send.readable(),
                wire::MSG_DATA_ROW
            ));
            conn.command_deadline = Some(i64::MIN);
            message(
                &mut conn,
                &mut engine,
                wire::FMSG_EXECUTE,
                b"pp\0\0\0\0\x01",
            );
            assert!(has_backend_message(
                conn.send.readable(),
                wire::MSG_ERROR_RESPONSE
            ));
            assert!(!has_backend_message(
                conn.send.readable(),
                wire::MSG_DATA_ROW
            ));
            message(&mut conn, &mut engine, wire::FMSG_SYNC, &[]);
            message(&mut conn, &mut engine, wire::FMSG_CLOSE, b"Spaged\0");
            message(
                &mut conn,
                &mut engine,
                wire::FMSG_QUERY,
                b"CREATE TABLE deadline_copy(id integer)\0",
            );
            for with_row in [false, true] {
                message(
                    &mut conn,
                    &mut engine,
                    wire::FMSG_QUERY,
                    b"COPY deadline_copy FROM STDIN\0",
                );
                let copy = conn.copy.as_mut().expect("COPY transfers its timer");
                assert_ne!(copy.deadline, 0);
                copy.deadline = i64::MIN;
                message(&mut other, &mut engine, wire::FMSG_QUERY, b"SELECT 9\0");
                if with_row {
                    message(&mut conn, &mut engine, wire::FMSG_COPY_DATA, b"1\n");
                }
                message(&mut conn, &mut engine, wire::FMSG_COPY_DONE, &[]);
                assert_eq!(
                    has_backend_message(conn.send.readable(), wire::MSG_ERROR_RESPONSE),
                    with_row
                );
                if with_row {
                    assert!(
                        conn.send
                            .readable()
                            .windows(5)
                            .any(|value| value == b"57014")
                    );
                }
                assert!(conn.copy.is_none());
                assert_eq!(crate::sql::query::statement_deadline(), i64::MAX);
            }
        }
    }

    #[test]
    fn streamed_copy_trigger_handlers_keep_the_owning_session_in_text_and_binary() {
        fn message(conn: &mut Conn, engine: &mut Engine, kind: u8, payload: &[u8]) {
            let bytes = frontend(kind, payload);
            conn.send.clear();
            assert!(conn.recv.append(&bytes));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(engine)),
                Step::Continue
            ));
            assert!(conn.recv.is_empty());
            assert!(
                !has_backend_message(conn.send.readable(), wire::MSG_ERROR_RESPONSE),
                "{}",
                String::from_utf8_lossy(conn.send.readable())
            );
        }
        for mode in [
            crate::config::TransactionMode::Mvcc,
            crate::config::TransactionMode::Locking,
        ] {
            let mut config = Config::default_dev();
            config.data_dir = std::env::temp_dir()
                .join(format!(
                    "pos3ql-copy-handler-session-{}-{mode:?}",
                    std::process::id()
                ))
                .to_string_lossy()
                .into_owned();
            config.remove_test_data_dir_on_drop();
            config.transaction_mode = mode;
            config.max_tables = 4;
            config.max_connections = 2;
            config.row_overlay_slots = 64;
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut conn = Conn::new(&config, &mut budget).unwrap();
            let mut other = Conn::new(&config, &mut budget).unwrap();
            conn.id = 1;
            other.id = 2;
            conn.enter_ready_for_tests(&engine);
            other.enter_ready_for_tests(&engine);
            conn.guc
                .set_config("application_name", Some("copy-owner"), false)
                .unwrap();
            other
                .guc
                .set_config("application_name", Some("other-owner"), false)
                .unwrap();
            let setup = b"CREATE ROLE copy_other; CREATE SCHEMA copy_elsewhere; CREATE TABLE session_copy(id integer); CREATE TABLE session_copy_audit(timing text, level text, owner text, stamp timestamptz, txstamp timestamptz); \
                CREATE FUNCTION session_copy_trigger() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN \
                  BEGIN PERFORM set_config('application_name','rolled-back',false); PERFORM 1/0; \
                  EXCEPTION WHEN division_by_zero THEN \
                    IF current_setting('application_name') <> 'copy-owner' OR current_user <> 'postgres' OR current_schema() <> 'public' THEN RAISE EXCEPTION 'wrong COPY owner'; END IF; \
                    INSERT INTO session_copy_audit VALUES(TG_WHEN,TG_LEVEL,current_setting('application_name'),statement_timestamp(),transaction_timestamp()); \
                  END; RETURN NEW; END$$; \
                CREATE TRIGGER session_copy_bs BEFORE INSERT ON session_copy FOR EACH STATEMENT EXECUTE FUNCTION session_copy_trigger(); \
                CREATE TRIGGER session_copy_br BEFORE INSERT ON session_copy FOR EACH ROW EXECUTE FUNCTION session_copy_trigger(); \
                CREATE TRIGGER session_copy_ar AFTER INSERT ON session_copy FOR EACH ROW EXECUTE FUNCTION session_copy_trigger(); \
                CREATE TRIGGER session_copy_as AFTER INSERT ON session_copy FOR EACH STATEMENT EXECUTE FUNCTION session_copy_trigger()\0";
            message(&mut conn, &mut engine, wire::FMSG_QUERY, setup);
            message(
                &mut other,
                &mut engine,
                wire::FMSG_QUERY,
                b"SET ROLE copy_other; SET search_path TO copy_elsewhere\0",
            );
            for binary in [false, true] {
                message(
                    &mut conn,
                    &mut engine,
                    wire::FMSG_QUERY,
                    if binary {
                        b"COPY session_copy FROM STDIN (FORMAT binary)\0"
                    } else {
                        b"COPY session_copy FROM STDIN\0"
                    },
                );
                message(
                    &mut other,
                    &mut engine,
                    wire::FMSG_QUERY,
                    b"SELECT current_setting('application_name')\0",
                );
                if binary {
                    let mut data = b"PGCOPY\n\xff\r\n\0".to_vec();
                    data.extend_from_slice(&[0; 8]);
                    data.extend_from_slice(&[0, 1, 0, 0, 0, 4, 0, 0, 0, 2, 255, 255]);
                    message(&mut conn, &mut engine, wire::FMSG_COPY_DATA, &data);
                } else {
                    message(&mut conn, &mut engine, wire::FMSG_COPY_DATA, b"1\n");
                }
                message(
                    &mut other,
                    &mut engine,
                    wire::FMSG_QUERY,
                    b"SELECT current_setting('application_name')\0",
                );
                message(&mut conn, &mut engine, wire::FMSG_COPY_DONE, &[]);
                assert!(conn.copy.is_none());
                assert_eq!(
                    conn.guc.get_owned("application_name").unwrap().as_str(),
                    "copy-owner"
                );
                assert_eq!(
                    other.guc.get_owned("application_name").unwrap().as_str(),
                    "other-owner"
                );
            }
            message(&mut conn, &mut engine, wire::FMSG_QUERY, b"SELECT count(*),count(DISTINCT stamp),count(DISTINCT txstamp) FROM session_copy_audit WHERE owner='copy-owner'; SELECT count(*) FROM session_copy\0");
            let audits = [
                wire::MSG_DATA_ROW,
                0,
                0,
                0,
                21,
                0,
                3,
                0,
                0,
                0,
                1,
                b'8',
                0,
                0,
                0,
                1,
                b'2',
                0,
                0,
                0,
                1,
                b'2',
            ];
            let rows = [wire::MSG_DATA_ROW, 0, 0, 0, 11, 0, 1, 0, 0, 0, 1, b'2'];
            assert!(
                conn.send
                    .readable()
                    .windows(audits.len())
                    .any(|found| found == audits)
            );
            assert!(
                conn.send
                    .readable()
                    .windows(rows.len())
                    .any(|found| found == rows)
            );
        }
    }

    #[test]
    fn serialized_domain_input_waits_retain_prefix_and_replay_only_active_effects() {
        fn request(conn: &mut Conn, engine: &mut Engine, text: &str) -> Vec<u8> {
            conn.send.clear();
            let mut payload = text.as_bytes().to_vec();
            payload.push(0);
            assert!(conn.recv.append(&frontend(wire::FMSG_QUERY, &payload)));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(engine)),
                Step::Continue
            ));
            assert!(
                !has_backend_message(conn.send.readable(), wire::MSG_ERROR_RESPONSE),
                "{}",
                String::from_utf8_lossy(conn.send.readable())
            );
            conn.send.readable().to_vec()
        }
        fn contains_value(bytes: &[u8], value: &[u8]) -> bool {
            bytes.windows(value.len()).any(|found| found == value)
        }
        for mode in [
            crate::config::TransactionMode::Mvcc,
            crate::config::TransactionMode::Locking,
        ] {
            let mut config = Config::default_dev();
            config.data_dir = std::env::temp_dir()
                .join(format!(
                    "pos3ql-input-waits-{}-{mode:?}",
                    std::process::id()
                ))
                .to_string_lossy()
                .into_owned();
            config.remove_test_data_dir_on_drop();
            config.transaction_mode = mode;
            config.max_tables = 8;
            config.row_overlay_slots = 128;
            config.max_connections = 3;
            config.prepared_bytes = 32 << 10;
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut writer = Conn::new(&config, &mut budget).unwrap();
            let mut holder = Conn::new(&config, &mut budget).unwrap();
            let mut observer = Conn::new(&config, &mut budget).unwrap();
            writer.id = 1;
            holder.id = 2;
            observer.id = 3;
            writer.enter_ready_for_tests(&engine);
            holder.enter_ready_for_tests(&engine);
            observer.enter_ready_for_tests(&engine);
            request(
                &mut writer,
                &mut engine,
                "CREATE SEQUENCE input_wait_checks; \
                 CREATE TABLE input_wait_audit(value text, draw double precision); \
                 CREATE TABLE input_wait_gate(id integer PRIMARY KEY, hits integer); \
                 CREATE TABLE input_wait_second_gate(id integer PRIMARY KEY, hits integer); \
                 INSERT INTO input_wait_gate VALUES(1,0); INSERT INTO input_wait_second_gate VALUES(2,0); \
                 CREATE TYPE input_wait_choice AS ENUM('a','b'); \
                 CREATE FUNCTION input_wait_allowed(value input_wait_choice) RETURNS boolean LANGUAGE plpgsql AS $$ \
                 DECLARE draw double precision; BEGIN \
                   PERFORM nextval('input_wait_checks'); \
                   PERFORM set_config('application_name',current_setting('application_name')||value::text,false); \
                   draw := random(); \
                   INSERT INTO input_wait_audit VALUES(value::text,draw); \
                   IF value='a' THEN UPDATE input_wait_gate SET hits=hits+1 WHERE id=1; \
                   ELSE UPDATE input_wait_second_gate SET hits=hits+1 WHERE id=2; END IF; \
                   RETURN true; END$$; \
                 CREATE DOMAIN input_wait_domain AS input_wait_choice CHECK(input_wait_allowed(VALUE))",
            );
            for parse in [false, true] {
                for (cancel, timeout) in [(false, false), (true, false), (false, true)] {
                    request(
                        &mut writer,
                        &mut engine,
                        "TRUNCATE input_wait_audit; UPDATE input_wait_gate SET hits=0; UPDATE input_wait_second_gate SET hits=0; \
                         SELECT setval('input_wait_checks',1,false); SET application_name=''; SET lock_timeout='10s'; SELECT setseed(0.5)",
                    );
                    // Separate tables let Locking mode finish the first input
                    // before the second input reaches its conflicting write.
                    request(
                        &mut holder,
                        &mut engine,
                        "BEGIN; UPDATE input_wait_second_gate SET hits=hits WHERE id=2",
                    );
                    writer.send.clear();
                    let sql = "SELECT '{a}'::input_wait_domain[], '{b}'::input_wait_domain[]";
                    let mut payload = Vec::new();
                    if parse {
                        payload.extend_from_slice(b"wait_input\0");
                    }
                    payload.extend_from_slice(sql.as_bytes());
                    payload.push(0);
                    if parse {
                        payload.extend_from_slice(&0u16.to_be_bytes());
                    }
                    assert!(writer.recv.append(&frontend(
                        if parse {
                            wire::FMSG_PARSE
                        } else {
                            wire::FMSG_QUERY
                        },
                        &payload
                    )));
                    let mut original_deadline = None;
                    for attempt in 0..3 {
                        assert!(matches!(
                            crate::mem::guard::forbid_alloc(|| writer.process_message(&mut engine)),
                            Step::Parked
                        ));
                        assert!(writer.send.is_empty());
                        assert!(writer.sqlprep.request_input_waiting());
                        if attempt == 0 {
                            original_deadline = writer.parked_deadline;
                            assert!(original_deadline.is_some());
                        } else {
                            assert_eq!(writer.parked_deadline, original_deadline);
                        }
                    }
                    let state = request(
                        &mut observer,
                        &mut engine,
                        "SELECT last_value::text||':'||is_called::text FROM input_wait_checks",
                    );
                    assert!(
                        contains_value(&state, b"2:true"),
                        "mode {mode:?}, Parse {parse}, cancel {cancel}, timeout {timeout}: {}",
                        String::from_utf8_lossy(&state)
                    );
                    if cancel || timeout {
                        if cancel {
                            assert!(crate::mem::guard::forbid_alloc(
                                || writer.cancel_parked(&mut engine)
                            ));
                        } else {
                            writer.parked_deadline = Some(Instant::now());
                            assert!(matches!(
                                crate::mem::guard::forbid_alloc(
                                    || writer.process_message(&mut engine)
                                ),
                                Step::Continue
                            ));
                        }
                        assert!(contains_value(
                            writer.send.readable(),
                            if cancel { b"57014" } else { b"55P03" }
                        ));
                        if parse {
                            writer.send.clear();
                            assert!(writer.recv.append(&frontend(wire::FMSG_SYNC, &[])));
                            assert!(matches!(
                                writer.process_message(&mut engine),
                                Step::Continue
                            ));
                        }
                    }
                    request(&mut holder, &mut engine, "COMMIT");
                    if !cancel && !timeout {
                        assert!(matches!(
                            crate::mem::guard::forbid_alloc(|| writer.process_message(&mut engine)),
                            Step::Continue
                        ));
                        assert!(!has_backend_message(
                            writer.send.readable(),
                            wire::MSG_ERROR_RESPONSE
                        ));
                        if parse {
                            assert!(has_backend_message(
                                writer.send.readable(),
                                wire::MSG_PARSE_COMPLETE
                            ));
                            writer.send.clear();
                            assert!(writer.recv.append(&frontend(wire::FMSG_SYNC, &[])));
                            assert!(matches!(
                                writer.process_message(&mut engine),
                                Step::Continue
                            ));
                            writer.send.clear();
                            assert!(
                                writer
                                    .recv
                                    .append(&frontend(wire::FMSG_CLOSE, b"Swait_input\0"))
                            );
                            assert!(matches!(
                                writer.process_message(&mut engine),
                                Step::Continue
                            ));
                        }
                    }
                    let state = request(
                        &mut writer,
                        &mut engine,
                        "SELECT currval('input_wait_checks')::text||':'||count(*)::text||':'||current_setting('application_name') FROM input_wait_audit",
                    );
                    assert!(contains_value(
                        &state,
                        if cancel || timeout {
                            b"2:0:"
                        } else {
                            b"2:2:ab"
                        }
                    ));
                }
            }
        }
    }

    #[test]
    fn checked_inputs_keep_completed_cursor_and_statistics_effects_through_lock_retries() {
        fn request(conn: &mut Conn, engine: &mut Engine, text: &str) {
            conn.send.clear();
            let mut payload = text.as_bytes().to_vec();
            payload.push(0);
            assert!(conn.recv.append(&frontend(wire::FMSG_QUERY, &payload)));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(engine)),
                Step::Continue
            ));
            assert!(
                !has_backend_message(conn.send.readable(), wire::MSG_ERROR_RESPONSE),
                "{}",
                String::from_utf8_lossy(conn.send.readable())
            );
        }
        for mode in [
            crate::config::TransactionMode::Mvcc,
            crate::config::TransactionMode::Locking,
        ] {
            for cancel in [false, true] {
                let mut config = Config::default_dev();
                config.data_dir = std::env::temp_dir()
                    .join(format!(
                        "pos3ql-cursor-receipts-{}-{mode:?}-{cancel}",
                        std::process::id()
                    ))
                    .to_string_lossy()
                    .into_owned();
                config.remove_test_data_dir_on_drop();
                config.transaction_mode = mode;
                config.max_tables = 8;
                config.row_overlay_slots = 128;
                config.max_connections = 3;
                config.prepared_bytes = 32 << 10;
                let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
                let mut engine = Engine::new(&config, &mut budget).unwrap();
                let mut writer = Conn::new(&config, &mut budget).unwrap();
                let mut holder = Conn::new(&config, &mut budget).unwrap();
                let mut observer = Conn::new(&config, &mut budget).unwrap();
                writer.id = 1;
                holder.id = 2;
                observer.id = 3;
                writer.enter_ready_for_tests(&engine);
                holder.enter_ready_for_tests(&engine);
                observer.enter_ready_for_tests(&engine);
                request(
                    &mut writer,
                    &mut engine,
                    "CREATE SEQUENCE receipt_checks CACHE 1; \
                     CREATE TABLE receipt_probe(id integer); INSERT INTO receipt_probe VALUES(1); \
                     CREATE TABLE receipt_gate(id integer PRIMARY KEY,hits integer); INSERT INTO receipt_gate VALUES(1,0); \
                     CREATE TYPE receipt_choice AS ENUM('a'); \
                     CREATE FUNCTION receipt_allowed(value receipt_choice) RETURNS boolean LANGUAGE plpgsql AS $$ \
                     DECLARE handle refcursor; fetched bigint; observed bigint; issued bigint; BEGIN \
                       OPEN handle NO SCROLL FOR SELECT nextval('receipt_checks'); \
                       FETCH NEXT FROM handle INTO fetched; CLOSE handle; \
                       observed:=currval('receipt_checks'); issued:=nextval('receipt_checks'); \
                       PERFORM pg_stat_reset_single_table_counters('receipt_probe'::regclass); \
                       UPDATE receipt_gate SET hits=hits+1 WHERE id=1; \
                       RETURN fetched=1 AND observed=1 AND issued=2; END$$; \
                     CREATE DOMAIN receipt_checked AS receipt_choice CHECK(receipt_allowed(VALUE))",
                );
                let probe = engine
                    .publication_storage_for_tests()
                    .find_visible("public", "receipt_probe", 0)
                    .unwrap();
                let sequence = engine
                    .publication_storage_for_tests()
                    .sequence_slot("public", "receipt_checks", 0)
                    .unwrap();
                request(
                    &mut holder,
                    &mut engine,
                    "BEGIN; UPDATE receipt_gate SET hits=hits WHERE id=1",
                );
                writer.send.clear();
                assert!(writer.recv.append(&frontend(
                    wire::FMSG_QUERY,
                    b"SELECT '{a}'::receipt_checked[]\0"
                )));
                assert!(
                    matches!(
                        crate::mem::guard::forbid_alloc(|| writer.process_message(&mut engine)),
                        Step::Parked
                    ),
                    "mode {mode:?}, cancel {cancel}: {}, fatal {:?}",
                    String::from_utf8_lossy(writer.send.readable()),
                    engine.fatal_commit_failure()
                );
                assert!(writer.send.is_empty());
                assert_eq!(
                    writer.cursors.len(),
                    0,
                    "completed CLOSE remains applied while admission waits"
                );
                assert_eq!(
                    engine
                        .publication_storage_for_tests()
                        .relation_cumulative_statistics(
                            engine
                                .publication_storage_for_tests()
                                .select_relation(probe),
                        )
                        .n_tup_ins,
                    0
                );
                request(
                    &mut observer,
                    &mut engine,
                    "INSERT INTO receipt_probe VALUES(2)",
                );
                for _ in 0..2 {
                    assert!(matches!(
                        crate::mem::guard::forbid_alloc(|| writer.process_message(&mut engine)),
                        Step::Parked
                    ));
                    assert!(writer.send.is_empty());
                    assert_eq!(writer.cursors.len(), 0);
                    assert_eq!(
                        engine
                            .publication_storage_for_tests()
                            .sequence_value_for(sequence, 0)
                            .0,
                        2
                    );
                    assert_eq!(
                        engine
                            .publication_storage_for_tests()
                            .relation_cumulative_statistics(
                                engine
                                    .publication_storage_for_tests()
                                    .select_relation(probe),
                            )
                            .n_tup_ins,
                        1,
                        "completed statistics reset must not run again"
                    );
                }
                if cancel {
                    assert!(crate::mem::guard::forbid_alloc(
                        || writer.cancel_parked(&mut engine)
                    ));
                    assert!(
                        writer
                            .send
                            .readable()
                            .windows(5)
                            .any(|state| state == b"57014")
                    );
                }
                request(&mut holder, &mut engine, "COMMIT");
                if !cancel {
                    assert!(matches!(
                        crate::mem::guard::forbid_alloc(|| writer.process_message(&mut engine)),
                        Step::Continue
                    ));
                    assert!(
                        !has_backend_message(writer.send.readable(), wire::MSG_ERROR_RESPONSE),
                        "{}",
                        String::from_utf8_lossy(writer.send.readable())
                    );
                    assert!(has_backend_message(
                        writer.send.readable(),
                        wire::MSG_DATA_ROW
                    ));
                }
                assert!(!writer.guc.seq_session().retains_statement_effects());
                assert_eq!(writer.cursors.len(), 0);
                assert_eq!(
                    writer.cursors.unnamed_name().unwrap().as_str(),
                    "<unnamed portal 2>",
                    "OPEN must allocate its name only once"
                );
                assert_eq!(
                    engine
                        .publication_storage_for_tests()
                        .relation_cumulative_statistics(
                            engine
                                .publication_storage_for_tests()
                                .select_relation(probe),
                        )
                        .n_tup_ins,
                    1
                );
                assert_eq!(
                    engine
                        .publication_storage_for_tests()
                        .sequence_value_for(sequence, 0)
                        .0,
                    2
                );
                request(&mut writer, &mut engine, "SELECT hits FROM receipt_gate");
                let expected = if cancel { b'0' } else { b'1' };
                let frame = [wire::MSG_DATA_ROW, 0, 0, 0, 11, 0, 1, 0, 0, 0, 1, expected];
                assert!(
                    writer
                        .send
                        .readable()
                        .windows(frame.len())
                        .any(|value| value == frame)
                );
            }
        }
    }

    #[test]
    // PostgreSQL 18.6 PREPARE/EXECUTE reference SQL SHA256:
    // 79d26366490991a38ea78b54b9a2c055f6de593702a37f58307054a5e22f20b0.
    fn serialized_domain_inputs_are_bound_once_per_prepared_source() {
        fn message(
            conn: &mut Conn,
            engine: &mut Engine,
            kind: u8,
            payload: &[u8],
            error: bool,
        ) -> Vec<u8> {
            conn.send.clear();
            assert!(conn.recv.append(&frontend(kind, payload)));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(engine)),
                Step::Continue
            ));
            let response = conn.send.readable().to_vec();
            assert_eq!(
                has_backend_message(&response, wire::MSG_ERROR_RESPONSE),
                error,
                "{}",
                String::from_utf8_lossy(&response)
            );
            response
        }
        fn query(conn: &mut Conn, engine: &mut Engine, text: &str) -> Vec<u8> {
            let mut payload = text.as_bytes().to_vec();
            payload.push(0);
            message(conn, engine, wire::FMSG_QUERY, &payload, false)
        }
        fn parse(
            conn: &mut Conn,
            engine: &mut Engine,
            name: &str,
            text: &str,
            error: bool,
        ) -> Vec<u8> {
            let mut payload = name.as_bytes().to_vec();
            payload.push(0);
            payload.extend_from_slice(text.as_bytes());
            payload.push(0);
            payload.extend_from_slice(&0u16.to_be_bytes());
            message(conn, engine, wire::FMSG_PARSE, &payload, error)
        }
        fn first_row(mut bytes: &[u8]) -> String {
            while bytes.len() >= 5 {
                let length = i32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize + 1;
                if bytes[0] == wire::MSG_DATA_ROW {
                    let count = u16::from_be_bytes(bytes[5..7].try_into().unwrap()) as usize;
                    let mut at = 7;
                    let mut row = String::new();
                    for column in 0..count {
                        if column != 0 {
                            row.push('|');
                        }
                        let length = i32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
                        at += 4;
                        if length < 0 {
                            row.push_str("NULL");
                        } else {
                            row.push_str(
                                core::str::from_utf8(&bytes[at..at + length as usize]).unwrap(),
                            );
                            at += length as usize;
                        }
                    }
                    return row;
                }
                bytes = &bytes[length..];
            }
            panic!("missing result row")
        }
        for mode in [
            crate::config::TransactionMode::Mvcc,
            crate::config::TransactionMode::Locking,
        ] {
            let mut config = Config::default_dev();
            config.data_dir = std::env::temp_dir()
                .join(format!(
                    "pos3ql-bound-domain-input-{}-{mode:?}",
                    std::process::id()
                ))
                .to_string_lossy()
                .into_owned();
            config.remove_test_data_dir_on_drop();
            config.transaction_mode = mode;
            config.max_tables = 8;
            config.row_overlay_slots = 128;
            config.max_connections = 1;
            // `bound` and `runtime` from Parse and `sql_bound` from PREPARE
            // share one namespace.
            config.max_prepared = 3;
            config.max_portals = 2;
            config.prepared_bytes = 16 << 10;
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut conn = Conn::new(&config, &mut budget).unwrap();
            conn.enter_ready_for_tests(&engine);
            query(
                &mut conn,
                &mut engine,
                "CREATE SEQUENCE input_checks; CREATE TABLE input_audit(value text); \
                 CREATE TYPE input_choice AS ENUM('a','b'); \
                 CREATE FUNCTION input_allowed(value input_choice) RETURNS boolean LANGUAGE plpgsql AS $$BEGIN \
                   PERFORM nextval('input_checks'); INSERT INTO input_audit VALUES(value::text); RETURN value='a'; END$$; \
                 CREATE DOMAIN checked_choice AS input_choice CHECK(input_allowed(VALUE))",
            );
            assert!(has_backend_message(
                &parse(
                    &mut conn,
                    &mut engine,
                    "bound",
                    "SELECT '{a}'::checked_choice[]",
                    false
                ),
                wire::MSG_PARSE_COMPLETE
            ));
            for _ in 0..2 {
                message(
                    &mut conn,
                    &mut engine,
                    wire::FMSG_DESCRIBE,
                    b"Sbound\0",
                    false,
                );
            }
            for portal in ["first", "second"] {
                let mut bind = portal.as_bytes().to_vec();
                bind.extend_from_slice(b"\0bound\0");
                bind.extend_from_slice(&[0; 6]);
                message(&mut conn, &mut engine, wire::FMSG_BIND, &bind, false);
            }
            message(&mut conn, &mut engine, wire::FMSG_CLOSE, b"Sbound\0", false);
            parse(&mut conn, &mut engine, "bound", "SELECT 99", false);
            for portal in ["first", "second"] {
                let mut describe = vec![b'P'];
                describe.extend_from_slice(portal.as_bytes());
                describe.push(0);
                message(
                    &mut conn,
                    &mut engine,
                    wire::FMSG_DESCRIBE,
                    &describe,
                    false,
                );
                let mut execute = portal.as_bytes().to_vec();
                execute.push(0);
                execute.extend_from_slice(&0u32.to_be_bytes());
                assert_eq!(
                    first_row(&message(
                        &mut conn,
                        &mut engine,
                        wire::FMSG_EXECUTE,
                        &execute,
                        false
                    )),
                    "{a}"
                );
            }
            message(&mut conn, &mut engine, wire::FMSG_SYNC, &[], false);
            assert_eq!(
                first_row(&query(
                    &mut conn,
                    &mut engine,
                    "SELECT currval('input_checks'),count(*) FROM input_audit"
                )),
                "1|1"
            );
            parse(
                &mut conn,
                &mut engine,
                "runtime",
                "SELECT ARRAY['a']::checked_choice[]",
                false,
            );
            for portal in ["first", "second"] {
                let mut bind = portal.as_bytes().to_vec();
                bind.extend_from_slice(b"\0runtime\0");
                bind.extend_from_slice(&[0; 6]);
                message(&mut conn, &mut engine, wire::FMSG_BIND, &bind, false);
                let mut execute = portal.as_bytes().to_vec();
                execute.push(0);
                execute.extend_from_slice(&0u32.to_be_bytes());
                assert_eq!(
                    first_row(&message(
                        &mut conn,
                        &mut engine,
                        wire::FMSG_EXECUTE,
                        &execute,
                        false
                    )),
                    "{a}"
                );
            }
            message(&mut conn, &mut engine, wire::FMSG_SYNC, &[], false);
            query(
                &mut conn,
                &mut engine,
                "PREPARE sql_bound AS SELECT '{a}'::checked_choice[]; EXECUTE sql_bound; EXECUTE sql_bound",
            );
            assert_eq!(
                first_row(&query(
                    &mut conn,
                    &mut engine,
                    "SELECT currval('input_checks'),count(*) FROM input_audit"
                )),
                "4|4"
            );
            message(&mut conn, &mut engine, wire::FMSG_CLOSE, b"Sbound\0", false);
            let error = parse(
                &mut conn,
                &mut engine,
                "bad",
                "SELECT '{b}'::checked_choice[]",
                true,
            );
            assert!(error.windows(5).any(|bytes| bytes == b"23514"));
            assert!(!has_backend_message(&error, wire::MSG_PARSE_COMPLETE));
            message(&mut conn, &mut engine, wire::FMSG_SYNC, &[], false);
            assert_eq!(
                first_row(&query(
                    &mut conn,
                    &mut engine,
                    "SELECT currval('input_checks'),count(*) FROM input_audit"
                )),
                "5|4"
            );
        }
    }

    #[test]
    fn atomic_block_reads_implicit_commit_fires_deferred_triggers_and_rolls_back_errors() {
        fn message(
            conn: &mut Conn,
            engine: &mut Engine,
            kind: u8,
            payload: &[u8],
            error: bool,
        ) -> Vec<u8> {
            conn.send.clear();
            assert!(conn.recv.append(&frontend(kind, payload)));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(engine)),
                Step::Continue
            ));
            let response = conn.send.readable().to_vec();
            assert_eq!(
                has_backend_message(&response, wire::MSG_ERROR_RESPONSE),
                error,
                "{}",
                String::from_utf8_lossy(&response)
            );
            if error {
                assert!(response.windows(5).any(|bytes| bytes == b"23514"));
            }
            response
        }
        fn query(conn: &mut Conn, engine: &mut Engine, sql: &str, error: bool) -> Vec<u8> {
            let mut payload = sql.as_bytes().to_vec();
            payload.push(0);
            message(conn, engine, wire::FMSG_QUERY, &payload, error)
        }
        fn first_value(mut response: &[u8]) -> &str {
            while response.len() >= 5 {
                let length = i32::from_be_bytes(response[1..5].try_into().unwrap()) as usize + 1;
                if response[0] == wire::MSG_DATA_ROW {
                    let bytes = i32::from_be_bytes(response[7..11].try_into().unwrap()) as usize;
                    return core::str::from_utf8(&response[11..11 + bytes]).unwrap();
                }
                response = &response[length..];
            }
            panic!("expected one result row")
        }
        let directory =
            std::env::temp_dir().join(format!("pos3ql-implicit-deferred-{}", std::process::id()));
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.max_tables = 8;
        config.row_overlay_slots = 128;
        config.wal_bytes = 1 << 20;
        config.wal_buffer_bytes = 1 << 16;
        config.remove_test_data_dir_on_drop();
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut conn = Conn::new(&config, &mut budget).unwrap();
        conn.enter_ready_for_tests(&engine);
        query(
            &mut conn,
            &mut engine,
            "CREATE TABLE atomic_commit_rows (id integer); \
             CREATE TABLE atomic_commit_audit (id integer CHECK (id > 0)); \
             CREATE FUNCTION atomic_commit_check() RETURNS trigger LANGUAGE plpgsql AS $$ \
             BEGIN INSERT INTO atomic_commit_audit VALUES (NEW.id); RETURN NEW; END $$; \
             CREATE CONSTRAINT TRIGGER atomic_commit_check AFTER INSERT ON atomic_commit_rows \
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION atomic_commit_check()",
            false,
        );
        for protocol in 0..3 {
            for (id, failed) in [(1, false), (-1, true), (2, false)] {
                let sql = format!("INSERT INTO atomic_commit_rows VALUES ({id})");
                match protocol {
                    0 => {
                        // PostgreSQL commits before the last statement's
                        // tag, so a failed commit reports no tag.
                        let output = query(&mut conn, &mut engine, &sql, failed);
                        let expected: &[u8] = if failed { b"EZ" } else { b"CZ" };
                        assert_eq!(backend_kinds(&output), expected);
                    }
                    1 => {
                        let mut parse = vec![0];
                        parse.extend_from_slice(sql.as_bytes());
                        parse.extend_from_slice(&[0, 0, 0]);
                        message(&mut conn, &mut engine, wire::FMSG_PARSE, &parse, false);
                        message(&mut conn, &mut engine, wire::FMSG_BIND, &[0; 8], false);
                        let executed =
                            message(&mut conn, &mut engine, wire::FMSG_EXECUTE, &[0; 5], false);
                        // Execute reports its tag; Sync commits afterwards.
                        assert_eq!(backend_kinds(&executed), b"C");
                        let output = message(&mut conn, &mut engine, wire::FMSG_SYNC, &[], failed);
                        assert!(output.ends_with(b"Z\0\0\0\x05I"));
                    }
                    _ => {
                        query(
                            &mut conn,
                            &mut engine,
                            "COPY atomic_commit_rows FROM STDIN",
                            false,
                        );
                        message(
                            &mut conn,
                            &mut engine,
                            wire::FMSG_COPY_DATA,
                            format!("{id}\n").as_bytes(),
                            false,
                        );
                        let output =
                            message(&mut conn, &mut engine, wire::FMSG_COPY_DONE, &[], failed);
                        assert!(output.ends_with(b"Z\0\0\0\x05I"));
                    }
                }
                assert_eq!(conn.txn.mode, crate::sql::txn::TxnMode::Idle);
            }
            let expected = ((protocol + 1) * 2).to_string();
            for table in ["atomic_commit_rows", "atomic_commit_audit"] {
                let output = query(
                    &mut conn,
                    &mut engine,
                    &format!("SELECT count(*) FROM {table}"),
                    false,
                );
                assert_eq!(first_value(&output), expected);
            }
        }
        // Only the last statement's tag waits for the commit.
        let output = query(
            &mut conn,
            &mut engine,
            "INSERT INTO atomic_commit_rows VALUES (3); INSERT INTO atomic_commit_rows VALUES (-3)",
            true,
        );
        assert_eq!(backend_kinds(&output), b"CEZ");
        let output = query(
            &mut conn,
            &mut engine,
            "INSERT INTO atomic_commit_rows VALUES (-4); SELECT 1",
            true,
        );
        assert_eq!(backend_kinds(&output), b"CTDEZ");
        // BEGIN makes the Query's implicit transaction explicit, so ROLLBACK
        // also erases the statement before it.
        let output = query(
            &mut conn,
            &mut engine,
            "INSERT INTO atomic_commit_rows VALUES (3); BEGIN; ROLLBACK",
            false,
        );
        assert_eq!(backend_kinds(&output), b"CCCZ");
        let output = query(
            &mut conn,
            &mut engine,
            "SELECT count(*) FROM atomic_commit_audit",
            false,
        );
        assert_eq!(first_value(&output), "6");
    }

    #[test]
    fn prepared_statement_cleanup_keeps_bound_bytes_and_reuses_released_slots() {
        fn message(conn: &mut Conn, engine: &mut Engine, kind: u8, payload: &[u8]) -> Vec<u8> {
            conn.send.clear();
            assert!(conn.recv.append(&frontend(kind, payload)));
            let step = crate::mem::guard::forbid_alloc(|| conn.process_message(engine));
            assert!(matches!(step, Step::Continue));
            let response = conn.send.readable().to_vec();
            assert!(
                !has_backend_message(&response, wire::MSG_ERROR_RESPONSE),
                "{}",
                String::from_utf8_lossy(&response)
            );
            response
        }
        fn parse(conn: &mut Conn, engine: &mut Engine, name: &str, sql: &str) {
            let mut payload = Vec::new();
            payload.extend_from_slice(name.as_bytes());
            payload.push(0);
            payload.extend_from_slice(sql.as_bytes());
            payload.extend_from_slice(&[0, 0, 0]);
            message(conn, engine, wire::FMSG_PARSE, &payload);
        }
        fn bind(conn: &mut Conn, engine: &mut Engine, portal: &str, name: &str) {
            let mut payload = Vec::new();
            payload.extend_from_slice(portal.as_bytes());
            payload.push(0);
            payload.extend_from_slice(name.as_bytes());
            payload.extend_from_slice(&[0; 7]);
            message(conn, engine, wire::FMSG_BIND, &payload);
        }
        for reset in 0..4 {
            let directory = std::env::temp_dir().join(format!(
                "pos3ql-prepared-cleanup-{}-{reset}",
                std::process::id()
            ));
            let mut config = Config::default_dev();
            config.data_dir = directory.to_string_lossy().into_owned();
            config.max_tables = 8;
            config.row_overlay_slots = 128;
            config.max_prepared = 2;
            config.max_portals = 4;
            config.prepared_bytes = 2 << 10;
            config.wal_bytes = 1 << 20;
            config.wal_buffer_bytes = 1 << 16;
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut conn = Conn::new(&config, &mut budget).unwrap();
            conn.enter_ready_for_tests(&engine);
            message(&mut conn, &mut engine, wire::FMSG_QUERY, b"BEGIN\0");
            let name = if reset == 3 { "" } else { "saved" };
            let gap = format!("PREPARE gap AS SELECT 0 /*{}*/\0", "a".repeat(6_000));
            message(&mut conn, &mut engine, wire::FMSG_QUERY, gap.as_bytes());
            let original = format!("SELECT 1 AS original_value /*{}*/", "b".repeat(10_000));
            parse(&mut conn, &mut engine, name, &original);
            bind(&mut conn, &mut engine, "kept", name);
            message(&mut conn, &mut engine, wire::FMSG_CLOSE, b"Sgap\0");
            match reset {
                0 => {
                    message(&mut conn, &mut engine, wire::FMSG_CLOSE, b"Ssaved\0");
                }
                1 => {
                    let output = message(
                        &mut conn,
                        &mut engine,
                        wire::FMSG_QUERY,
                        b"DEALLOCATE ALL\0",
                    );
                    assert!(output.windows(15).any(|bytes| bytes == b"DEALLOCATE ALL\0"));
                }
                2 => {
                    parse(&mut conn, &mut engine, "reset", "DEALLOCATE ALL");
                    bind(&mut conn, &mut engine, "reset_portal", "reset");
                    message(
                        &mut conn,
                        &mut engine,
                        wire::FMSG_EXECUTE,
                        b"reset_portal\0\0\0\0\0",
                    );
                    message(&mut conn, &mut engine, wire::FMSG_CLOSE, b"Preset_portal\0");
                }
                3 => {}
                _ => unreachable!(),
            }
            // The tail is too short until compaction moves the retained SQL.
            let replacement = format!("SELECT 99 AS replacement_value /*{}*/", "c".repeat(5_000));
            parse(&mut conn, &mut engine, name, &replacement);
            let description = message(&mut conn, &mut engine, wire::FMSG_DESCRIBE, b"Pkept\0");
            assert!(
                description
                    .windows(15)
                    .any(|bytes| bytes == b"original_value\0")
            );
            let output = message(
                &mut conn,
                &mut engine,
                wire::FMSG_EXECUTE,
                b"kept\0\0\0\0\0",
            );
            assert!(output.starts_with(&[b'D', 0, 0, 0, 11, 0, 1, 0, 0, 0, 1, b'1']));
            message(&mut conn, &mut engine, wire::FMSG_CLOSE, b"Pkept\0");
            message(
                &mut conn,
                &mut engine,
                wire::FMSG_CLOSE,
                if reset == 3 { b"S\0" } else { b"Ssaved\0" },
            );
            // This text would exceed the pool if the closed portal still held its source.
            parse(&mut conn, &mut engine, "one", &original);
            parse(&mut conn, &mut engine, "two", "SELECT 3");
            message(&mut conn, &mut engine, wire::FMSG_QUERY, b"ROLLBACK\0");
            drop(conn);
            drop(engine);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn parallel_commit_copy_done_retains_its_frame_and_runs_triggers_once() {
        fn message(conn: &mut Conn, engine: &mut Engine, kind: u8, payload: &[u8]) -> Step {
            conn.send.clear();
            assert!(conn.recv.append(&frontend(kind, payload)));
            crate::mem::guard::forbid_alloc(|| conn.process_message(engine))
        }
        fn assert_rows(response: &[u8]) {
            assert!(!has_backend_message(response, wire::MSG_ERROR_RESPONSE));
            for expected in [
                &b"D\0\0\0\x0c\0\x01\0\0\0\x0223"[..],
                &b"D\0\0\0\x10\0\x02\0\0\0\x011\0\0\0\x012"[..],
            ] {
                assert!(
                    response
                        .windows(expected.len())
                        .any(|bytes| bytes == expected),
                    "{}",
                    String::from_utf8_lossy(response)
                );
            }
        }
        const RESULTS: &[u8] = b"SELECT sum(id) FROM copy_pending; \
            SELECT count(*), sum(n) FROM copy_pending_audit\0";
        for mode in [
            crate::config::TransactionMode::Mvcc,
            crate::config::TransactionMode::Locking,
        ] {
            for binary in [false, true] {
                let mode_name = match mode {
                    crate::config::TransactionMode::Mvcc => "mvcc",
                    crate::config::TransactionMode::Locking => "locking",
                };
                let name = format!("copy-done-{mode_name}-{binary}-{}", std::process::id());
                let directory = std::env::temp_dir().join(&name);
                let mut config = Config::default_dev();
                config.transaction_mode = mode;
                config.data_dir = directory.to_string_lossy().into_owned();
                config.max_tables = 8;
                config.row_overlay_slots = 64;
                config.max_connections = 4;
                config.wal_bytes = 1 << 20;
                config.wal_buffer_bytes = 1 << 16;
                config.wal_upload_buffer_bytes = 1 << 16;
                config.object_store_on = true;
                config.object_store_sim = true;
                config.object_store_bucket = name;
                config.wal_upload = true;
                config.wal_upload_sync = true;
                crate::object_store::sim::drop_namespace(&config.object_store_bucket);
                let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
                let mut engine = Engine::new(&config, &mut budget).unwrap();
                let mut conn = Conn::new(&config, &mut budget).unwrap();
                conn.enter_ready_for_tests(&engine);
                // Initial publication populates the simulator's remote fixtures.
                assert!(conn.recv.append(&frontend(
                    wire::FMSG_QUERY,
                    b"CREATE TABLE copy_pending(id integer PRIMARY KEY); \
                          CREATE TABLE copy_pending_audit(n bigint); \
                          CREATE FUNCTION copy_pending_row() RETURNS trigger LANGUAGE plpgsql AS \
                            'BEGIN NEW.id := NEW.id + 10; RETURN NEW; END'; \
                          CREATE FUNCTION copy_pending_statement() RETURNS trigger LANGUAGE plpgsql AS \
                            'BEGIN INSERT INTO copy_pending_audit SELECT count(*) FROM inserted_rows; RETURN NULL; END'; \
                          CREATE TRIGGER copy_pending_row BEFORE INSERT ON copy_pending \
                            FOR EACH ROW EXECUTE FUNCTION copy_pending_row(); \
                          CREATE TRIGGER copy_pending_statement AFTER INSERT ON copy_pending \
                            REFERENCING NEW TABLE AS inserted_rows \
                            FOR EACH STATEMENT EXECUTE FUNCTION copy_pending_statement()\0"
                )));
                assert!(matches!(conn.process_message(&mut engine), Step::Continue));
                assert!(!has_backend_message(
                    conn.send.readable(),
                    wire::MSG_ERROR_RESPONSE
                ));
                engine.commit_wal().unwrap();
                engine.enable_async_durability();
                assert!(matches!(
                    message(
                        &mut conn,
                        &mut engine,
                        wire::FMSG_QUERY,
                        if binary {
                            b"COPY copy_pending FROM STDIN (FORMAT binary) WHERE id > 0\0"
                        } else {
                            b"COPY copy_pending FROM STDIN WHERE id > 0\0"
                        },
                    ),
                    Step::Continue
                ));
                let mut data = Vec::new();
                if binary {
                    data.extend_from_slice(b"PGCOPY\n\xff\r\n\0");
                    data.extend_from_slice(&[0; 8]);
                    for id in [1i32, -1, 2] {
                        data.extend_from_slice(&1i16.to_be_bytes());
                        data.extend_from_slice(&4i32.to_be_bytes());
                        data.extend_from_slice(&id.to_be_bytes());
                    }
                    data.extend_from_slice(&(-1i16).to_be_bytes());
                } else {
                    data.extend_from_slice(b"1\n-1\n2\n");
                }
                for chunk in data.chunks(3) {
                    assert!(matches!(
                        message(&mut conn, &mut engine, wire::FMSG_COPY_DATA, chunk),
                        Step::Continue
                    ));
                }
                assert_eq!(conn.copy.as_ref().unwrap().count, 2);
                assert!(matches!(
                    message(&mut conn, &mut engine, wire::FMSG_COPY_DONE, &[]),
                    Step::Parked
                ));
                let done = frontend(wire::FMSG_COPY_DONE, &[]);
                assert_eq!(conn.recv.readable(), done);
                assert!(conn.send.is_empty());
                assert!(conn.txn.staged_commit().is_some());
                assert!(conn.recv.append(&frontend(wire::FMSG_QUERY, RESULTS)));
                let queued_bytes = conn.recv.len();
                let journal_lsn = engine.journal_lsn();
                for _ in 0..2 {
                    let pending = crate::mem::guard::forbid_alloc(|| {
                        conn.retry_parked(&mut engine, &[0; 16], true).unwrap()
                    });
                    assert_eq!(pending.after, After::Continue);
                    assert!(conn.parked);
                    assert_eq!(conn.recv.len(), queued_bytes);
                    assert!(conn.send.is_empty());
                    assert_eq!(engine.journal_lsn(), journal_lsn);
                }
                // Simulator uploads allocate their remote fixture objects.
                engine.commit_wal().unwrap();
                let pending = crate::mem::guard::forbid_alloc(|| {
                    conn.retry_parked(&mut engine, &[0; 16], true).unwrap()
                });
                assert_eq!(pending.after, After::Continue);
                assert!(!conn.parked);
                assert_eq!(conn.parked_wait, crate::sql::StatementWait::Lock);
                assert!(conn.recv.is_empty());
                assert!(conn.copy.is_none());
                assert!(conn.copy_transition_scratch.is_empty());
                assert!(conn.txn.staged_commit().is_none());
                assert_eq!(
                    conn.send
                        .readable()
                        .windows(7)
                        .filter(|bytes| *bytes == b"COPY 2\0")
                        .count(),
                    1
                );
                assert_rows(conn.send.readable());
                drop(conn);
                drop(engine);
                std::fs::remove_dir_all(&directory).unwrap();
                let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
                let mut engine = Engine::new(&config, &mut budget).unwrap();
                engine.enable_async_durability();
                let mut conn = Conn::new(&config, &mut budget).unwrap();
                conn.enter_ready_for_tests(&engine);
                assert!(matches!(
                    message(&mut conn, &mut engine, wire::FMSG_QUERY, RESULTS),
                    Step::Continue | Step::Parked
                ));
                for _ in 0..64 {
                    if !conn.parked {
                        break;
                    }
                    assert_eq!(conn.parked_wait, crate::sql::StatementWait::ObjectIo);
                    // The simulated remote store allocates its fixture objects.
                    engine.commit_wal().unwrap();
                    let step = crate::mem::guard::forbid_alloc(|| {
                        conn.retry_parked(&mut engine, &[0; 16], true).unwrap()
                    });
                    assert_eq!(step.after, After::Continue);
                }
                assert!(
                    !conn.parked,
                    "recovered COPY query did not finish publication"
                );
                assert_rows(conn.send.readable());
                drop(conn);
                drop(engine);
                std::fs::remove_dir_all(directory).unwrap();
                crate::object_store::sim::drop_namespace(&config.object_store_bucket);
            }
        }
    }

    #[test]
    fn bounded_cache_protocol_waits_resume_or_cancel_without_object_io_retries() {
        fn request(conn: &mut Conn, engine: &mut Engine, sql: &str) {
            conn.send.clear();
            let mut payload = sql.as_bytes().to_vec();
            payload.push(0);
            assert!(conn.recv.append(&frontend(wire::FMSG_QUERY, &payload)));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(engine)),
                Step::Continue
            ));
            assert!(
                !has_backend_message(conn.send.readable(), wire::MSG_ERROR_RESPONSE),
                "{sql}"
            );
        }
        for (extended, cancel, timeout) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (false, false, true),
            (true, false, true),
        ] {
            let name = format!(
                "cache-protocol-{extended}-{cancel}-{timeout}-{}",
                std::process::id()
            );
            let directory = std::env::temp_dir().join(&name);
            let mut config = Config::default_dev();
            config.data_dir = directory.to_string_lossy().into_owned();
            config.memtable_bytes = 1 << 20;
            config.max_tables = 4;
            config.row_overlay_slots = 64;
            config.max_connections = 2;
            config.max_prepared = 2;
            config.max_portals = 2;
            config.txn_rows = 64;
            config.max_ddl_per_transaction = 16;
            config.max_savepoints_per_transaction = 4;
            config.commit_queue_slots = 2;
            config.max_value_indexes = 2;
            config.value_index_rows = 64;
            config.max_prepared_transactions = 1;
            config.wal_bytes = 4 << 20;
            config.wal_buffer_bytes = 1 << 20;
            config.wal_upload_buffer_bytes = 1 << 16;
            config.object_store_on = true;
            config.object_store_sim = true;
            config.object_store_bucket = name;
            config.wal_upload = false;
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut conn = Conn::new(&config, &mut budget).unwrap();
            let mut other = Conn::new(&config, &mut budget).unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let other_client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let role = engine.role_login("postgres").unwrap().identity;
            for (connection, id) in [(&mut conn, 73), (&mut other, 74)] {
                let (server, _) = listener.accept().unwrap();
                server.set_nonblocking(true).unwrap();
                connection.open(server, id).unwrap();
                connection.enter_ready_for_tests(&engine);
                engine
                    .register_backend(
                        id,
                        crate::storage::DatabaseOid::POSTGRES,
                        role,
                        "",
                        None,
                        -1,
                        connection.backend_start,
                        false,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
            }
            request(
                &mut conn,
                &mut engine,
                "CREATE TABLE cache_orders(id integer, note text); INSERT INTO cache_orders SELECT i, repeat('x', 4096) FROM generate_series(1, 20) AS g(i)",
            );
            for _ in 0..10 {
                request(
                    &mut conn,
                    &mut engine,
                    "UPDATE cache_orders SET note = repeat('y', 4096)",
                );
            }
            engine.enable_async_durability();
            other
                .recv
                .append(&frontend(wire::FMSG_QUERY, b"CHECKPOINT\0"));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| other.process_message(&mut engine)),
                Step::Parked
            ));
            assert!(!engine.checkpoint_beat().failed());
            assert!(crate::mem::guard::forbid_alloc(
                || other.cancel_parked(&mut engine)
            ));
            if timeout {
                request(&mut conn, &mut engine, "SET statement_timeout = '1s'");
            }
            conn.send.clear();
            if extended {
                conn.recv.append(&frontend(
                    wire::FMSG_PARSE,
                    b"\0INSERT INTO cache_orders VALUES (21, 'new')\0\0\0",
                ));
                conn.recv
                    .append(&frontend(wire::FMSG_BIND, b"\0\0\0\0\0\0\0\0"));
                conn.recv
                    .append(&frontend(wire::FMSG_EXECUTE, b"\0\0\0\0\0"));
                conn.recv.append(&frontend(wire::FMSG_SYNC, &[]));
                assert!(matches!(conn.process_message(&mut engine), Step::Continue));
                assert!(matches!(conn.process_message(&mut engine), Step::Continue));
            } else {
                conn.recv.append(&frontend(
                    wire::FMSG_QUERY,
                    b"SELECT 17; INSERT INTO cache_orders VALUES (21, 'new'); SELECT 23\0",
                ));
            }
            // A granted row lock can leave time on its original lock timeout.
            // A new cache wait must not keep that reactor deadline alive.
            conn.parked_deadline = Some(Instant::now() + Duration::from_secs(1));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(&mut engine)),
                Step::Parked
            ));
            assert_eq!(conn.parked_wait, crate::sql::StatementWait::CacheCapacity);
            assert_eq!(conn.parked_wait_remaining().is_some(), timeout);
            assert!(!conn.lock_timeout_expired());
            let prefix = conn.send.readable().to_vec();
            assert!(
                crate::mem::guard::forbid_alloc(|| conn.retry_parked(&mut engine, &[0; 16], true))
                    .is_none()
            );
            assert_eq!(conn.send.readable(), prefix);
            request(&mut other, &mut engine, "SELECT count(*) FROM cache_orders");
            if timeout {
                // Let the configured deadline expire without advancing cache
                // capacity or notifying the connection of object I/O.
                std::thread::sleep(
                    conn.parked_wait_remaining().unwrap() + Duration::from_millis(1),
                );
                assert_eq!(conn.parked_wait_remaining(), Some(Duration::ZERO));
                let pending = crate::mem::guard::forbid_alloc(|| {
                    conn.retry_parked(&mut engine, &[0; 16], false)
                })
                .unwrap();
                assert_eq!(pending.after, After::Continue);
                assert!(!conn.parked);
                assert!(
                    conn.send
                        .readable()
                        .windows(b"canceling statement due to statement timeout".len())
                        .any(|bytes| bytes == b"canceling statement due to statement timeout")
                );
                assert!(conn.txn.suspended_statement_deadline().is_none());
            } else if cancel {
                assert!(crate::mem::guard::forbid_alloc(
                    || conn.cancel_parked(&mut engine)
                ));
                assert!(
                    conn.send
                        .readable()
                        .windows(5)
                        .any(|bytes| bytes == b"57014")
                );
                assert!(!conn.parked);
                assert!(conn.txn.suspended_statement_deadline().is_none());
            } else {
                let turn_bound = config.max_tables * config.row_overlay_slots * 8
                    + config.memtable_bytes / (64 << 10) * 4;
                for _ in 0..turn_bound {
                    let before_durable = engine.durable_lsn();
                    engine
                        .advance_wal_publication(
                            Instant::now(),
                            crate::sql::CommitProgressMode::Reactor,
                        )
                        .unwrap();
                    let durable_advanced = engine.durable_lsn() > before_durable;
                    assert!(!engine.checkpoint_beat().failed());
                    if let Some(pending) = crate::mem::guard::forbid_alloc(|| {
                        conn.retry_parked(&mut engine, &[0; 16], durable_advanced)
                    }) {
                        assert_eq!(pending.after, After::Continue);
                    }
                    if !conn.parked {
                        break;
                    }
                }
                assert!(!conn.parked && conn.recv.is_empty());
                assert!(!has_backend_message(
                    conn.send.readable(),
                    wire::MSG_ERROR_RESPONSE
                ));
                assert_eq!(
                    conn.send
                        .readable()
                        .windows(11)
                        .filter(|bytes| *bytes == b"INSERT 0 1\0")
                        .count(),
                    1
                );
                assert!(conn.send.readable().starts_with(&prefix));
            }
            engine.drop_connection(73);
            engine.drop_connection(74);
            drop(conn);
            drop(other);
            drop(client);
            drop(other_client);
            drop(engine);
            std::fs::remove_dir_all(directory).unwrap();
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        }
    }

    #[test]
    fn parallel_checkpoint_protocol_parks_resumes_and_cancels_without_replaying_commands() {
        for (extended, cancel) in [(false, false), (true, false), (false, true)] {
            let name = format!(
                "checkpoint-protocol-{extended}-{cancel}-{}",
                std::process::id()
            );
            let directory = std::env::temp_dir().join(&name);
            let mut config = Config::default_dev();
            config.data_dir = directory.to_string_lossy().into_owned();
            config.max_tables = 4;
            config.row_overlay_slots = 16;
            config.max_connections = 2;
            config.max_prepared = 2;
            config.max_portals = 2;
            config.txn_rows = 16;
            config.max_ddl_per_transaction = 16;
            config.max_savepoints_per_transaction = 4;
            config.commit_queue_slots = 2;
            config.max_value_indexes = 2;
            config.value_index_rows = 16;
            config.max_prepared_transactions = 1;
            config.wal_bytes = 1 << 20;
            config.wal_buffer_bytes = 1 << 16;
            config.wal_upload_buffer_bytes = 1 << 16;
            config.object_store_on = true;
            config.object_store_sim = true;
            config.object_store_bucket = name;
            config.wal_upload = true;
            config.wal_upload_sync = true;
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut conn = Conn::new(&config, &mut budget).unwrap();
            let mut other = Conn::new(&config, &mut budget).unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let other_client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let role = engine.role_login("postgres").unwrap().identity;
            for (connection, id) in [(&mut conn, 73), (&mut other, 74)] {
                let (server, _) = listener.accept().unwrap();
                server.set_nonblocking(true).unwrap();
                connection.open(server, id).unwrap();
                connection.enter_ready_for_tests(&engine);
                engine
                    .register_backend(
                        id,
                        crate::storage::DatabaseOid::POSTGRES,
                        role,
                        "",
                        None,
                        -1,
                        connection.backend_start,
                        false,
                        None,
                        None,
                        None,
                    )
                    .unwrap();
            }
            engine.enable_async_durability();
            if extended {
                conn.recv
                    .append(&frontend(wire::FMSG_PARSE, b"\0CHECKPOINT\0\0\0"));
                conn.recv
                    .append(&frontend(wire::FMSG_BIND, b"\0\0\0\0\0\0\0\0"));
                conn.recv
                    .append(&frontend(wire::FMSG_EXECUTE, b"\0\0\0\0\0"));
                conn.recv.append(&frontend(wire::FMSG_SYNC, &[]));
                conn.recv
                    .append(&frontend(wire::FMSG_QUERY, b"SELECT 17\0"));
            } else {
                conn.recv
                    .append(&frontend(wire::FMSG_QUERY, b"CHECKPOINT; SELECT 17\0"));
            }
            let mut parked = false;
            for _ in 0..4 {
                match crate::mem::guard::forbid_alloc(|| conn.process_message(&mut engine)) {
                    Step::Continue => {}
                    Step::Parked => {
                        parked = true;
                        break;
                    }
                    _ => panic!("CHECKPOINT must park before completion"),
                }
            }
            assert!(parked && conn.parked);
            assert!(!has_backend_message(
                conn.send.readable(),
                wire::MSG_COMMAND_COMPLETE
            ));
            assert!(!has_backend_message(
                conn.send.readable(),
                wire::MSG_ERROR_RESPONSE
            ));
            let pending = crate::mem::guard::forbid_alloc(|| {
                conn.retry_parked(&mut engine, &[0; 16], true).unwrap()
            });
            assert_eq!(pending.after, After::Continue);
            assert!(conn.parked, "an early wakeup must retain the same request");
            other
                .recv
                .append(&frontend(wire::FMSG_QUERY, b"SELECT 23\0"));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| other.process_message(&mut engine)),
                Step::Continue
            ));
            assert!(
                has_backend_message(other.send.readable(), wire::MSG_DATA_ROW),
                "another connection can query while CHECKPOINT waits"
            );
            if cancel {
                assert!(crate::mem::guard::forbid_alloc(
                    || conn.cancel_parked(&mut engine)
                ));
                assert!(!conn.parked && conn.recv.is_empty());
                assert!(
                    conn.send
                        .readable()
                        .windows(5)
                        .any(|bytes| bytes == b"57014")
                );
                assert!(
                    !conn
                        .send
                        .readable()
                        .windows(11)
                        .any(|bytes| bytes == b"CHECKPOINT\0")
                );
                conn.send.clear();
                conn.recv
                    .append(&frontend(wire::FMSG_QUERY, b"SELECT 17\0"));
                assert!(matches!(
                    crate::mem::guard::forbid_alloc(|| conn.process_message(&mut engine)),
                    Step::Continue
                ));
            } else {
                let mut saved = false;
                for _ in 0..128 {
                    engine
                        .advance_wal_publication(
                            std::time::Instant::now(),
                            crate::sql::CommitProgressMode::Reactor,
                        )
                        .unwrap();
                    if engine.checkpoint_beat() == crate::sql::CheckpointBeat::Durable {
                        saved = true;
                        break;
                    }
                }
                assert!(saved);
                let pending = crate::mem::guard::forbid_alloc(|| {
                    conn.retry_parked(&mut engine, &[0; 16], true).unwrap()
                });
                assert_eq!(pending.after, After::Continue);
                assert!(!conn.parked && conn.recv.is_empty());
                assert_eq!(
                    conn.send
                        .readable()
                        .windows(11)
                        .filter(|bytes| *bytes == b"CHECKPOINT\0")
                        .count(),
                    1,
                    "resume completes the original command exactly once"
                );
            }
            assert!(
                conn.send
                    .readable()
                    .windows(13)
                    .any(|bytes| bytes == b"D\0\0\0\x0c\0\x01\0\0\0\x0217")
            );
            assert!(!has_backend_message(
                conn.send.readable(),
                wire::MSG_ERROR_RESPONSE
            ));
            assert!(engine.fatal_commit_failure().is_none());
            engine.drop_connection(73);
            engine.drop_connection(74);
            drop(conn);
            drop(other);
            drop(client);
            drop(other_client);
            drop(engine);
            std::fs::remove_dir_all(directory).unwrap();
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        }
    }

    #[test]
    fn parallel_commit_prepared_protocol_keeps_the_connection_after_resolution() {
        fn request(conn: &mut Conn, engine: &mut Engine, input: &[u8]) -> Vec<u8> {
            conn.send.clear();
            assert!(conn.recv.append(input));
            for _ in 0..32 {
                match crate::mem::guard::forbid_alloc(|| conn.process_message(engine)) {
                    Step::Continue => {}
                    Step::NeedMoreData => break,
                    Step::Parked => {
                        assert!(conn.txn.staged_commit().is_some());
                        for _ in 0..2 {
                            let waiting = crate::mem::guard::forbid_alloc(|| {
                                conn.retry_parked(engine, &[0; 16], true).unwrap()
                            });
                            assert_eq!(waiting.after, After::Continue);
                            assert!(conn.parked && conn.txn.staged_commit().is_some());
                            assert!(!has_backend_message(
                                conn.send.readable(),
                                wire::MSG_ERROR_RESPONSE,
                            ));
                        }
                        // The simulated remote store may allocate fixture objects.
                        engine.commit_wal().unwrap();
                        let pending = crate::mem::guard::forbid_alloc(|| {
                            conn.retry_parked(engine, &[0; 16], true).unwrap()
                        });
                        assert_eq!(
                            pending.after,
                            After::Continue,
                            "response {:?}, fatal {:?}",
                            conn.send.readable(),
                            engine.fatal_commit_failure()
                        );
                    }
                    Step::Close => panic!(
                        "connection closed: response {:?}, fatal {:?}",
                        conn.send.readable(),
                        engine.fatal_commit_failure()
                    ),
                }
                if conn.recv.is_empty() {
                    break;
                }
            }
            assert!(conn.recv.is_empty() && !conn.parked);
            assert!(
                !has_backend_message(conn.send.readable(), wire::MSG_ERROR_RESPONSE),
                "{}",
                String::from_utf8_lossy(conn.send.readable())
            );
            let response = conn.send.readable().to_vec();
            assert_eq!(
                crate::mem::guard::forbid_alloc(|| conn.finish_response(
                    PendingResponse {
                        after: After::Continue,
                        publication_mark: Some(OutputMark::new(0, conn.overflow.written())),
                    },
                    None,
                )),
                After::Continue
            );
            assert!(!conn.is_terminating());
            response
        }
        fn extended(sql: &str, binary: bool) -> Vec<u8> {
            let mut parse = vec![0];
            parse.extend_from_slice(sql.as_bytes());
            parse.extend_from_slice(&[0, 0, 0]);
            let mut input = frontend(wire::FMSG_PARSE, &parse);
            input.extend_from_slice(&frontend(
                wire::FMSG_BIND,
                if binary {
                    b"\0\0\0\0\0\0\0\x01\0\x01"
                } else {
                    b"\0\0\0\0\0\0\0\0"
                },
            ));
            if binary {
                input.extend_from_slice(&frontend(wire::FMSG_DESCRIBE, b"P\0"));
            }
            input.extend_from_slice(&frontend(wire::FMSG_EXECUTE, b"\0\0\0\0\0"));
            input.extend_from_slice(&frontend(wire::FMSG_SYNC, &[]));
            input
        }
        for commit in [false, true] {
            let name = format!("prepared-protocol-{commit}-{}", std::process::id());
            let directory = std::env::temp_dir().join(&name);
            let mut config = Config::default_dev();
            config.data_dir = directory.to_string_lossy().into_owned();
            config.max_tables = 8;
            config.row_overlay_slots = 64;
            config.max_connections = 4;
            config.max_prepared = 2;
            config.max_portals = 2;
            config.txn_rows = 64;
            config.max_ddl_per_transaction = 16;
            config.max_savepoints_per_transaction = 4;
            config.commit_queue_slots = 2;
            config.max_prepared_transactions = 1;
            config.wal_bytes = 1 << 20;
            config.wal_buffer_bytes = 1 << 16;
            config.wal_upload_buffer_bytes = 1 << 16;
            config.object_store_on = true;
            config.object_store_sim = true;
            config.object_store_bucket = name;
            config.wal_upload = true;
            config.wal_upload_sync = true;
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut conn = Conn::new(&config, &mut budget).unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (server, _) = listener.accept().unwrap();
            server.set_nonblocking(true).unwrap();
            conn.open(server, 72).unwrap();
            conn.enter_ready_for_tests(&engine);
            let role = engine.role_login("postgres").unwrap().identity;
            engine
                .register_backend(
                    72,
                    crate::storage::DatabaseOid::POSTGRES,
                    role,
                    "",
                    None,
                    -1,
                    conn.backend_start,
                    false,
                    None,
                    None,
                    None,
                )
                .unwrap();
            conn.recv.append(&frontend(
                wire::FMSG_QUERY,
                b"CREATE TABLE prepared_protocol(id integer PRIMARY KEY, value text); \
                  INSERT INTO prepared_protocol VALUES(1, 'before')\0",
            ));
            assert!(matches!(conn.process_message(&mut engine), Step::Continue));
            engine.commit_wal().unwrap();
            engine.enable_async_durability();
            request(&mut conn, &mut engine, &extended("BEGIN", false));
            request(
                &mut conn,
                &mut engine,
                &extended(
                    "UPDATE prepared_protocol SET value = 'after' WHERE id = 1",
                    false,
                ),
            );
            request(
                &mut conn,
                &mut engine,
                &extended("PREPARE TRANSACTION 'protocol-held'", false),
            );
            request(
                &mut conn,
                &mut engine,
                &extended("SELECT transaction FROM pg_prepared_xacts", true),
            );
            let hidden = request(
                &mut conn,
                &mut engine,
                &frontend(
                    wire::FMSG_QUERY,
                    b"SELECT value FROM prepared_protocol WHERE id = 1\0",
                ),
            );
            assert!(
                hidden
                    .windows(17)
                    .any(|bytes| bytes == b"D\0\0\0\x10\0\x01\0\0\0\x06before")
            );
            let resolution = request(
                &mut conn,
                &mut engine,
                &extended(
                    if commit {
                        "COMMIT PREPARED 'protocol-held'"
                    } else {
                        "ROLLBACK PREPARED 'protocol-held'"
                    },
                    false,
                ),
            );
            let tag: &[u8] = if commit {
                b"COMMIT PREPARED\0"
            } else {
                b"ROLLBACK PREPARED\0"
            };
            assert!(resolution.windows(tag.len()).any(|bytes| bytes == tag));
            let visible = request(
                &mut conn,
                &mut engine,
                &frontend(
                    wire::FMSG_QUERY,
                    b"SELECT value FROM prepared_protocol WHERE id = 1\0",
                ),
            );
            let row: &[u8] = if commit {
                b"D\0\0\0\x0f\0\x01\0\0\0\x05after"
            } else {
                b"D\0\0\0\x10\0\x01\0\0\0\x06before"
            };
            assert!(visible.windows(row.len()).any(|bytes| bytes == row));
            assert!(engine.fatal_commit_failure().is_none());
            assert!(engine.take_backend_signal().is_none());
            engine.drop_connection(72);
            drop(conn);
            drop(engine);
            std::fs::remove_dir_all(directory).unwrap();
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        }
    }

    #[test]
    fn copy_transition_values_survive_chunks_and_release_after_errors_and_rollback() {
        fn message(
            conn: &mut Conn,
            engine: &mut Engine,
            kind: u8,
            payload: &[u8],
            error: bool,
        ) -> Vec<u8> {
            conn.send.clear();
            assert!(conn.recv.append(&frontend(kind, payload)));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(engine)),
                Step::Continue
            ));
            let output = conn.send.readable().to_vec();
            assert_eq!(
                has_backend_message(&output, wire::MSG_ERROR_RESPONSE),
                error,
                "{}",
                String::from_utf8_lossy(&output)
            );
            output
        }
        fn query(conn: &mut Conn, engine: &mut Engine, sql: &str) -> Vec<u8> {
            let mut payload = sql.as_bytes().to_vec();
            payload.push(0);
            message(conn, engine, wire::FMSG_QUERY, &payload, false)
        }
        fn rows(mut output: &[u8]) -> Vec<String> {
            let mut rows = Vec::new();
            while !output.is_empty() {
                let length = i32::from_be_bytes(output[1..5].try_into().unwrap()) as usize + 1;
                if output[0] == wire::MSG_DATA_ROW {
                    let mut values = Vec::new();
                    let mut at = 7;
                    let count = u16::from_be_bytes(output[5..7].try_into().unwrap());
                    for _ in 0..count {
                        let size = i32::from_be_bytes(output[at..at + 4].try_into().unwrap());
                        at += 4;
                        if size < 0 {
                            values.push("NULL".to_string());
                        } else {
                            values.push(
                                core::str::from_utf8(&output[at..at + size as usize])
                                    .unwrap()
                                    .to_string(),
                            );
                            at += size as usize;
                        }
                    }
                    rows.push(values.join("|"));
                }
                output = &output[length..];
            }
            rows
        }
        let directory =
            std::env::temp_dir().join(format!("pos3ql-copy-values-{}", std::process::id()));
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.max_tables = 8;
        config.row_overlay_slots = 64;
        config.copy_transition_bytes = 32;
        config.wal_bytes = 1 << 20;
        config.wal_buffer_bytes = 1 << 16;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut conn = Conn::new(&config, &mut budget).unwrap();
        conn.enter_ready_for_tests(&engine);
        query(
            &mut conn,
            &mut engine,
            "CREATE TABLE copy_values(id integer, label text); \
             CREATE TABLE copy_values_audit(labels text); \
             CREATE TABLE copy_values_plain(id integer, label text); \
             CREATE FUNCTION copy_values_before() RETURNS trigger LANGUAGE plpgsql AS \
               'BEGIN NEW.label := upper(NEW.label); RETURN NEW; END'; \
             CREATE FUNCTION copy_values_after() RETURNS trigger LANGUAGE plpgsql AS \
               'BEGIN UPDATE copy_values SET label = label || '':changed'' WHERE id < NEW.id; RETURN NULL; END'; \
             CREATE FUNCTION copy_values_statement() RETURNS trigger LANGUAGE plpgsql AS \
               'BEGIN INSERT INTO copy_values_audit SELECT string_agg(label, '','' ORDER BY id) FROM inserted_rows; RETURN NULL; END'; \
             CREATE TRIGGER copy_values_before BEFORE INSERT ON copy_values FOR EACH ROW EXECUTE FUNCTION copy_values_before(); \
             CREATE TRIGGER copy_values_after AFTER INSERT ON copy_values FOR EACH ROW EXECUTE FUNCTION copy_values_after(); \
             CREATE TRIGGER copy_values_statement AFTER INSERT ON copy_values REFERENCING NEW TABLE AS inserted_rows \
               FOR EACH STATEMENT EXECUTE FUNCTION copy_values_statement()",
        );
        query(&mut conn, &mut engine, "BEGIN; SAVEPOINT before_copy");
        query(&mut conn, &mut engine, "COPY copy_values FROM STDIN");
        message(
            &mut conn,
            &mut engine,
            wire::FMSG_COPY_DATA,
            b"1\tone\n2\t",
            false,
        );
        let mut oversized = vec![b'x'; 80];
        oversized.push(b'\n');
        message(
            &mut conn,
            &mut engine,
            wire::FMSG_COPY_DATA,
            &oversized,
            false,
        );
        let output = message(&mut conn, &mut engine, wire::FMSG_COPY_DONE, b"", true);
        assert!(output.windows(5).any(|bytes| bytes == b"54000"));
        assert!(String::from_utf8_lossy(&output).contains("copy_transition_bytes"));
        assert!(conn.copy_transition_scratch.is_empty());
        query(&mut conn, &mut engine, "ROLLBACK TO SAVEPOINT before_copy");
        assert_eq!(
            rows(&query(
                &mut conn,
                &mut engine,
                "SELECT count(*) FROM copy_values; SELECT count(*) FROM copy_values_audit"
            )),
            ["0", "0"]
        );
        query(&mut conn, &mut engine, "COPY copy_values FROM STDIN");
        message(&mut conn, &mut engine, wire::FMSG_COPY_DATA, b"1\to", false);
        message(
            &mut conn,
            &mut engine,
            wire::FMSG_COPY_DATA,
            b"ne\n2\ttwo\n",
            false,
        );
        message(&mut conn, &mut engine, wire::FMSG_COPY_DONE, b"", false);
        assert!(conn.copy_transition_scratch.is_empty());
        assert_eq!(
            rows(&query(
                &mut conn,
                &mut engine,
                "SELECT labels FROM copy_values_audit"
            )),
            ["ONE,TWO"]
        );
        assert_eq!(
            rows(&query(
                &mut conn,
                &mut engine,
                "SELECT id, label FROM copy_values ORDER BY id"
            )),
            ["1|ONE:changed", "2|TWO"]
        );
        query(&mut conn, &mut engine, "ROLLBACK");
        assert_eq!(
            rows(&query(
                &mut conn,
                &mut engine,
                "SELECT count(*) FROM copy_values; SELECT count(*) FROM copy_values_audit"
            )),
            ["0", "0"]
        );
        query(&mut conn, &mut engine, "COPY copy_values FROM STDIN");
        message(
            &mut conn,
            &mut engine,
            wire::FMSG_COPY_DATA,
            b"9\tnine\n",
            false,
        );
        message(&mut conn, &mut engine, wire::FMSG_COPY_DONE, b"", false);
        assert_eq!(
            rows(&query(
                &mut conn,
                &mut engine,
                "SELECT labels FROM copy_values_audit"
            )),
            ["NINE"]
        );
        query(&mut conn, &mut engine, "COPY copy_values FROM STDIN");
        message(
            &mut conn,
            &mut engine,
            wire::FMSG_COPY_DATA,
            b"8\tother\n",
            false,
        );
        message(
            &mut conn,
            &mut engine,
            wire::FMSG_COPY_FAIL,
            b"cancelled\0",
            true,
        );
        assert!(conn.copy_transition_scratch.is_empty());
        assert_eq!(
            rows(&query(
                &mut conn,
                &mut engine,
                "SELECT id, label FROM copy_values ORDER BY id"
            )),
            ["9|NINE"]
        );
        query(&mut conn, &mut engine, "COPY copy_values_plain FROM STDIN");
        let mut plain = b"1\t".to_vec();
        plain.extend_from_slice(&[b'z'; 80]);
        plain.push(b'\n');
        message(&mut conn, &mut engine, wire::FMSG_COPY_DATA, &plain, false);
        assert!(conn.copy_transition_scratch.is_empty());
        message(&mut conn, &mut engine, wire::FMSG_COPY_DONE, b"", false);
        assert_eq!(
            rows(&query(
                &mut conn,
                &mut engine,
                "SELECT count(*) FROM copy_values_plain"
            )),
            ["1"]
        );
        drop(conn);
        drop(engine);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn parse_failures_report_postgresql_cursor_positions_over_the_whole_query() {
        fn error_fields(mut bytes: &[u8]) -> Vec<(u8, String)> {
            while bytes[0] != wire::MSG_ERROR_RESPONSE {
                let length = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
                bytes = &bytes[length + 1..];
            }
            let length = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
            bytes[5..length]
                .split(|byte| *byte == 0)
                .filter(|field| !field.is_empty())
                .map(|field| (field[0], String::from_utf8(field[1..].to_vec()).unwrap()))
                .collect()
        }
        let mut config = Config::default_dev();
        config.data_dir = std::env::temp_dir()
            .join(format!("pos3ql-parse-cursor-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        config.remove_test_data_dir_on_drop();
        config.max_tables = 4;
        config.max_connections = 1;
        config.row_overlay_slots = 64;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut conn = Conn::new(&config, &mut budget).unwrap();
        conn.enter_ready_for_tests(&engine);
        // Expected fields were captured from PostgreSQL 18.6.
        let cases: [(u8, &str, &str, &str, Option<&str>); 7] = [
            (
                wire::FMSG_QUERY,
                "SELECT 1;\nSELECT 'ü' +\nFROM x",
                "42601",
                "syntax error at or near \"FROM\"",
                Some("24"),
            ),
            (
                wire::FMSG_QUERY,
                "SELECT 1; SELECT 'é' FROM WHERE; SELECT 2",
                "42601",
                "syntax error at or near \"WHERE\"",
                Some("27"),
            ),
            (
                wire::FMSG_QUERY,
                "SELECT 1 + -- trailing comment",
                "42601",
                "syntax error at end of input",
                Some("31"),
            ),
            (
                wire::FMSG_QUERY,
                "SELECT 'é', 'abc",
                "42601",
                "unterminated quoted string at or near \"'abc\"",
                Some("13"),
            ),
            (
                wire::FMSG_PARSE,
                "SELECT 'é' FROM WHERE",
                "42601",
                "syntax error at or near \"WHERE\"",
                Some("17"),
            ),
            (
                wire::FMSG_PARSE,
                "SELECT 1; SELEC 2",
                "42601",
                "syntax error at or near \"SELEC\"",
                Some("11"),
            ),
            (
                wire::FMSG_PARSE,
                "SELECT 1; SELECT 2",
                "42601",
                "cannot insert multiple commands into a prepared statement",
                None,
            ),
        ];
        for (kind, query, sqlstate, message, position) in cases {
            let mut payload = Vec::new();
            if kind == wire::FMSG_PARSE {
                payload.push(0);
            }
            payload.extend_from_slice(query.as_bytes());
            payload.push(0);
            if kind == wire::FMSG_PARSE {
                payload.extend_from_slice(&0u16.to_be_bytes());
            }
            conn.send.clear();
            assert!(conn.recv.append(&frontend(kind, &payload)));
            if kind == wire::FMSG_PARSE {
                assert!(conn.recv.append(&frontend(wire::FMSG_SYNC, &[])));
            }
            while !conn.recv.is_empty() {
                assert!(matches!(
                    crate::mem::guard::forbid_alloc(|| conn.process_message(&mut engine)),
                    Step::Continue
                ));
            }
            let fields = error_fields(conn.send.readable());
            let field = |code: u8| {
                fields
                    .iter()
                    .find(|(field, _)| *field == code)
                    .map(|(_, value)| value.as_str())
            };
            assert_eq!(field(b'C'), Some(sqlstate), "{query}");
            assert_eq!(field(b'M'), Some(message), "{query}");
            assert_eq!(field(b'P'), position, "{query}");
            assert_eq!(field(b'p'), None, "{query}");
            assert_eq!(field(b'q'), None, "{query}");
        }
    }

    /// One simple query that prepares, runs, lists and deallocates a SQL
    /// statement with every parameter PostgreSQL allows, as
    /// `tests/external/parameter_capacity_diff.py` sends it.
    fn wide_sql_prepare_query() -> String {
        let mut sql = String::with_capacity(MAX_BIND_PARAMS * 13);
        sql.push_str("PREPARE sql_wide (");
        for index in 0..MAX_BIND_PARAMS {
            if index != 0 {
                sql.push(',');
            }
            sql.push_str("integer");
        }
        sql.push_str(") AS SELECT $");
        let _ = core::fmt::Write::write_fmt(&mut sql, format_args!("{MAX_BIND_PARAMS}"));
        sql.push_str("; EXECUTE sql_wide (");
        for index in 0..MAX_BIND_PARAMS {
            if index != 0 {
                sql.push(',');
            }
            sql.push_str(if index + 1 == MAX_BIND_PARAMS {
                "42"
            } else {
                "NULL"
            });
        }
        sql.push_str("); SELECT cardinality(parameter_types) FROM pg_prepared_statements WHERE name = 'sql_wide'; DEALLOCATE sql_wide");
        sql
    }

    /// The bytes [`wide_sql_prepare_query`]'s statement needs:
    /// its whole query string, which holds the statement's text once, and a
    /// four-byte type OID per parameter and per result column.
    const WIDE_SQL_PREPARE_QUERY_BYTES: usize = 852_118;
    const WIDE_SQL_PREPARE_BYTES: usize = WIDE_SQL_PREPARE_QUERY_BYTES + MAX_BIND_PARAMS * 4 + 4;

    fn wide_parameter_config(directory: &std::path::Path, prepared_bytes: usize) -> Config {
        let _ = std::fs::remove_dir_all(directory);
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.max_tables = 8;
        config.row_overlay_slots = 128;
        config.wal_bytes = 1 << 20;
        config.wal_buffer_bytes = 1 << 16;
        config.conn_recv_buffer_bytes = 2 << 20;
        config.conn_send_buffer_bytes = 1 << 20;
        config.sql_arena_bytes = 32 << 20;
        config.max_prepared = 4;
        config.max_portals = 4;
        config.prepared_bytes = prepared_bytes;
        config.portal_bytes = 512 << 10;
        config
    }

    /// Runs [`wide_sql_prepare_query`] and returns the response.
    fn run_wide_sql_prepare(connection: &mut Conn, engine: &mut Engine) -> Vec<u8> {
        let mut query_message = wide_sql_prepare_query().into_bytes();
        query_message.push(0);
        assert!(
            connection
                .recv
                .append(&frontend(wire::FMSG_QUERY, &query_message))
        );
        let step = crate::mem::guard::forbid_alloc(|| connection.process_message(engine));
        assert!(matches!(step, Step::Continue));
        let response = connection.send.readable().to_vec();
        connection.send.clear();
        response
    }

    /// `pg_prepared_statements` shows a SQL PREPARE's whole query string, so
    /// its record holds that string, with the statement's own text inside
    /// it, and its type OIDs. All ten budget contributions can fund the
    /// single statement. A pool below the exact byte count reports 54000.
    #[test]
    fn a_wide_sql_prepare_needs_its_query_string_and_type_oids_only() {
        assert_eq!(wide_sql_prepare_query().len(), WIDE_SQL_PREPARE_QUERY_BYTES);
        let directory =
            std::env::temp_dir().join(format!("pos3ql-wide-prepare-{}", std::process::id()));
        for (prepared_bytes, fits) in [
            ((WIDE_SQL_PREPARE_BYTES - 1) / 10, false),
            (WIDE_SQL_PREPARE_BYTES.div_ceil(10), true),
        ] {
            let config = wide_parameter_config(&directory, prepared_bytes);
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
            let mut engine = Engine::new(&config, &mut budget).expect("engine");
            let mut connection = Conn::new(&config, &mut budget).expect("connection");
            connection.enter_ready_for_tests(&engine);
            let response = run_wide_sql_prepare(&mut connection, &mut engine);
            let text = String::from_utf8_lossy(&response);
            assert_eq!(
                has_backend_message(&response, wire::MSG_ERROR_RESPONSE),
                !fits,
                "{prepared_bytes}: {text}"
            );
            if fits {
                assert!(response.windows(5).any(|bytes| bytes == b"65535"));
            } else {
                assert!(
                    text.contains(
                        "prepared statement text and type metadata exceed the session's prepared_bytes pool"
                    ),
                    "{text}"
                );
            }
            drop(connection);
            drop(engine);
            std::fs::remove_dir_all(&directory).unwrap();
        }
    }

    #[test]
    fn parse_bind_and_execute_share_the_complete_statement_parameter_width() {
        let directory =
            std::env::temp_dir().join(format!("pos3ql-wide-bind-{}", std::process::id()));
        let query = format!("SELECT ${MAX_BIND_PARAMS}::integer");
        // The named wire statement stays live through the later SQL PREPARE.
        let wire_statement_bytes = query.len() + (MAX_BIND_PARAMS + 1) * size_of::<u32>();
        let prepared_bytes = (wire_statement_bytes + WIDE_SQL_PREPARE_BYTES).div_ceil(10);
        let config = wide_parameter_config(&directory, prepared_bytes);
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).expect("engine");
        let mut connection = Conn::new(&config, &mut budget).expect("connection");
        connection.enter_ready_for_tests(&engine);

        let mut parse = Vec::new();
        parse.extend_from_slice(b"wide_statement\0");
        parse.extend_from_slice(query.as_bytes());
        parse.push(0);
        parse.extend_from_slice(&(MAX_BIND_PARAMS as u16).to_be_bytes());
        for _ in 0..MAX_BIND_PARAMS {
            parse.extend_from_slice(&crate::sql::types::oid::INT4.to_be_bytes());
        }
        connection.recv.append(&frontend(wire::FMSG_PARSE, &parse));
        let step = crate::mem::guard::forbid_alloc(|| connection.process_message(&mut engine));
        assert!(matches!(step, Step::Continue));
        assert_eq!(
            connection.send.readable(),
            &[wire::MSG_PARSE_COMPLETE, 0, 0, 0, 4]
        );
        connection.send.clear();

        let mut describe = Vec::new();
        describe.extend_from_slice(b"Swide_statement\0");
        connection
            .recv
            .append(&frontend(wire::FMSG_DESCRIBE, &describe));
        let step = crate::mem::guard::forbid_alloc(|| connection.process_message(&mut engine));
        assert!(matches!(step, Step::Continue));
        let response = connection.send.readable();
        assert_eq!(response[0], wire::MSG_PARAMETER_DESCRIPTION);
        assert_eq!(
            u16::from_be_bytes(response[5..7].try_into().unwrap()) as usize,
            MAX_BIND_PARAMS
        );
        connection.send.clear();

        let mut bind = Vec::new();
        bind.extend_from_slice(b"wide_portal\0wide_statement\0");
        bind.extend_from_slice(&(MAX_BIND_PARAMS as u16).to_be_bytes());
        for _ in 0..MAX_BIND_PARAMS {
            bind.extend_from_slice(&0i16.to_be_bytes());
        }
        bind.extend_from_slice(&(MAX_BIND_PARAMS as u16).to_be_bytes());
        for index in 0..MAX_BIND_PARAMS {
            if index + 1 == MAX_BIND_PARAMS {
                bind.extend_from_slice(&2i32.to_be_bytes());
                bind.extend_from_slice(b"42");
            } else {
                bind.extend_from_slice(&(-1i32).to_be_bytes());
            }
        }
        bind.extend_from_slice(&0i16.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_BIND, &bind));
        let step = crate::mem::guard::forbid_alloc(|| connection.process_message(&mut engine));
        assert!(matches!(step, Step::Continue));
        assert_eq!(
            connection.send.readable(),
            &[wire::MSG_BIND_COMPLETE, 0, 0, 0, 4]
        );
        connection.send.clear();

        let mut execute = Vec::new();
        execute.extend_from_slice(b"wide_portal\0");
        execute.extend_from_slice(&0i32.to_be_bytes());
        connection
            .recv
            .append(&frontend(wire::FMSG_EXECUTE, &execute));
        let step = crate::mem::guard::forbid_alloc(|| connection.process_message(&mut engine));
        assert!(matches!(step, Step::Continue));
        let response = connection.send.readable();
        assert_eq!(response[0], wire::MSG_DATA_ROW);
        let frame_len = i32::from_be_bytes(response[1..5].try_into().unwrap()) as usize + 1;
        let row = &response[..frame_len];
        assert_eq!(u16::from_be_bytes(row[5..7].try_into().unwrap()), 1);
        assert_eq!(i32::from_be_bytes(row[7..11].try_into().unwrap()), 2);
        assert_eq!(&row[11..13], b"42");
        assert_eq!(frame_len, 13);

        connection.send.clear();
        connection.recv.append(&frontend(wire::FMSG_SYNC, b""));
        let step = crate::mem::guard::forbid_alloc(|| connection.process_message(&mut engine));
        assert!(matches!(step, Step::Continue));
        connection.send.clear();

        let mut too_wide_parse = Vec::new();
        too_wide_parse.extend_from_slice(b"overwide_statement\0");
        too_wide_parse
            .extend_from_slice(format!("SELECT ${}::integer", MAX_BIND_PARAMS + 1).as_bytes());
        too_wide_parse.push(0);
        too_wide_parse.extend_from_slice(&0i16.to_be_bytes());
        connection
            .recv
            .append(&frontend(wire::FMSG_PARSE, &too_wide_parse));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert!(
            connection
                .send
                .readable()
                .windows(5)
                .any(|bytes| bytes == b"54000")
        );

        connection.send.clear();
        connection.recv.append(&frontend(wire::FMSG_SYNC, b""));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let response = run_wide_sql_prepare(&mut connection, &mut engine);
        let response = response.as_slice();
        assert!(
            !has_backend_message(response, wire::MSG_ERROR_RESPONSE),
            "{}",
            String::from_utf8_lossy(response)
        );
        assert!(response.windows(2).any(|bytes| bytes == b"42"));
        assert!(response.windows(5).any(|bytes| bytes == b"65535"));
        assert!(connection.sqlprep.find("wide_statement").is_some());

        drop(connection);
        drop(engine);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn function_call(function: i32, arguments: &[&[u8]], binary_result: bool) -> Vec<u8> {
        let payload_len = 4
            + 2
            + 2
            + 2
            + arguments
                .iter()
                .map(|argument| 4 + argument.len())
                .sum::<usize>()
            + 2;
        let mut message = Vec::with_capacity(payload_len + 5);
        message.push(wire::FMSG_FUNCTION_CALL);
        message.extend_from_slice(&((payload_len + 4) as i32).to_be_bytes());
        message.extend_from_slice(&function.to_be_bytes());
        message.extend_from_slice(&1i16.to_be_bytes());
        message.extend_from_slice(&1i16.to_be_bytes());
        message.extend_from_slice(&(arguments.len() as i16).to_be_bytes());
        for argument in arguments {
            message.extend_from_slice(&(argument.len() as i32).to_be_bytes());
            message.extend_from_slice(argument);
        }
        message.extend_from_slice(&i16::from(binary_result).to_be_bytes());
        message
    }

    #[test]
    fn fast_path_large_objects_use_postgresql_function_call_frames() {
        let directory = crate::config::unique_test_dir("fast-path");
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.object_store_on = true;
        config.object_store_sim = true;
        config.wal_upload = true;
        config.wal_upload_sync = true;
        config.block_cache_bytes = 0;
        config.disk_cache_bytes = 0;
        config.object_store_bucket = directory
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        config.max_tables = 8;
        config.row_overlay_slots = 256;
        config.large_object_pages = 64;
        config.wal_bytes = 1 << 20;
        config.wal_buffer_bytes = 1 << 16;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).expect("engine");
        let mut connection = Conn::new(&config, &mut budget).expect("connection");
        connection.enter_ready_for_tests(&engine);

        let mut query = vec![wire::FMSG_QUERY];
        query.extend_from_slice(&13i32.to_be_bytes());
        query.extend_from_slice(b"SELECT 1\0");
        connection.recv.append(&query);
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let requested = 98_765u32.to_be_bytes();
        connection
            .recv
            .append(&function_call(3457, &[&requested, b"fast-path"], true));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert_eq!(
            connection.send.readable(),
            &[
                wire::MSG_FUNCTION_CALL_RESPONSE,
                0,
                0,
                0,
                12,
                0,
                0,
                0,
                4,
                0,
                1,
                0x81,
                0xcd,
                wire::MSG_READY_FOR_QUERY,
                0,
                0,
                0,
                5,
                b'I',
            ]
        );

        assert!(engine.checkpoint().expect("large-object checkpoint"));

        connection.send.clear();
        connection
            .recv
            .append(&function_call(3458, &[&requested], true));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        let response = connection.send.readable();
        assert_eq!(response[0], wire::MSG_FUNCTION_CALL_RESPONSE);
        assert_eq!(&response[9..18], b"fast-path");
        assert_eq!(
            &response[18..],
            &[wire::MSG_READY_FOR_QUERY, 0, 0, 0, 5, b'I']
        );

        drop(connection);
        drop(engine);
        crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn transaction_admission_function_call_frame_resumes_and_clears_lock_timeout() {
        for expired in [false, true] {
            let directory = std::env::temp_dir().join(format!(
                "pos3ql-function-admission-{}-{expired}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&directory);
            let mut config = Config::default_dev();
            config.data_dir = directory.to_string_lossy().into_owned();
            config.object_store_on = false;
            config.wal_upload = false;
            config.max_connections = 2;
            config.max_tables = 2;
            config.row_overlay_slots = 16;
            config.txn_rows = 16;
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut reader = Conn::new(&config, &mut budget).unwrap();
            let mut writer = Conn::new(&config, &mut budget).unwrap();
            reader.enter_ready_for_tests(&engine);
            reader.id = 1;
            writer.enter_ready_for_tests(&engine);
            writer.id = 2;
            reader
                .recv
                .append(&frontend(wire::FMSG_QUERY, b"SET lock_timeout = '1s'\0"));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| reader.process_message(&mut engine)),
                Step::Continue
            ));
            reader.send.clear();
            writer.recv.append(&frontend(wire::FMSG_QUERY, b"BEGIN\0"));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| writer.process_message(&mut engine)),
                Step::Continue
            ));
            let installing = engine
                .publication_storage_for_tests()
                .begin_transaction_installation(
                    writer.txn.txid,
                    engine.publication_storage_for_tests().visible_lsn(),
                )
                .unwrap();
            let requested = 4242u32.to_be_bytes();
            let frame = function_call(715, &[&requested], true);
            reader.recv.append(&frame);
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| reader.process_message(&mut engine)),
                Step::Parked
            ));
            assert!(reader.send.readable().is_empty());
            assert_eq!(reader.recv.readable(), frame);
            assert!(reader.parked);
            assert!(reader.parked_deadline.is_some());
            if expired {
                reader.parked_deadline = Some(Instant::now());
            }
            installing.complete();
            let response = crate::mem::guard::forbid_alloc(|| {
                reader.retry_parked(&mut engine, &[0; 16], false)
            })
            .unwrap();
            assert!(matches!(response.after, After::Continue));
            assert!(reader.recv.readable().is_empty());
            assert!(!reader.parked);
            assert!(reader.parked_deadline.is_none());
            assert_eq!(
                has_backend_message(reader.send.readable(), wire::MSG_ERROR_RESPONSE),
                expired
            );
            assert_eq!(
                has_backend_message(reader.send.readable(), wire::MSG_FUNCTION_CALL_RESPONSE),
                !expired
            );
            if expired {
                assert!(
                    reader
                        .send
                        .readable()
                        .windows(5)
                        .any(|bytes| bytes == b"55P03")
                );
            }
            assert_eq!(
                engine
                    .publication_storage_for_tests()
                    .large_objects_visible_to(0)
                    .count(),
                usize::from(!expired)
            );
            reader.send.clear();
            let next = 4243u32.to_be_bytes();
            reader.recv.append(&function_call(715, &[&next], true));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| reader.process_message(&mut engine)),
                Step::Continue
            ));
            assert!(has_backend_message(
                reader.send.readable(),
                wire::MSG_FUNCTION_CALL_RESPONSE
            ));
            assert!(!has_backend_message(
                reader.send.readable(),
                wire::MSG_ERROR_RESPONSE
            ));
            assert_eq!(
                engine
                    .publication_storage_for_tests()
                    .large_objects_visible_to(0)
                    .count(),
                1 + usize::from(!expired)
            );
            drop(reader);
            drop(writer);
            drop(engine);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    /// A Parse whose command snapshot meets another connection's installing
    /// commit parks and runs again once the commit is installed; the client
    /// never sees the engine wait.
    #[test]
    fn transaction_admission_parks_a_parse_until_the_commit_installs() {
        let directory =
            std::env::temp_dir().join(format!("pos3ql-parse-admission-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.object_store_on = false;
        config.wal_upload = false;
        config.max_connections = 2;
        config.max_tables = 2;
        config.row_overlay_slots = 16;
        config.txn_rows = 16;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut reader = Conn::new(&config, &mut budget).unwrap();
        let mut writer = Conn::new(&config, &mut budget).unwrap();
        reader.enter_ready_for_tests(&engine);
        reader.id = 1;
        writer.enter_ready_for_tests(&engine);
        writer.id = 2;
        writer.recv.append(&frontend(wire::FMSG_QUERY, b"BEGIN\0"));
        assert!(matches!(
            crate::mem::guard::forbid_alloc(|| writer.process_message(&mut engine)),
            Step::Continue
        ));
        let installing = engine
            .publication_storage_for_tests()
            .begin_transaction_installation(
                writer.txn.txid,
                engine.publication_storage_for_tests().visible_lsn(),
            )
            .unwrap();
        let parse = frontend(wire::FMSG_PARSE, b"\0SELECT 1\0\0\0");
        reader.recv.append(&parse);
        assert!(matches!(
            crate::mem::guard::forbid_alloc(|| reader.process_message(&mut engine)),
            Step::Parked
        ));
        assert!(reader.send.readable().is_empty());
        assert_eq!(reader.recv.readable(), parse);
        assert!(reader.parked);
        installing.complete();
        let response =
            crate::mem::guard::forbid_alloc(|| reader.retry_parked(&mut engine, &[0; 16], false))
                .unwrap();
        assert!(matches!(response.after, After::Continue));
        assert!(!reader.parked);
        assert_eq!(
            backend_kinds(reader.send.readable()),
            [wire::MSG_PARSE_COMPLETE]
        );
        reader.send.clear();
        reader.recv.append(&frontend(wire::FMSG_SYNC, b""));
        assert!(matches!(
            crate::mem::guard::forbid_alloc(|| reader.process_message(&mut engine)),
            Step::Continue
        ));
        assert_eq!(
            backend_kinds(reader.send.readable()),
            [wire::MSG_READY_FOR_QUERY]
        );
        drop(reader);
        drop(writer);
        drop(engine);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn binary_bind_shape_uses_declared_polymorphic_parameter_types() {
        fn message(conn: &mut Conn, engine: &mut Engine, kind: u8, payload: &[u8]) -> Vec<u8> {
            conn.send.clear();
            assert!(conn.recv.append(&frontend(kind, payload)));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(engine)),
                Step::Continue
            ));
            let response = conn.send.readable().to_vec();
            assert!(
                !has_backend_message(&response, wire::MSG_ERROR_RESPONSE),
                "{}",
                String::from_utf8_lossy(&response)
            );
            response
        }
        let mut config = Config::default_dev();
        config.data_dir = std::env::temp_dir()
            .join(format!(
                "pos3ql-polymorphic-binary-bind-{}",
                std::process::id()
            ))
            .to_string_lossy()
            .into_owned();
        config.max_tables = 8;
        config.row_overlay_slots = 128;
        config.remove_test_data_dir_on_drop();
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut conn = Conn::new(&config, &mut budget).unwrap();
        conn.enter_ready_for_tests(&engine);
        message(&mut conn, &mut engine, wire::FMSG_QUERY,
            b"CREATE FUNCTION bind_first_state(anyelement,anyelement) RETURNS anyelement LANGUAGE sql AS 'SELECT coalesce($1,$2)'; CREATE AGGREGATE bind_first(anyelement)(SFUNC=bind_first_state,STYPE=anyelement)\0");
        for (name, oid, input) in [
            (
                "integer",
                crate::sql::types::oid::INT4,
                9i32.to_be_bytes().to_vec(),
            ),
            ("text", crate::sql::types::oid::TEXT, b"typed".to_vec()),
        ] {
            let mut parse = Vec::new();
            parse.extend_from_slice(name.as_bytes());
            parse.push(0);
            parse.extend_from_slice(b"SELECT bind_first($1)\0");
            parse.extend_from_slice(&1i16.to_be_bytes());
            parse.extend_from_slice(&oid.to_be_bytes());
            let response = message(&mut conn, &mut engine, wire::FMSG_PARSE, &parse);
            assert!(has_backend_message(&response, wire::MSG_PARSE_COMPLETE));
            let mut bind = Vec::new();
            bind.extend_from_slice(name.as_bytes());
            bind.push(0);
            bind.extend_from_slice(name.as_bytes());
            bind.push(0);
            bind.extend_from_slice(&1i16.to_be_bytes());
            bind.extend_from_slice(&1i16.to_be_bytes());
            bind.extend_from_slice(&1i16.to_be_bytes());
            bind.extend_from_slice(&(input.len() as i32).to_be_bytes());
            bind.extend_from_slice(&input);
            bind.extend_from_slice(&1i16.to_be_bytes());
            bind.extend_from_slice(&1i16.to_be_bytes());
            let response = message(&mut conn, &mut engine, wire::FMSG_BIND, &bind);
            assert!(has_backend_message(&response, wire::MSG_BIND_COMPLETE));
            let mut describe = vec![b'P'];
            describe.extend_from_slice(name.as_bytes());
            describe.push(0);
            let response = message(&mut conn, &mut engine, wire::FMSG_DESCRIBE, &describe);
            assert_eq!(response[0], wire::MSG_ROW_DESCRIPTION);
            let start = 7 + response[7..].iter().position(|byte| *byte == 0).unwrap() + 1;
            assert_eq!(
                i32::from_be_bytes(response[start + 6..start + 10].try_into().unwrap()),
                oid
            );
            assert_eq!(&response[start + 16..start + 18], &1i16.to_be_bytes());
            let mut execute = Vec::new();
            execute.extend_from_slice(name.as_bytes());
            execute.push(0);
            execute.extend_from_slice(&0i32.to_be_bytes());
            let response = message(&mut conn, &mut engine, wire::FMSG_EXECUTE, &execute);
            let mut expected = vec![wire::MSG_DATA_ROW];
            expected.extend_from_slice(&((input.len() + 10) as i32).to_be_bytes());
            expected.extend_from_slice(&1i16.to_be_bytes());
            expected.extend_from_slice(&(input.len() as i32).to_be_bytes());
            expected.extend_from_slice(&input);
            assert!(response.starts_with(&expected));
            message(&mut conn, &mut engine, wire::FMSG_SYNC, &[]);
        }
    }

    #[test]
    fn extended_binary_char_bind_and_result_preserve_the_raw_byte() {
        let directory = crate::config::unique_test_dir("binary-char");
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.object_store_on = true;
        config.object_store_sim = true;
        config.wal_upload = true;
        config.wal_upload_sync = true;
        config.block_cache_bytes = 0;
        config.disk_cache_bytes = 0;
        config.object_store_bucket = directory
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        config.max_connections = 1;
        config.max_tables = 8;
        config.row_overlay_slots = 256;
        config.wal_bytes = 1 << 20;
        config.wal_buffer_bytes = 1 << 16;
        let plan = config.memory_plan(0, Engine::extra_budget_bytes(&config));
        let mut budget = Budget::new(plan.total());
        let mut engine = Engine::new(&config, &mut budget).expect("engine");
        let mut connection = Conn::new(&config, &mut budget).expect("connection");
        assert_eq!(budget.remaining(), 0);
        connection.enter_ready_for_tests(&engine);

        let mut parse = Vec::new();
        parse.extend_from_slice(b"char\0SELECT $1\0");
        parse.extend_from_slice(&1i16.to_be_bytes());
        parse.extend_from_slice(&crate::sql::types::oid::CHAR.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_PARSE, &parse));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let mut bind = Vec::new();
        bind.extend_from_slice(b"char_portal\0char\0");
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&1i32.to_be_bytes());
        bind.push(0xff);
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_BIND, &bind));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let mut execute = Vec::new();
        execute.extend_from_slice(b"char_portal\0");
        execute.extend_from_slice(&0i32.to_be_bytes());
        connection
            .recv
            .append(&frontend(wire::FMSG_EXECUTE, &execute));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert!(
            connection.send.readable().windows(12).any(|frame| {
                frame == [wire::MSG_DATA_ROW, 0, 0, 0, 11, 0, 1, 0, 0, 0, 1, 0xff]
            })
        );

        connection.recv.append(&frontend(wire::FMSG_SYNC, b""));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert!(connection.send.readable().ends_with(&[
            wire::MSG_READY_FOR_QUERY,
            0,
            0,
            0,
            5,
            b'I'
        ]));

        drop(connection);
        drop(engine);
        crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn extended_binary_aclitem_result_is_rejected_at_execute() {
        let directory = crate::config::unique_test_dir("binary-aclitem");
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.max_tables = 8;
        config.row_overlay_slots = 256;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).expect("engine");
        let mut connection = Conn::new(&config, &mut budget).expect("connection");
        connection.enter_ready_for_tests(&engine);

        let mut parse = Vec::new();
        parse.extend_from_slice(b"aclitem\0SELECT makeaclitem(10,10,'SELECT',false)\0");
        parse.extend_from_slice(&0i16.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_PARSE, &parse));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let mut bind = Vec::new();
        bind.extend_from_slice(b"aclitem_portal\0aclitem\0");
        bind.extend_from_slice(&0i16.to_be_bytes());
        bind.extend_from_slice(&0i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_BIND, &bind));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert_eq!(
            connection.send.readable(),
            &[wire::MSG_BIND_COMPLETE, 0, 0, 0, 4]
        );
        assert!(matches!(connection.phase, Phase::Ready));
        assert!(connection.portals.iter().any(|portal| portal.active));
        connection.send.clear();

        connection
            .recv
            .append(&frontend(wire::FMSG_DESCRIBE, b"Paclitem_portal\0"));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert_eq!(connection.send.readable()[0], wire::MSG_ROW_DESCRIPTION);
        connection.send.clear();

        let mut execute = Vec::new();
        execute.extend_from_slice(b"aclitem_portal\0");
        execute.extend_from_slice(&0i32.to_be_bytes());
        connection
            .recv
            .append(&frontend(wire::FMSG_EXECUTE, &execute));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        let response = connection.send.readable();
        assert!(response.windows(7).any(|bytes| bytes == b"C42883\0"));
        assert!(
            response
                .windows(52)
                .any(|bytes| { bytes == b"no binary output function available for type aclitem" })
        );
        assert!(matches!(connection.phase, Phase::SkipToSync));
        assert!(connection.portals.iter().any(|portal| portal.active));

        drop(connection);
        drop(engine);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn extended_binary_refcursor_bind_and_result_preserve_type_identity() {
        let directory = crate::config::unique_test_dir("binary-refcursor");
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.max_tables = 8;
        config.row_overlay_slots = 256;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).expect("engine");
        let mut connection = Conn::new(&config, &mut budget).expect("connection");
        connection.enter_ready_for_tests(&engine);

        let mut parse = Vec::new();
        parse.extend_from_slice(b"refcursor_binary\0SELECT $1::refcursor, $2::refcursor[]\0");
        parse.extend_from_slice(&2i16.to_be_bytes());
        parse.extend_from_slice(&crate::sql::types::oid::REFCURSOR.to_be_bytes());
        parse.extend_from_slice(&crate::sql::types::oid::REFCURSOR_ARRAY.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_PARSE, &parse));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let mut array = Vec::new();
        array.extend_from_slice(&1i32.to_be_bytes());
        array.extend_from_slice(&0i32.to_be_bytes());
        array.extend_from_slice(&crate::sql::types::oid::REFCURSOR.to_be_bytes());
        array.extend_from_slice(&2i32.to_be_bytes());
        array.extend_from_slice(&1i32.to_be_bytes());
        for value in [b"left".as_slice(), b"right".as_slice()] {
            array.extend_from_slice(&(value.len() as i32).to_be_bytes());
            array.extend_from_slice(value);
        }
        let scalar = b"wire_cursor";
        let mut bind = Vec::new();
        bind.extend_from_slice(b"refcursor_portal\0refcursor_binary\0");
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&2i16.to_be_bytes());
        bind.extend_from_slice(&(scalar.len() as i32).to_be_bytes());
        bind.extend_from_slice(scalar);
        bind.extend_from_slice(&(array.len() as i32).to_be_bytes());
        bind.extend_from_slice(&array);
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_BIND, &bind));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        connection
            .recv
            .append(&frontend(wire::FMSG_DESCRIBE, b"Prefcursor_portal\0"));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        let description = connection.send.readable();
        assert_eq!(description[0], wire::MSG_ROW_DESCRIPTION);
        assert_eq!(i16::from_be_bytes([description[5], description[6]]), 2);
        let mut offset = 7usize;
        for expected_oid in [
            crate::sql::types::oid::REFCURSOR,
            crate::sql::types::oid::REFCURSOR_ARRAY,
        ] {
            offset += description[offset..]
                .iter()
                .position(|byte| *byte == 0)
                .unwrap()
                + 1;
            offset += 6;
            assert_eq!(
                i32::from_be_bytes(description[offset..offset + 4].try_into().unwrap()),
                expected_oid
            );
            offset += 12;
        }
        connection.send.clear();

        let mut execute = Vec::new();
        execute.extend_from_slice(b"refcursor_portal\0");
        execute.extend_from_slice(&0i32.to_be_bytes());
        connection
            .recv
            .append(&frontend(wire::FMSG_EXECUTE, &execute));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));

        let mut expected = Vec::new();
        expected.push(wire::MSG_DATA_ROW);
        expected.extend_from_slice(
            &(4i32 + 2 + 4 + scalar.len() as i32 + 4 + array.len() as i32).to_be_bytes(),
        );
        expected.extend_from_slice(&2i16.to_be_bytes());
        expected.extend_from_slice(&(scalar.len() as i32).to_be_bytes());
        expected.extend_from_slice(scalar);
        expected.extend_from_slice(&(array.len() as i32).to_be_bytes());
        expected.extend_from_slice(&array);
        assert!(
            connection
                .send
                .readable()
                .windows(expected.len())
                .any(|frame| frame == expected),
            "{:?}",
            connection.send.readable()
        );

        drop(connection);
        drop(engine);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn extended_binary_array_bind_and_result_preserve_declared_subscripts() {
        let directory = crate::config::unique_test_dir("binary-array-subscripts");
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.max_tables = 8;
        config.row_overlay_slots = 256;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).expect("engine");
        let mut connection = Conn::new(&config, &mut budget).expect("connection");
        connection.enter_ready_for_tests(&engine);

        let mut parse = Vec::new();
        parse.extend_from_slice(b"array_subscripts\0SELECT array_remove($1::int[], 10)\0");
        parse.extend_from_slice(&1i16.to_be_bytes());
        parse.extend_from_slice(&crate::sql::types::ArrElem::Int4.array_oid().to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_PARSE, &parse));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let mut binary = Vec::new();
        binary.extend_from_slice(&1i32.to_be_bytes());
        binary.extend_from_slice(&0i32.to_be_bytes());
        binary.extend_from_slice(&crate::sql::types::oid::INT4.to_be_bytes());
        binary.extend_from_slice(&3i32.to_be_bytes());
        binary.extend_from_slice(&4i32.to_be_bytes());
        for value in [10i32, 20, 10] {
            binary.extend_from_slice(&4i32.to_be_bytes());
            binary.extend_from_slice(&value.to_be_bytes());
        }
        let mut bind = Vec::new();
        bind.extend_from_slice(b"array_subscripts_portal\0array_subscripts\0");
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&(binary.len() as i32).to_be_bytes());
        bind.extend_from_slice(&binary);
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_BIND, &bind));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let mut execute = Vec::new();
        execute.extend_from_slice(b"array_subscripts_portal\0");
        execute.extend_from_slice(&0i32.to_be_bytes());
        connection
            .recv
            .append(&frontend(wire::FMSG_EXECUTE, &execute));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));

        let mut expected = vec![wire::MSG_DATA_ROW, 0, 0, 0, 38, 0, 1, 0, 0, 0, 28];
        expected.extend_from_slice(&1i32.to_be_bytes());
        expected.extend_from_slice(&0i32.to_be_bytes());
        expected.extend_from_slice(&crate::sql::types::oid::INT4.to_be_bytes());
        expected.extend_from_slice(&1i32.to_be_bytes());
        expected.extend_from_slice(&4i32.to_be_bytes());
        expected.extend_from_slice(&4i32.to_be_bytes());
        expected.extend_from_slice(&20i32.to_be_bytes());
        assert!(
            connection
                .send
                .readable()
                .windows(expected.len())
                .any(|frame| frame == expected),
            "{:?}",
            connection.send.readable()
        );

        connection.recv.append(&frontend(wire::FMSG_SYNC, b""));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert!(connection.send.readable().ends_with(&[
            wire::MSG_READY_FOR_QUERY,
            0,
            0,
            0,
            5,
            b'I'
        ]));

        drop(connection);
        drop(engine);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn extended_portal_returns_dynamic_explain_analyze_result() {
        let directory = crate::config::unique_test_dir("dynamic-explain-wire");
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.max_tables = 8;
        config.row_overlay_slots = 256;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).expect("engine");
        let mut connection = Conn::new(&config, &mut budget).expect("connection");
        connection.enter_ready_for_tests(&engine);

        connection.recv.append(&frontend(
            wire::FMSG_QUERY,
            b"CREATE FUNCTION plpgsql_dynamic_wire() RETURNS boolean LANGUAGE plpgsql AS \
              'DECLARE plan text; BEGIN \
                 EXECUTE ''EXPLAIN (ANALYZE, COSTS OFF) SELECT 1'' INTO plan; \
                 RETURN position(''actual time'' IN plan) > 0; \
               END'\0",
        ));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert!(
            !connection
                .send
                .readable()
                .windows(5)
                .any(|frame| frame == b"ERROR"),
            "{}",
            String::from_utf8_lossy(connection.send.readable())
        );
        connection.send.clear();

        let mut parse = Vec::new();
        parse.extend_from_slice(b"dynamic_explain\0SELECT plpgsql_dynamic_wire()\0");
        parse.extend_from_slice(&0i16.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_PARSE, &parse));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let mut bind = Vec::new();
        bind.extend_from_slice(b"dynamic_explain_portal\0dynamic_explain\0");
        bind.extend_from_slice(&0i16.to_be_bytes());
        bind.extend_from_slice(&0i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&0i16.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_BIND, &bind));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let mut execute = Vec::new();
        execute.extend_from_slice(b"dynamic_explain_portal\0");
        execute.extend_from_slice(&0i32.to_be_bytes());
        connection
            .recv
            .append(&frontend(wire::FMSG_EXECUTE, &execute));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert!(
            connection.send.readable().windows(12).any(|frame| {
                frame == [wire::MSG_DATA_ROW, 0, 0, 0, 11, 0, 1, 0, 0, 0, 1, b't']
            }),
            "{:?}",
            connection.send.readable()
        );

        connection.recv.append(&frontend(wire::FMSG_SYNC, b""));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert!(connection.send.readable().ends_with(&[
            wire::MSG_READY_FOR_QUERY,
            0,
            0,
            0,
            5,
            b'I'
        ]));

        drop(connection);
        drop(engine);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn extended_portal_accepts_generic_explain_without_inspecting_bound_values() {
        let directory = crate::config::unique_test_dir("generic-explain-wire");
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.max_tables = 8;
        config.row_overlay_slots = 256;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).expect("engine");
        let mut connection = Conn::new(&config, &mut budget).expect("connection");
        connection.enter_ready_for_tests(&engine);

        let mut parse = Vec::new();
        parse.extend_from_slice(
            b"generic_explain\0EXPLAIN (GENERIC_PLAN, FORMAT XML) SELECT $1::integer\0",
        );
        parse.extend_from_slice(&1i16.to_be_bytes());
        parse.extend_from_slice(&crate::sql::types::oid::INT4.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_PARSE, &parse));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let mut bind = Vec::new();
        bind.extend_from_slice(b"generic_explain_portal\0generic_explain\0");
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&0i16.to_be_bytes());
        bind.extend_from_slice(&1i16.to_be_bytes());
        bind.extend_from_slice(&2i32.to_be_bytes());
        bind.extend_from_slice(b"42");
        bind.extend_from_slice(&0i16.to_be_bytes());
        connection.recv.append(&frontend(wire::FMSG_BIND, &bind));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        connection.send.clear();

        let mut execute = Vec::new();
        execute.extend_from_slice(b"generic_explain_portal\0");
        execute.extend_from_slice(&0i32.to_be_bytes());
        connection
            .recv
            .append(&frontend(wire::FMSG_EXECUTE, &execute));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        assert!(
            connection
                .send
                .readable()
                .windows(b"<Node-Type>".len())
                .any(|frame| frame == b"<Node-Type>"),
            "{}",
            String::from_utf8_lossy(connection.send.readable())
        );

        connection.recv.append(&frontend(wire::FMSG_SYNC, b""));
        assert!(matches!(
            connection.process_message(&mut engine),
            Step::Continue
        ));
        drop(connection);
        drop(engine);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn login_commit_yields_without_repeating_triggers_or_acknowledging_early() {
        const CANCEL_KEY: &[u8; 16] = b"login-commit-key";
        for mode in [
            crate::config::TransactionMode::Mvcc,
            crate::config::TransactionMode::Locking,
        ] {
            let name = format!("login-commit-{mode:?}-{}", std::process::id());
            let directory = std::env::temp_dir().join(&name);
            let mut config = Config::default_dev();
            config.transaction_mode = mode;
            config.data_dir = directory.to_string_lossy().into_owned();
            config.max_tables = 4;
            config.row_overlay_slots = 16;
            config.max_connections = 2;
            config.max_prepared = 2;
            config.max_portals = 2;
            config.txn_rows = 16;
            config.max_ddl_per_transaction = 16;
            config.max_savepoints_per_transaction = 4;
            config.commit_queue_slots = 2;
            config.max_prepared_transactions = 1;
            config.wal_bytes = 1 << 20;
            config.wal_buffer_bytes = 1 << 16;
            config.wal_upload_buffer_bytes = 1 << 16;
            config.object_store_on = true;
            config.object_store_sim = true;
            config.object_store_bucket = name;
            config.wal_upload = true;
            config.wal_upload_sync = true;
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut administrator = Conn::new(&config, &mut budget).unwrap();
            administrator.enter_ready_for_tests(&engine);
            assert!(administrator.recv.append(&frontend(
                wire::FMSG_QUERY,
                b"CREATE TABLE login_commit_audit(username text); \
                  CREATE FUNCTION record_login_commit() RETURNS event_trigger LANGUAGE plpgsql AS \
                    'BEGIN INSERT INTO login_commit_audit VALUES (current_user); RETURN; END'; \
                  CREATE EVENT TRIGGER login_commit_record ON login \
                    EXECUTE FUNCTION record_login_commit()\0"
            )));
            assert!(matches!(
                administrator.process_message(&mut engine),
                Step::Continue
            ));
            assert!(!has_backend_message(
                administrator.send.readable(),
                wire::MSG_ERROR_RESPONSE
            ));
            engine.commit_wal().unwrap();
            engine.enable_async_durability();
            let mut connection = Conn::new(&config, &mut budget).unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (server, _) = listener.accept().unwrap();
            server.set_nonblocking(true).unwrap();
            connection.open(server, 73).unwrap();
            let auth = AuthContext {
                mode: AuthMode::Trust,
                password: String::new(),
                scram: None,
            };
            let parameters = b"user\0postgres\0database\0postgres\0\0";
            let mut startup = ((8 + parameters.len()) as i32).to_be_bytes().to_vec();
            startup.extend_from_slice(&wire::PROTOCOL_3_2.to_be_bytes());
            startup.extend_from_slice(parameters);
            assert!(connection.recv.append(&startup));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| {
                    crate::sql::step_gate::run_step(true, || {
                        connection.process_startup(&mut engine, CANCEL_KEY, &auth, None)
                    })
                }),
                Step::Parked
            ));
            assert!(connection.recv.is_empty());
            assert_eq!(connection.phase, Phase::AwaitLogin);
            assert!(connection.needs_exclusive_step());
            assert!(!connection.txn.is_active());
            assert!(!has_backend_message(
                connection.send.readable(),
                wire::MSG_AUTHENTICATION
            ));
            assert_eq!(
                crate::mem::guard::forbid_alloc(|| {
                    connection
                        .retry_parked(&mut engine, CANCEL_KEY, false)
                        .unwrap()
                })
                .after,
                After::Continue
            );
            for _ in 0..3 {
                assert_eq!(connection.phase, Phase::AwaitLoginCommit);
                assert!(connection.parked && connection.txn.staged_commit().is_some());
                assert!(!connection.wants_read());
                assert!(!has_backend_message(
                    connection.send.readable(),
                    wire::MSG_AUTHENTICATION
                ));
                assert!(!has_backend_message(
                    connection.send.readable(),
                    wire::MSG_READY_FOR_QUERY
                ));
                assert!(!crate::mem::guard::forbid_alloc(|| {
                    connection.cancel_parked(&mut engine)
                }));
                let pending = crate::mem::guard::forbid_alloc(|| {
                    connection
                        .retry_parked(&mut engine, CANCEL_KEY, true)
                        .unwrap()
                });
                assert_eq!(pending.after, After::Continue);
            }
            // Simulator uploads may allocate their remote fixture objects.
            engine.commit_wal().unwrap();
            let pending = crate::mem::guard::forbid_alloc(|| {
                connection
                    .retry_parked(&mut engine, CANCEL_KEY, true)
                    .unwrap()
            });
            assert_eq!(pending.after, After::Continue);
            assert_eq!(connection.phase, Phase::Ready);
            assert!(!connection.parked && connection.txn.staged_commit().is_none());
            assert!(connection.wants_read());
            assert!(has_backend_message(
                connection.send.readable(),
                wire::MSG_AUTHENTICATION
            ));
            assert!(has_backend_message(
                connection.send.readable(),
                wire::MSG_READY_FOR_QUERY
            ));
            assert!(
                connection
                    .send
                    .readable()
                    .windows(CANCEL_KEY.len())
                    .any(|bytes| bytes == CANCEL_KEY)
            );
            administrator.send.clear();
            assert!(administrator.recv.append(&frontend(
                wire::FMSG_QUERY,
                b"SELECT count(*) FROM login_commit_audit\0"
            )));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| administrator.process_message(&mut engine)),
                Step::Continue
            ));
            assert!(
                administrator
                    .send
                    .readable()
                    .windows(12)
                    .any(|bytes| bytes == b"D\0\0\0\x0b\0\x01\0\0\0\x011")
            );
            engine.drop_connection(73);
            drop(connection);
            drop(administrator);
            drop(client);
            drop(engine);
            std::fs::remove_dir_all(directory).unwrap();
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        }
    }

    #[test]
    fn startup_event_trigger_escape_hatch_is_superuser_only() {
        let guc = GucState::new();
        for name in ["event_triggers", "session_replication_role"] {
            let error = set_startup_parameter(&guc, name, "off", &|_| false)
                .expect_err("ordinary roles cannot set superuser-only parameters");
            assert_eq!(error.sqlstate, sqlstate::INSUFFICIENT_PRIVILEGE);
        }
        let error = apply_startup_options(&guc, "-c session_replication_role=replica", &|_| false)
            .expect_err("ordinary roles cannot skip triggers");
        assert_eq!(error.sqlstate, sqlstate::INSUFFICIENT_PRIVILEGE);
        apply_startup_options(&guc, "-c event_triggers=off", &|_| true)
            .expect("a superuser may disable login event triggers");
        assert!(!guc.event_triggers());
        apply_startup_options(&guc, "-c session_replication_role=replica", &|_| true)
            .expect("a superuser may load as a replica");
        assert!(guc.session_replication_role().is_replica());
    }

    #[test]
    fn startup_packets_keep_decoded_setting_values_and_client_reset_values() {
        let directory =
            std::env::temp_dir().join(format!("pos3ql-raw-startup-{}", std::process::id()));
        let mut config = Config::default_dev();
        config.data_dir = directory.to_string_lossy().into_owned();
        config.max_connections = 1;
        config.max_ddl_per_transaction = 1;
        config.max_tables = 2;
        config.max_extended_statistics = 16;
        config.row_overlay_slots = 16;
        config.txn_rows = 16;
        config.memtable_bytes = 1 << 20;
        config.wal_bytes = 1 << 20;
        config.wal_buffer_bytes = 1 << 16;
        config.sql_arena_bytes = 128 << 10;
        config.work_arena_bytes = 1 << 20;
        config.max_prepared = 2;
        config.max_portals = 2;
        config.remove_test_data_dir_on_drop();
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let auth = AuthContext {
            mode: AuthMode::Trust,
            password: String::new(),
            scram: None,
        };
        type StartupCase = (
            &'static [(&'static str, &'static str)],
            &'static str,
            &'static str,
        );
        let cases: &[StartupCase] = &[
            (
                &[
                    ("application_name", "  startup  "),
                    ("search_path", "  \"Mixed Case\" ,public  "),
                ],
                "  startup  ",
                "  \"Mixed Case\" ,public  ",
            ),
            (
                &[
                    ("application_name", "'startup'"),
                    ("search_path", "DEFAULT"),
                ],
                "'startup'",
                "DEFAULT",
            ),
            (
                &[
                    ("application_name", "DEFAULT"),
                    ("options", "-c search_path=GUC_RAW,public"),
                ],
                "DEFAULT",
                "GUC_RAW,public",
            ),
            (
                &[(
                    "options",
                    r"-c application_name=\ \ startup\ \  -c search_path=GUC_RAW,public",
                )],
                "  startup  ",
                "GUC_RAW,public",
            ),
            (
                &[(
                    "options",
                    "-capplication_name='startup' --search_path=GUC_RAW,public",
                )],
                "'startup'",
                "GUC_RAW,public",
            ),
            (
                &[("options", "--application_name=DEFAULT")],
                "DEFAULT",
                "\"$user\", public",
            ),
            (
                &[("options", "-c\x0bapplication_name=VT")],
                "VT",
                "\"$user\", public",
            ),
            (
                &[("options", r"-c application_name=a\\b")],
                r"a\b",
                "\"$user\", public",
            ),
            (
                &[("options", "-c application_name=tail\\")],
                "tail",
                "\"$user\", public",
            ),
        ];
        for (index, (parameters, application_name, search_path)) in cases.iter().enumerate() {
            let mut connection_budget = Budget::new(config.memory_plan(0, 0).connections);
            let mut connection = Conn::new(&config, &mut connection_budget).unwrap();
            assert_eq!(connection_budget.remaining(), 0);
            connection.id = 80 + index as i32;
            let mut payload = b"user\0postgres\0database\0postgres\0".to_vec();
            for (name, value) in *parameters {
                payload.extend_from_slice(name.as_bytes());
                payload.push(0);
                payload.extend_from_slice(value.as_bytes());
                payload.push(0);
            }
            payload.push(0);
            let mut startup = ((payload.len() + 8) as i32).to_be_bytes().to_vec();
            startup.extend_from_slice(&wire::PROTOCOL_3_2.to_be_bytes());
            startup.extend_from_slice(&payload);
            assert!(connection.recv.append(&startup));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| connection.process_startup(
                    &mut engine,
                    b"raw-startup-key!",
                    &auth,
                    None
                )),
                Step::Continue
            ));
            assert_eq!(connection.phase, Phase::Ready, "{parameters:?}");
            assert!(!has_backend_message(
                connection.send.readable(),
                wire::MSG_ERROR_RESPONSE
            ));
            assert_eq!(
                connection
                    .guc
                    .get_owned("application_name")
                    .unwrap()
                    .as_str(),
                *application_name
            );
            assert_eq!(connection.guc.search_path().as_str(), *search_path);
            assert_eq!(connection.guc.source("application_name"), "client");
            connection.send.clear();
            assert!(connection.recv.append(&frontend(wire::FMSG_QUERY,
                b"RESET ALL; SELECT current_setting('application_name'),current_setting('search_path')\0")));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| connection.process_message(&mut engine)),
                Step::Continue
            ));
            let mut responses = connection.send.readable();
            let mut row_seen = false;
            while !responses.is_empty() {
                let length = i32::from_be_bytes(responses[1..5].try_into().unwrap()) as usize;
                if responses[0] == wire::MSG_DATA_ROW {
                    let mut row = MsgIn::new(&responses[5..length + 1]);
                    assert_eq!(row.i16().unwrap(), 2);
                    for expected in [*application_name, *search_path] {
                        let length = row.i32().unwrap() as usize;
                        assert_eq!(row.take(length).unwrap(), expected.as_bytes());
                    }
                    row_seen = true;
                }
                responses = &responses[length + 1..];
            }
            assert!(row_seen);
            engine.drop_connection(connection.id);
            engine.release_role_connection(connection.authenticated_role.take().unwrap());
            engine.release_database_connection(connection.authenticated_database.take().unwrap());
        }
    }

    #[test]
    fn startup_options_do_not_treat_quotes_as_shell_quoting_or_truncate_words() {
        let guc = GucState::new();
        let oversized = format!("-c application_name={}", "x".repeat(257));
        crate::mem::guard::forbid_alloc(|| {
            let error = apply_startup_options(&guc, "-c application_name='one two'", &|_| true)
                .unwrap_err();
            assert_eq!(error.sqlstate, sqlstate::SYNTAX_ERROR);
            let error = apply_startup_options(&guc, &oversized, &|_| true).unwrap_err();
            assert_eq!(error.sqlstate, sqlstate::PROGRAM_LIMIT_EXCEEDED);
        });
    }

    #[test]
    fn recycled_connection_clears_configured_sequence_state_without_allocating() {
        let mut config = Config::default_dev();
        config.max_sequences = 80;
        let mut budget = Budget::new(256 << 20);
        let mut connection = Conn::new(&config, &mut budget).expect("connection budget");
        connection.guc.seq_session().record_nextval(79, 11, 37);
        assert_eq!(connection.guc.seq_session().currval(79, 11), Some(37));
        crate::mem::guard::forbid_alloc(|| connection.guc.reset_session_state());
        assert_eq!(connection.guc.seq_session().currval(79, 11), None);
        assert_eq!(connection.guc.seq_session().lastval(), None);
    }

    #[test]
    fn connection_copy_transition_state_uses_transaction_row_capacity() {
        let mut config = Config::default_dev();
        config.max_connections = 1;
        config.txn_rows = 37;
        let bytes = config.memory_plan(0, 0).connections;
        let mut budget = Budget::new(bytes);
        let connection = Conn::new(&config, &mut budget).expect("connection budget");
        assert_eq!(budget.remaining(), 0);
        assert_eq!(connection.copy_transition_scratch.capacity(), 37);
        assert!(connection.copy_transition_scratch.is_empty());
        let mut short = Budget::new(bytes - 1);
        let error = match Conn::new(&config, &mut short) {
            Ok(_) => panic!("connection accepted an incomplete startup reservation"),
            Err(error) => error,
        };
        assert_eq!(error.what, "copy_foreign_bytes");
        assert_eq!(error.requested, error.remaining + 1);
    }

    #[test]
    fn portal_completion_tags_count_only_the_current_execute() {
        assert_eq!(command_tag_rows("SELECT 9", 2).as_str(), "SELECT 2");
        assert_eq!(command_tag_rows("INSERT 0 9", 0).as_str(), "INSERT 0 0");
        assert_eq!(command_tag_rows("CREATE TABLE", 0).as_str(), "CREATE TABLE");

        let message = b"C\0\0\0\x0dSELECT 2\0";
        assert_eq!(command_completion_in(message), Some("SELECT 2"));
        assert_eq!(command_completion_in(&message[..message.len() - 1]), None);
    }

    #[test]
    fn cancellation_keys_preserve_protocol_version_boundaries() {
        let server_key = *b"0123456789abcdef";
        let pid: i32 = 71;
        let mut v30 = [0u8; 16];
        v30[..4].copy_from_slice(&16i32.to_be_bytes());
        v30[4..8].copy_from_slice(&wire::REQUEST_CANCEL.to_be_bytes());
        v30[8..12].copy_from_slice(&pid.to_be_bytes());
        v30[12..].copy_from_slice(&server_key[..4]);
        let v30 = parse_cancel_request(&v30).expect("v3.0 request parses");
        assert!(v30.matches(pid, &server_key));

        let mut v32 = [0u8; 28];
        v32[..4].copy_from_slice(&28i32.to_be_bytes());
        v32[4..8].copy_from_slice(&wire::REQUEST_CANCEL.to_be_bytes());
        v32[8..12].copy_from_slice(&pid.to_be_bytes());
        v32[12..].copy_from_slice(&server_key);
        let v32 = parse_cancel_request(&v32).expect("v3.2 request parses");
        assert!(v32.matches(pid, &server_key));

        let mut wrong_suffix = server_key;
        wrong_suffix[15] ^= 1;
        let mismatched_v32 = parse_cancel_request(&{
            let mut packet = [0u8; 28];
            packet[..4].copy_from_slice(&28i32.to_be_bytes());
            packet[4..8].copy_from_slice(&wire::REQUEST_CANCEL.to_be_bytes());
            packet[8..12].copy_from_slice(&pid.to_be_bytes());
            packet[12..].copy_from_slice(&wrong_suffix);
            packet
        })
        .expect("v3.2 request parses");
        assert!(!mismatched_v32.matches(pid, &server_key));
        assert!(parse_cancel_request(&[0; 17]).is_none());
    }

    #[test]
    fn canceling_a_parked_statement_emits_query_canceled() {
        let mut config = Config::default_dev();
        config.max_tables = 8;
        config.row_overlay_slots = 256;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 30);
        let mut engine = Engine::new(&config, &mut budget).expect("engine budget");
        let mut connection = Conn::new(&config, &mut budget).expect("connection budget");
        connection.recv.append(b"E\0\0\0\x04S\0\0\0\x04");
        connection.txn.mode = crate::sql::txn::TxnMode::Explicit;
        connection.txn.txid = 1;
        connection.park(crate::sql::StatementWait::Lock, 0);
        assert!(connection.cancel_parked(&mut engine));
        assert!(!connection.parked);
        assert!(connection.recv.is_empty());
        assert!(connection.txn.failed);
        assert_eq!(connection.phase, Phase::Ready);
        assert!(
            connection
                .send
                .readable()
                .windows(5)
                .any(|bytes| bytes == b"57014"),
            "cancellation must be reported as SQLSTATE 57014"
        );
        assert!(
            connection
                .send
                .readable()
                .contains(&wire::MSG_READY_FOR_QUERY)
        );
    }

    #[test]
    fn parallel_commit_unknown_outcome_flushes_fatal_before_closing_a_full_socket() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();
        let size: libc::c_int = 4096;
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    server.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&size as *const libc::c_int).cast(),
                    core::mem::size_of_val(&size) as libc::socklen_t,
                )
            },
            0
        );
        client
            .set_read_timeout(Some(crate::test_wait::hang()))
            .unwrap();
        let config = Config::default_dev();
        let mut budget = Budget::new(256 << 20);
        let mut connection = Conn::new(&config, &mut budget).unwrap();
        connection.open(server, 72).unwrap();
        let padding = [0u8; 4096];
        let mut prefix = 0usize;
        let mut stream = connection.stream();
        loop {
            match stream.write(&padding) {
                Ok(length) => {
                    assert!(length > 0 && prefix < (8 << 20));
                    prefix += length;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill socket: {error}"),
            }
        }
        connection.txn.stage_commit(
            1,
            crate::sql::txn::CommitTarget::Ordinary,
            crate::sql::txn::CommitBarrier::Journal,
        );
        connection.park(crate::sql::StatementWait::ObjectIo, 0);
        client.write_all(b"Q\0\0\0\x0dSELECT 1\0").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let error = crate::sql_err!(sqlstate::IO_ERROR, "publication response lost");
        assert_eq!(
            crate::mem::guard::forbid_alloc(|| connection.finish_response(
                PendingResponse {
                    after: After::Continue,
                    publication_mark: Some(OutputMark::new(0, connection.overflow.written()))
                },
                Some(&error)
            )),
            After::Continue
        );
        assert!(connection.is_terminating());
        if !connection.transport_output_empty() {
            assert!(!connection.wants_read());
        }
        let mut scratch = [0u8; 4096];
        while prefix != 0 {
            let length = prefix.min(scratch.len());
            client.read_exact(&mut scratch[..length]).unwrap();
            assert!(scratch[..length].iter().all(|byte| *byte == 0));
            prefix -= length;
        }
        let deadline = crate::test_wait::deadline();
        while !connection.transport_output_empty() {
            assert!(Instant::now() < deadline, "terminal response did not flush");
            assert_eq!(
                crate::mem::guard::forbid_alloc(|| connection.on_writable()),
                After::Continue
            );
            std::thread::yield_now();
        }
        assert!(connection.wants_read());
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        assert!(response.windows(6).any(|bytes| bytes == b"FATAL\0"));
        assert!(response.windows(5).any(|bytes| bytes == b"08007"));
        assert!(connection.txn.staged_commit().is_some());
        assert_eq!(connection.drain_termination_input(), After::Continue);
        assert_eq!(connection.drain_termination_input(), After::Close);
    }

    #[test]
    fn administrative_termination_is_a_fatal_non_reading_wire_state() {
        let config = Config::default_dev();
        let mut budget = Budget::new(256 << 20);
        let mut connection = Conn::new(&config, &mut budget).expect("connection budget");
        connection.recv.append(b"Q\0\0\0\x05");
        connection.park(crate::sql::StatementWait::Lock, 0);
        assert!(connection.terminate_by_administrator());
        assert!(connection.is_terminating());
        assert!(!connection.wants_read());
        assert!(connection.recv.is_empty());
        let response = connection.send.readable();
        assert!(response.windows(6).any(|bytes| bytes == b"FATAL\0"));
        assert!(response.windows(5).any(|bytes| bytes == b"57P01"));
    }

    #[test]
    fn administrative_termination_flushes_fatal_before_draining_raced_input() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let mut client = TcpStream::connect(listener.local_addr().expect("listener address"))
            .expect("connect client");
        let (server, _) = listener.accept().expect("accept client");
        server.set_nonblocking(true).expect("nonblocking server");

        let config = Config::default_dev();
        let mut budget = Budget::new(256 << 20);
        let mut connection = Conn::new(&config, &mut budget).expect("connection budget");
        connection.open(server, 71).unwrap();
        assert!(connection.terminate_by_administrator());

        // Model the coverage-CI race: a query reaches the kernel after the
        // backend queued its FatalResponse but before it closes the socket.
        client
            .write_all(b"Q\0\0\0\x0dSELECT 1\0")
            .expect("send raced query");
        client
            .shutdown(Shutdown::Write)
            .expect("finish client input");
        assert_eq!(connection.on_writable(), After::Continue);
        assert!(connection.wants_read());

        let mut response = Vec::new();
        client
            .read_to_end(&mut response)
            .expect("read complete fatal response");
        assert!(response.windows(6).any(|bytes| bytes == b"FATAL\0"));
        assert!(response.windows(5).any(|bytes| bytes == b"57P01"));

        assert_eq!(connection.drain_termination_input(), After::Continue);
        assert_eq!(connection.drain_termination_input(), After::Close);
    }

    fn num_str(bytes: &[u8]) -> String {
        let mut out = crate::util::StackStr::<96>::new();
        binary_numeric_to_str(bytes, &mut out).expect("decode");
        out.as_str().to_string()
    }

    #[test]
    fn binary_numeric_decoding() {
        // PostgreSQL binary numeric: i16 ndigits, weight, sign, dscale, then
        // base-10000 digit groups (big-endian). Values verified against PG 18.6.
        // 2.50 -> ndigits 2, weight 0, sign +, dscale 2, digits [2, 5000].
        assert_eq!(num_str(&[0, 2, 0, 0, 0, 0, 0, 2, 0, 2, 0x13, 0x88]), "2.50");
        // -0.50 -> ndigits 1, weight -1, sign 0x4000, dscale 2, digit [5000].
        assert_eq!(
            num_str(&[0, 1, 0xFF, 0xFF, 0x40, 0, 0, 2, 0x13, 0x88]),
            "-0.50"
        );
        // 12345 -> ndigits 2, weight 1, sign +, dscale 0, digits [1, 2345].
        assert_eq!(
            num_str(&[0, 2, 0, 1, 0, 0, 0, 0, 0, 1, 0x09, 0x29]),
            "12345"
        );
        // NaN -> sign 0xC000.
        assert_eq!(num_str(&[0, 0, 0, 0, 0xC0, 0, 0, 0]), "NaN");
        assert_eq!(num_str(&[0, 0, 0, 0, 0xD0, 0, 0, 0]), "Infinity");
        assert_eq!(num_str(&[0, 0, 0, 0, 0xF0, 0, 0, 0]), "-Infinity");

        for invalid in [
            &[0, 0, 0, 0, 0x20, 0, 0, 0][..],
            &[0, 0, 0, 0, 0, 0, 0x40, 0][..],
            &[0, 1, 0, 0, 0xD0, 0, 0, 0, 0, 1][..],
        ] {
            let mut out = crate::util::StackStr::<96>::new();
            assert!(binary_numeric_to_str(invalid, &mut out).is_err());
        }
    }

    #[test]
    fn binary_timetz_uses_postgresqls_west_of_utc_offset() {
        let time = 12 * 60 * 60 * 1_000_000i64;
        let west = -2 * 60 * 60i32;
        let mut bytes = [0u8; 12];
        bytes[..8].copy_from_slice(&time.to_be_bytes());
        bytes[8..].copy_from_slice(&west.to_be_bytes());
        let mut budget = Budget::new(1024);
        let arena = Arena::new(&mut budget, "binary timetz test", 16).expect("test arena");
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::TIMETZ, &bytes, &arena)
                .expect("timetz decodes"),
            Datum::Timetz(time, -west)
        );
    }

    #[test]
    fn binary_transaction_identity_parameters_validate_postgresql_payloads() {
        let mut budget = Budget::new(2048);
        let arena =
            Arena::new(&mut budget, "binary transaction identity test", 512).expect("test arena");
        assert_eq!(
            decode_binary_param(
                crate::sql::types::oid::XID8,
                &u64::MAX.to_be_bytes(),
                &arena
            )
            .unwrap(),
            Datum::Xid8(u64::MAX)
        );
        let mut snapshot = [0u8; 36];
        snapshot[..4].copy_from_slice(&2u32.to_be_bytes());
        snapshot[4..12].copy_from_slice(&10u64.to_be_bytes());
        snapshot[12..20].copy_from_slice(&20u64.to_be_bytes());
        snapshot[20..28].copy_from_slice(&11u64.to_be_bytes());
        snapshot[28..36].copy_from_slice(&14u64.to_be_bytes());
        for (type_oid, legacy) in [
            (crate::sql::types::oid::PG_SNAPSHOT, false),
            (crate::sql::types::oid::TXID_SNAPSHOT, true),
        ] {
            let Datum::Snapshot { value, legacy: got } =
                decode_binary_param(type_oid, &snapshot, &arena).unwrap()
            else {
                panic!("snapshot parameter has the wrong runtime type")
            };
            assert_eq!(got, legacy);
            assert_eq!(value.to_string(), "10:20:11,14");
        }
        snapshot[28..36].copy_from_slice(&11u64.to_be_bytes());
        assert!(
            decode_binary_param(crate::sql::types::oid::PG_SNAPSHOT, &snapshot, &arena).is_err()
        );
    }

    #[test]
    fn binary_tuple_and_command_identity_parameters_are_exact_and_bounded() {
        let mut budget = Budget::new(1024);
        let arena = Arena::new(&mut budget, "binary low-level identity test", 64).unwrap();
        let tid = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::TID, &tid, &arena).unwrap(),
            Datum::Tid(crate::sql::types::Tid {
                block: u32::MAX,
                offset: u16::MAX,
            })
        );
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::CID, &u32::MAX.to_be_bytes(), &arena,)
                .unwrap(),
            Datum::Cid(u32::MAX)
        );
        assert!(decode_binary_param(crate::sql::types::oid::TID, &tid[..5], &arena).is_err());
        assert!(decode_binary_param(crate::sql::types::oid::CID, &[0; 5], &arena).is_err());
    }

    #[test]
    fn binary_money_parameters_require_one_signed_big_endian_int64() {
        let mut budget = Budget::new(1024);
        let arena = Arena::new(&mut budget, "binary money test", 64).expect("test arena");
        assert_eq!(
            decode_binary_param(
                crate::sql::types::oid::MONEY,
                &(-123_456_i64).to_be_bytes(),
                &arena
            )
            .unwrap(),
            Datum::Money(-123_456)
        );
        assert!(decode_binary_param(crate::sql::types::oid::MONEY, &[0; 7], &arena).is_err());
    }

    #[test]
    fn binary_geometric_parameters_use_the_shared_typed_decoder() {
        let mut budget = Budget::new(2048);
        let arena = Arena::new(&mut budget, "binary point test", 256).expect("test arena");
        let mut point = [0u8; 16];
        point[..8].copy_from_slice(&1.5_f64.to_be_bytes());
        point[8..].copy_from_slice(&(-2.25_f64).to_be_bytes());
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::POINT, &point, &arena)
                .expect("point parameter decodes"),
            Datum::Geometry {
                kind: crate::sql::types::GeometryKind::Point,
                text: "(1.5,-2.25)",
            }
        );
        assert!(decode_binary_param(crate::sql::types::oid::POINT, &point[..15], &arena).is_err());

        point[..8].copy_from_slice(&f64::NAN.to_be_bytes());
        point[8..].copy_from_slice(&f64::INFINITY.to_be_bytes());
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::POINT, &point, &arena)
                .expect("non-finite point parameter decodes"),
            Datum::Geometry {
                kind: crate::sql::types::GeometryKind::Point,
                text: "(NaN,Infinity)",
            }
        );

        let mut lseg = [0u8; 32];
        for (index, value) in [1.0_f64, 2.0, 3.0, 4.0].into_iter().enumerate() {
            lseg[index * 8..][..8].copy_from_slice(&value.to_be_bytes());
        }
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::LSEG, &lseg, &arena)
                .expect("segment parameter decodes"),
            Datum::Geometry {
                kind: crate::sql::types::GeometryKind::Lseg,
                text: "[(1,2),(3,4)]",
            }
        );

        let mut path = [0u8; 37];
        path[1..5].copy_from_slice(&2_i32.to_be_bytes());
        for (index, value) in [1.0_f64, 2.0, 3.0, 4.0].into_iter().enumerate() {
            path[5 + index * 8..][..8].copy_from_slice(&value.to_be_bytes());
        }
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::PATH, &path, &arena)
                .expect("path parameter decodes"),
            Datum::Geometry {
                kind: crate::sql::types::GeometryKind::Path,
                text: "[(1,2),(3,4)]",
            }
        );

        let mut circle = [0u8; 24];
        circle[16..].copy_from_slice(&f64::NAN.to_be_bytes());
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::CIRCLE, &circle, &arena)
                .expect("NaN circle radius decodes"),
            Datum::Geometry {
                kind: crate::sql::types::GeometryKind::Circle,
                text: "<(0,0),NaN>",
            }
        );
        circle[16..].copy_from_slice(&(-1.0_f64).to_be_bytes());
        assert!(decode_binary_param(crate::sql::types::oid::CIRCLE, &circle, &arena).is_err());
    }

    #[test]
    fn binary_network_parameters_validate_their_wire_shape() {
        let mut budget = Budget::new(1024);
        let arena = Arena::new(&mut budget, "binary network test", 16).expect("test arena");
        let inet = [2, 24, 0, 4, 192, 0, 2, 9];
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::INET, &inet, &arena)
                .expect("IPv4 inet decodes"),
            Datum::Inet(
                crate::sql::net::NetAddr::new(
                    4,
                    24,
                    [192, 0, 2, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                )
                .expect("valid IPv4 network value"),
            )
        );
        for malformed in [
            &[4, 24, 0, 16, 0, 0, 0, 0][..],
            &[2, 33, 0, 4, 192, 0, 2, 9][..],
            &[2, 24, 0, 16, 192, 0, 2, 9][..],
        ] {
            assert!(
                decode_binary_param(crate::sql::types::oid::INET, malformed, &arena).is_err(),
                "malformed inet parameter must fail: {malformed:?}"
            );
        }
        assert!(
            decode_binary_param(crate::sql::types::oid::CIDR, &inet, &arena).is_err(),
            "cidr parameters cannot carry host bits"
        );
    }

    #[test]
    fn binary_oid_family_uses_the_shared_four_byte_representation() {
        let mut budget = Budget::new(1024);
        let arena = Arena::new(&mut budget, "binary oid test", 16).expect("test arena");
        let bytes = 12_345i32.to_be_bytes();
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::OID, &u32::MAX.to_be_bytes(), &arena)
                .expect("OID parameter decodes"),
            Datum::Oid(u32::MAX)
        );
        for oid in [
            crate::sql::types::oid::REGCLASS,
            crate::sql::types::oid::REGTYPE,
            crate::sql::types::oid::REGROLE,
            crate::sql::types::oid::REGCONFIG,
            crate::sql::types::oid::REGDICTIONARY,
            crate::sql::types::oid::REGCOLLATION,
        ] {
            assert_eq!(
                decode_binary_param(oid, &bytes, &arena).expect("OID-family parameter decodes"),
                Datum::Int4(12_345)
            );
        }
    }

    #[test]
    fn binary_int2vector_uses_postgresql_array_representation() {
        let mut budget = Budget::new(1024);
        let arena = Arena::new(&mut budget, "binary int2vector test", 64).expect("test arena");
        let bytes = [
            0, 0, 0, 1, // dimensions
            0, 0, 0, 0, // no nulls
            0, 0, 0, 21, // int2 element OID
            0, 0, 0, 2, // length
            0, 0, 0, 0, // lower bound
            0, 0, 0, 2, 0, 1, // first element
            0, 0, 0, 2, 0, 2, // second element
        ];
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::INT2VECTOR, &bytes, &arena)
                .expect("int2vector decodes"),
            Datum::Int2Vector {
                lower_bound: 0,
                raw: &[1, 0, 2, 0]
            }
        );
    }

    #[test]
    fn binary_oidvector_uses_postgresql_array_representation() {
        let mut budget = Budget::new(1024);
        let arena = Arena::new(&mut budget, "binary oidvector test", 64).expect("test arena");
        let bytes = [
            0, 0, 0, 1, // dimensions
            0, 0, 0, 0, // no nulls
            0, 0, 0, 26, // oid element OID
            0, 0, 0, 1, // length
            0, 0, 0, 0, // lower bound
            0, 0, 0, 4, 0, 0, 12, 54, // element
        ];
        assert_eq!(
            decode_binary_param(crate::sql::types::oid::OIDVECTOR, &bytes, &arena)
                .expect("oidvector decodes"),
            Datum::OidVector {
                lower_bound: 0,
                raw: &[54, 12, 0, 0]
            }
        );
    }

    #[test]
    fn login_verifier_makes_bootstrap_and_role_credentials_disjoint() {
        let login = crate::sql::RoleLogin {
            identity: crate::storage::SessionIdentity::bootstrap(),
            slot: 0,
            can_login: true,
            valid: true,
            superuser: true,
            replication: true,
            connection_limit: -1,
            password: None,
        };
        assert!(!reject_role_login(
            AuthMode::Trust,
            login,
            LoginVerifier::Rejected
        ));
        assert!(reject_role_login(
            AuthMode::Password,
            login,
            LoginVerifier::Rejected
        ));
        assert!(reject_role_login(
            AuthMode::ScramSha256,
            login,
            LoginVerifier::Rejected
        ));
        assert!(!reject_role_login(
            AuthMode::Password,
            login,
            LoginVerifier::Bootstrap
        ));
        assert!(matches!(
            login_verifier_for("postgres", login, true),
            LoginVerifier::Bootstrap
        ));
        assert!(matches!(
            login_verifier_for("application", login, true),
            LoginVerifier::Rejected
        ));
        let server = ScramServer::derive("role-password", [7; 16], 4096);
        let role_verifier = crate::storage::RoleCredential::Scram(server);
        assert!(!reject_role_login(
            AuthMode::ScramSha256,
            login,
            LoginVerifier::Role(role_verifier)
        ));
        let role_login = crate::sql::RoleLogin {
            password: Some(role_verifier),
            ..login
        };
        assert!(matches!(
            login_verifier_for("postgres", role_login, true),
            LoginVerifier::Role(_)
        ));
    }

    #[test]
    fn md5_challenge_uses_postgresqls_two_stage_wire_digest() {
        let inner = md5_inner("credential-secret", "credential_md5").unwrap();
        assert_eq!(&inner, b"47fcb6615d41c53cd39822141eb05da2");
        assert_eq!(
            &md5_response(&inner, &[1, 2, 3, 4]),
            b"md54e4a86766f5d975b640c2b33fb27afd8"
        );
    }

    #[test]
    fn replication_requires_a_replication_role_or_superuser() {
        let login = crate::sql::RoleLogin {
            identity: crate::storage::SessionIdentity::bootstrap(),
            slot: 0,
            can_login: true,
            valid: true,
            superuser: false,
            replication: false,
            connection_limit: -1,
            password: None,
        };
        assert!(reject_replication_login(ReplicationMode::Logical, login));
        assert!(reject_replication_login(ReplicationMode::Physical, login));
        assert!(!reject_replication_login(ReplicationMode::None, login));
        let replication_login = crate::sql::RoleLogin {
            replication: true,
            ..login
        };
        assert!(!reject_replication_login(
            ReplicationMode::Logical,
            replication_login
        ));
        let superuser_login = crate::sql::RoleLogin {
            superuser: true,
            ..login
        };
        assert!(!reject_replication_login(
            ReplicationMode::Physical,
            superuser_login
        ));
    }

    #[test]
    fn logical_slot_creation_command_is_strict_and_pgoutput_only() {
        let command = parse_logical_replication_command(
            "CREATE_REPLICATION_SLOT changes LOGICAL pgoutput NOEXPORT_SNAPSHOT;",
        )
        .unwrap();
        let LogicalReplicationCommand::CreateSlot {
            name,
            export_snapshot,
            behavior,
        } = command
        else {
            panic!("expected CREATE_REPLICATION_SLOT")
        };
        assert_eq!(name.as_str(), "changes");
        assert!(!export_snapshot);
        assert_eq!(behavior, crate::storage::ReplicationSlotBehavior::DEFAULT);
        assert!(
            parse_logical_replication_command(
                "CREATE_REPLICATION_SLOT changes LOGICAL test_decoding"
            )
            .is_err()
        );
        assert!(parse_logical_replication_command("CREATE_REPLICATION_SLOT changes").is_err());
        assert!(
            parse_logical_replication_command(
                "CREATE_REPLICATION_SLOT changes LOGICAL pgoutput trailing"
            )
            .is_err()
        );
        assert!(
            parse_logical_replication_command("CREATE_REPLICATION_SLOT bad/name LOGICAL pgoutput")
                .is_err()
        );
        assert!(
            parse_logical_replication_command("CREATE_REPLICATION_SLOT Bad LOGICAL pgoutput")
                .is_err()
        );
        assert!(
            parse_logical_replication_command("CREATE_REPLICATION_SLOT bad-name LOGICAL pgoutput")
                .is_err()
        );
        assert!(matches!(
            parse_logical_replication_command(
                "CREATE_REPLICATION_SLOT \"changes\" LOGICAL pgoutput"
            ),
            Ok(LogicalReplicationCommand::CreateSlot {
                export_snapshot: true,
                ..
            })
        ));
        assert!(matches!(
            parse_logical_replication_command(
                "CREATE_REPLICATION_SLOT \"changes\" LOGICAL \"pgoutput\" (SNAPSHOT 'nothing')"
            ),
            Ok(LogicalReplicationCommand::CreateSlot {
                export_snapshot: false,
                ..
            })
        ));
        assert!(
            parse_logical_replication_command(
                "CREATE_REPLICATION_SLOT changes LOGICAL \"PGOUTPUT\" (SNAPSHOT 'nothing')"
            )
            .is_err()
        );
        assert!(matches!(
            parse_logical_replication_command(
                "CREATE_REPLICATION_SLOT changes LOGICAL pgoutput (SNAPSHOT 'export')"
            ),
            Ok(LogicalReplicationCommand::CreateSlot {
                export_snapshot: true,
                ..
            })
        ));
        assert!(matches!(
            parse_logical_replication_command(
                "CREATE_REPLICATION_SLOT changes LOGICAL pgoutput (SNAPSHOT 'nothing')"
            ),
            Ok(LogicalReplicationCommand::CreateSlot {
                export_snapshot: false,
                ..
            })
        ));
        assert!(matches!(
            parse_logical_replication_command(
                "CREATE_REPLICATION_SLOT changes LOGICAL pgoutput (SNAPSHOT 'use')"
            ),
            Ok(LogicalReplicationCommand::CreateSlot {
                export_snapshot: false,
                ..
            })
        ));
        let options = parse_logical_replication_command(
            "CREATE_REPLICATION_SLOT changes2 LOGICAL pgoutput (SNAPSHOT 'export', TWO_PHASE false, FAILOVER true)",
        )
        .unwrap();
        assert!(matches!(
            options,
            LogicalReplicationCommand::CreateSlot {
                behavior: crate::storage::ReplicationSlotBehavior {
                    two_phase: false,
                    failover: true,
                },
                ..
            }
        ));
        assert!(matches!(
            parse_logical_replication_command(
                "ALTER_REPLICATION_SLOT changes2 (TWO_PHASE false, FAILOVER true)"
            ),
            Ok(LogicalReplicationCommand::AlterSlot {
                behavior: crate::storage::ReplicationSlotBehavior {
                    two_phase: false,
                    failover: true,
                },
                ..
            })
        ));
        let dropped =
            parse_logical_replication_command("DROP_REPLICATION_SLOT \"changes\"").unwrap();
        let LogicalReplicationCommand::DropSlot { name, wait } = dropped else {
            panic!("expected DROP_REPLICATION_SLOT")
        };
        assert_eq!(name.as_str(), "changes");
        assert!(!wait);
        assert!(matches!(
            parse_logical_replication_command("DROP_REPLICATION_SLOT changes WAIT"),
            Ok(LogicalReplicationCommand::DropSlot { wait: true, .. })
        ));
    }

    #[test]
    fn logical_start_replication_strictly_negotiates_pgoutput() {
        let command = parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '1', publication_names 'changes_pub')",
        )
        .unwrap();
        let LogicalReplicationCommand::Start {
            name,
            publication,
            requested_lsn,
            options,
        } = command
        else {
            panic!("expected START_REPLICATION")
        };
        assert_eq!(name.as_str(), "changes");
        assert_eq!(publication, "changes_pub");
        assert_eq!(requested_lsn, 0);
        assert!(parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 0/0 (\"proto_version\" '4', \"publication_names\" 'changes_pub')"
        )
        .is_ok());
        assert!(parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 0/0 (\"PROTO_VERSION\" '4', \"publication_names\" 'changes_pub')"
        )
        .is_err());
        assert!(parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 0/0 (PROTO_VERSION '4', PUBLICATION_NAMES 'changes_pub')"
        )
        .is_ok());
        assert!(!options.binary);
        assert!(!options.messages);
        assert_eq!(
            options.proto_version,
            crate::pg::pgoutput::ProtocolVersion::V1
        );
        let command = parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 0/0 (publication_names 'changes_pub', binary 'true', proto_version '1')",
        )
        .unwrap();
        let LogicalReplicationCommand::Start { options, .. } = command else {
            panic!("expected START_REPLICATION")
        };
        assert!(options.binary);
        let command = parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 0/0 (publication_names 'changes_pub', messages 'true', proto_version '1')",
        )
        .unwrap();
        let LogicalReplicationCommand::Start { options, .. } = command else {
            panic!("expected START_REPLICATION")
        };
        assert!(options.messages);
        let command = parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 0/0 (publication_names 'changes_pub', binary 'TRUE', proto_version '1')",
        )
        .unwrap();
        let LogicalReplicationCommand::Start { options, .. } = command else {
            panic!("expected START_REPLICATION")
        };
        assert!(options.binary);
        let command = parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '2', publication_names 'changes_pub')",
        )
        .unwrap();
        let LogicalReplicationCommand::Start { options, .. } = command else {
            panic!("expected START_REPLICATION")
        };
        assert_eq!(
            options.proto_version,
            crate::pg::pgoutput::ProtocolVersion::V2
        );
        for (value, expected) in [
            ("3", crate::pg::pgoutput::ProtocolVersion::V3),
            ("4", crate::pg::pgoutput::ProtocolVersion::V4),
        ] {
            let input = format!(
                "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '{value}', publication_names 'changes_pub', messages 'FALSE', streaming 'off', two_phase '0', origin 'none')"
            );
            let command = parse_logical_replication_command(&input).unwrap();
            let LogicalReplicationCommand::Start { options, .. } = command else {
                panic!("expected START_REPLICATION")
            };
            assert_eq!(options.proto_version, expected);
        }
        let command = parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 1/2 (proto_version '1', publication_names 'changes_pub')",
        )
        .unwrap();
        let LogicalReplicationCommand::Start { requested_lsn, .. } = command else {
            panic!("expected START_REPLICATION")
        };
        assert_eq!(requested_lsn, 0x1_0000_0002);
        let command = parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '1', publication_names 'changes_pub,other_pub')",
        )
        .unwrap();
        let LogicalReplicationCommand::Start { publication, .. } = command else {
            panic!("expected START_REPLICATION")
        };
        assert_eq!(publication, "changes_pub,other_pub");
        let command = parse_logical_replication_command(
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '1', publication_names '\"O''Brien\"')",
        )
        .unwrap();
        let LogicalReplicationCommand::Start { publication, .. } = command else {
            panic!("expected START_REPLICATION")
        };
        let mut budget = Budget::new(core::mem::size_of::<SqlName>());
        let mut publications = FixedVec::new(&mut budget, "test publications", 1).unwrap();
        parse_pgoutput_publication_names(publication, &mut publications).unwrap();
        assert_eq!(publications.as_slice()[0].as_str(), "O'Brien");
        let LogicalReplicationCommand::Start { options, .. } =
            parse_logical_replication_command(
                "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '4', publication_names 'changes_pub', streaming 'parallel', two_phase 'true', origin 'any')",
            )
            .unwrap()
        else {
            panic!("expected START_REPLICATION")
        };
        assert_eq!(
            options.streaming,
            crate::storage::SubscriptionStreaming::Parallel
        );
        assert!(options.two_phase);
        assert_eq!(options.origin, crate::storage::SubscriptionOrigin::Any);
        assert!(
            parse_logical_replication_command(
                "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '1')"
            )
            .is_err()
        );
        for input in [
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '5', publication_names 'changes_pub')",
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '1', publication_names 'changes_pub', streaming 'true')",
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '2', publication_names 'changes_pub', two_phase 'true')",
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '4', publication_names 'changes_pub', origin 'local')",
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '1', proto_version '1', publication_names 'changes_pub')",
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '1', publication_names 'changes_pub', messages 'maybe')",
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '1', publication_names 'changes_pub', messages 'true', messages 'false')",
            "START_REPLICATION SLOT changes LOGICAL 0/not-lsn (proto_version '1', publication_names 'changes_pub')",
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '1', publication_names 'changes_pub,')",
            "START_REPLICATION SLOT changes LOGICAL 0/0 (proto_version '1' publication_names 'changes_pub')",
        ] {
            assert!(parse_logical_replication_command(input).is_err(), "{input}");
        }
    }

    #[test]
    fn pgoutput_publication_names_follow_standard_identifier_quoting() {
        let mut budget = Budget::new(4 * core::mem::size_of::<SqlName>());
        let mut publications = FixedVec::new(&mut budget, "test publications", 4).unwrap();
        parse_publication_names("\"sales, west\", Plain, \"say\"\"hi\"", &mut publications)
            .unwrap();
        assert_eq!(publications.as_slice()[0].as_str(), "sales, west");
        assert_eq!(publications.as_slice()[1].as_str(), "plain");
        assert_eq!(publications.as_slice()[2].as_str(), "say\"hi");

        for input in ["\"unterminated", "name trailing", "name,,other", ""] {
            publications.clear();
            assert!(
                parse_publication_names(input, &mut publications).is_err(),
                "{input}"
            );
        }
    }

    #[test]
    fn identify_system_command_accepts_simple_query_terminators() {
        assert!(is_identify_system("IDENTIFY_SYSTEM"));
        assert!(is_identify_system(" identify_system ; \n"));
        assert!(!is_identify_system("IDENTIFY_SYSTEM; SELECT 1"));
    }

    #[test]
    fn only_single_read_only_simple_queries_may_stream_before_publication() {
        for query in [
            "SELECT 1",
            " show search_path; ",
            "VALUES (1)",
            "TABLE users",
        ] {
            assert!(simple_query_can_stream(query), "{query}");
        }
        for query in [
            "",
            "WITH rows AS (SELECT 1) SELECT * FROM rows",
            "SELECT 1; SELECT 2",
            "INSERT INTO users VALUES (1)",
            "SELECT 1; INSERT INTO users VALUES (1)",
        ] {
            assert!(!simple_query_can_stream(query), "{query}");
        }
    }

    #[test]
    fn logical_replication_keeps_simple_sql_out_of_replication_command_dispatch() {
        assert!(is_replication_command(
            ReplicationMode::Logical,
            "IDENTIFY_SYSTEM"
        ));
        assert!(is_replication_command(
            ReplicationMode::Logical,
            "CREATE_REPLICATION_SLOT changes LOGICAL pgoutput"
        ));
        assert!(!is_replication_command(
            ReplicationMode::Logical,
            "SELECT 1"
        ));
        assert!(is_replication_command(
            ReplicationMode::Physical,
            "SELECT 1"
        ));
        assert!(!is_replication_command(
            ReplicationMode::None,
            "IDENTIFY_SYSTEM"
        ));
    }

    #[test]
    fn a_durable_parked_commit_can_retry_without_an_io_notification() {
        let mut config = Config::default_dev();
        config.data_dir = std::env::temp_dir()
            .join(format!("pos3ql-durable-retry-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        config.remove_test_data_dir_on_drop();
        config.max_connections = 2;
        config.max_tables = 4;
        config.row_overlay_slots = 64;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut waiter = Conn::new(&config, &mut budget).unwrap();
        waiter.txn.stage_commit(
            engine.durable_lsn() + 1,
            crate::sql::txn::CommitTarget::Ordinary,
            crate::sql::txn::CommitBarrier::Journal,
        );
        waiter.park(crate::sql::StatementWait::ObjectIo, 0);
        assert!(!waiter.parked_retry_ready(&engine, false));
        assert!(waiter.parked_retry_ready(&engine, true));

        let mut writer = Conn::new(&config, &mut budget).unwrap();
        writer.id = 1;
        writer.enter_ready_for_tests(&engine);
        assert!(writer.recv.append(&frontend(
            wire::FMSG_QUERY,
            b"CREATE TABLE journal_progress (id int)\0"
        )));
        assert!(matches!(
            writer.process_message(&mut engine),
            Step::Continue
        ));
        assert!(!has_backend_message(writer.send.readable(), b'E'));
        engine.commit_wal().unwrap();
        assert!(waiter.parked_retry_ready(&engine, false));
    }

    #[test]
    fn logical_replication_polls_again_after_a_filtered_transaction() {
        fn query(conn: &mut Conn, engine: &mut Engine, sql: &[u8]) {
            conn.send.clear();
            assert!(conn.recv.append(&frontend(wire::FMSG_QUERY, sql)));
            assert!(matches!(conn.process_message(engine), Step::Continue));
            assert!(
                !has_backend_message(conn.send.readable(), b'E'),
                "{:?}",
                String::from_utf8_lossy(conn.send.readable())
            );
        }

        let mut config = Config::default_dev();
        config.data_dir = std::env::temp_dir()
            .join(format!(
                "pos3ql-replication-filtered-{}",
                std::process::id()
            ))
            .to_string_lossy()
            .into_owned();
        config.remove_test_data_dir_on_drop();
        config.max_connections = 2;
        config.max_tables = 4;
        config.row_overlay_slots = 64;
        let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
        let mut engine = Engine::new(&config, &mut budget).unwrap();
        let mut writer = Conn::new(&config, &mut budget).unwrap();
        writer.id = 1;
        writer.enter_ready_for_tests(&engine);
        let mut sender = Conn::new(&config, &mut budget).unwrap();
        sender.id = 2;
        sender.enter_ready_for_tests(&engine);
        sender.replication = ReplicationMode::Logical;
        query(
            &mut writer,
            &mut engine,
            b"CREATE TABLE published (id int PRIMARY KEY); \
              CREATE TABLE filtered (id int PRIMARY KEY); \
              CREATE PUBLICATION updates FOR TABLE published\0",
        );
        query(
            &mut sender,
            &mut engine,
            b"CREATE_REPLICATION_SLOT changes LOGICAL pgoutput\0",
        );
        query(
            &mut writer,
            &mut engine,
            b"INSERT INTO filtered VALUES (1)\0",
        );
        query(
            &mut writer,
            &mut engine,
            b"INSERT INTO published VALUES (2)\0",
        );
        query(
            &mut sender,
            &mut engine,
            b"START_REPLICATION SLOT changes LOGICAL 0/0 \
              (proto_version '1', publication_names 'updates')\0",
        );
        assert!(has_backend_message(sender.send.readable(), b'W'));
        assert_eq!(sender.replication_poll_remaining(), None);
        sender.send.clear();

        assert_eq!(sender.pump_replication(&mut engine), After::Continue);
        assert!(sender.send.is_empty());
        assert_eq!(sender.replication_poll_remaining(), Some(Duration::ZERO));
        for _ in 0..3 {
            assert_eq!(sender.pump_replication(&mut engine), After::Continue);
            if !sender.send.is_empty() {
                break;
            }
            assert_eq!(sender.replication_poll_remaining(), Some(Duration::ZERO));
        }
        assert!(has_backend_message(sender.send.readable(), b'd'));
        assert_eq!(sender.replication_poll_remaining(), None);
        sender.stop_replication(&mut engine);
    }

    #[test]
    fn standby_status_requires_postgresqls_complete_typed_envelope() {
        let mut status = [0_u8; 34];
        status[0] = b'r';
        status[1..9].copy_from_slice(&30_u64.to_be_bytes());
        status[9..17].copy_from_slice(&20_u64.to_be_bytes());
        status[17..25].copy_from_slice(&10_u64.to_be_bytes());
        status[25..33].copy_from_slice(&42_i64.to_be_bytes());
        status[33] = 1;
        assert_eq!(
            standby_status_update(&status),
            Some(StandbyStatusUpdate {
                flush_lsn: 20,
                reply_requested: true,
            })
        );

        status[17..25].copy_from_slice(&21_u64.to_be_bytes());
        assert_eq!(
            standby_status_update(&status),
            Some(StandbyStatusUpdate {
                flush_lsn: 20,
                reply_requested: true,
            })
        );
        status[17..25].copy_from_slice(&10_u64.to_be_bytes());
        status[33] = 2;
        assert_eq!(standby_status_update(&status), None);
        assert_eq!(standby_status_update(&status[..33]), None);
    }

    #[test]
    fn hot_standby_feedback_requires_postgresqls_complete_typed_envelope() {
        let mut feedback = [0_u8; 25];
        feedback[0] = b'h';
        feedback[1..9].copy_from_slice(&42_i64.to_be_bytes());
        feedback[9..13].copy_from_slice(&10_u32.to_be_bytes());
        feedback[13..17].copy_from_slice(&1_u32.to_be_bytes());
        feedback[17..21].copy_from_slice(&20_u32.to_be_bytes());
        feedback[21..25].copy_from_slice(&2_u32.to_be_bytes());
        assert!(hot_standby_feedback(&feedback));
        assert!(!hot_standby_feedback(&feedback[..24]));
        feedback[0] = b'r';
        assert!(!hot_standby_feedback(&feedback));
    }

    #[test]
    fn commit_protocol_parks_before_publication() {
        use crate::storage::{EntryCleanup, HeapCleanup, RowCleanupTarget, RowCleanupTask};
        use std::sync::atomic::Ordering;

        fn query(conn: &mut Conn, sql: &str) {
            conn.send.clear();
            let mut payload = sql.as_bytes().to_vec();
            payload.push(0);
            assert!(conn.recv.append(&frontend(wire::FMSG_QUERY, &payload)));
        }
        fn step(conn: &mut Conn, engine: &mut Engine) -> Step {
            crate::mem::guard::forbid_alloc(|| conn.process_message(engine))
        }
        fn success(conn: &mut Conn, engine: &mut Engine, sql: &str) {
            query(conn, sql);
            assert!(matches!(step(conn, engine), Step::Continue));
            assert!(
                !has_backend_message(conn.send.readable(), wire::MSG_ERROR_RESPONSE),
                "{sql}: {}",
                String::from_utf8_lossy(conn.send.readable())
            );
        }
        fn count_rows(conn: &Conn) -> usize {
            let mut bytes = conn.send.readable();
            let mut rows = 0;
            while !bytes.is_empty() {
                rows += usize::from(bytes[0] == wire::MSG_DATA_ROW);
                let length = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize;
                bytes = &bytes[1 + length..];
            }
            rows
        }

        for outcome in [
            "cancel",
            "timeout",
            "recover",
            "sync",
            "copy",
            "copy-cancel",
            "copy-timeout",
        ] {
            let name = format!("commit-hold-protocol-{outcome}-{}", std::process::id());
            let directory = std::env::temp_dir().join(&name);
            let mut config = Config::default_dev();
            config.data_dir = directory.to_string_lossy().into_owned();
            config.max_tables = 8;
            config.max_connections = 2;
            config.block_cache_bytes = 0;
            config.disk_cache_bytes = 0;
            config.wal_bytes = 1 << 20;
            config.wal_buffer_bytes = 1 << 16;
            config.wal_upload_buffer_bytes = 1 << 16;
            config.object_store_on = true;
            config.object_store_bucket = name;
            config.wal_upload = true;
            config.wal_upload_sync = true;
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
            let server = crate::sql::HttpObjectServer::start(&mut config);
            let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
            let mut engine = Engine::new(&config, &mut budget).unwrap();
            let mut conn = Conn::new(&config, &mut budget).unwrap();
            conn.enter_ready_for_tests(&engine);
            success(
                &mut conn,
                &mut engine,
                "CREATE TABLE commit_cold(id integer PRIMARY KEY);
                 INSERT INTO commit_cold SELECT generate_series(1, 40);
                 CREATE TABLE commit_rows(id integer REFERENCES commit_cold(id)
                   DEFERRABLE INITIALLY DEFERRED);
                 CREATE TABLE commit_audit(n integer);
                 CREATE FUNCTION commit_audit_fn() RETURNS trigger LANGUAGE plpgsql AS
                 $$BEGIN INSERT INTO commit_audit VALUES(NEW.id + 1); RETURN NEW; END$$;
                 CREATE TRIGGER commit_audit AFTER INSERT ON commit_rows
                   FOR EACH ROW EXECUTE FUNCTION commit_audit_fn()",
            );
            engine.commit_wal().unwrap();
            assert!(crate::mem::guard::forbid_alloc(|| engine.checkpoint()).unwrap());
            let storage = engine.publication_storage_for_tests();
            let table = storage.find_table("public", "commit_cold").unwrap();
            storage.finish_row_cleanup(
                RowCleanupTask::HeapRows(HeapCleanup::AllSaved),
                RowCleanupTarget::Table(table),
            );
            storage.finish_row_cleanup(
                RowCleanupTask::SavedEntries(EntryCleanup::AllSaved),
                RowCleanupTarget::Table(table),
            );
            engine.enable_async_block_reads();
            engine.enable_async_durability();

            if outcome.starts_with("copy") {
                if outcome == "copy-timeout" {
                    success(&mut conn, &mut engine, "SET statement_timeout = '30s'");
                }
                success(&mut conn, &mut engine, "COPY commit_rows FROM STDIN");
                assert!(has_backend_message(
                    conn.send.readable(),
                    wire::MSG_COPY_IN_RESPONSE
                ));
                conn.send.clear();
                assert!(conn.recv.append(&frontend(wire::FMSG_COPY_DATA, b"19\n")));
                assert!(matches!(step(&mut conn, &mut engine), Step::Continue));
                assert!(conn.recv.append(&frontend(wire::FMSG_COPY_DONE, &[])));
            } else if outcome == "sync" {
                conn.send.clear();
                assert!(conn.recv.append(&frontend(
                    wire::FMSG_PARSE,
                    b"\0INSERT INTO commit_rows VALUES (19) RETURNING id\0\0\0",
                )));
                assert!(
                    conn.recv
                        .append(&frontend(wire::FMSG_BIND, b"\0\0\0\0\0\0\0\0"))
                );
                assert!(
                    conn.recv
                        .append(&frontend(wire::FMSG_EXECUTE, b"\0\0\0\0\0"))
                );
                for _ in 0..3 {
                    assert!(matches!(step(&mut conn, &mut engine), Step::Continue));
                }
                assert_eq!(count_rows(&conn), 1);
                assert!(conn.recv.append(&frontend(wire::FMSG_SYNC, &[])));
            } else {
                success(
                    &mut conn,
                    &mut engine,
                    "BEGIN; INSERT INTO commit_rows VALUES (19);
                     DECLARE commit_hold NO SCROLL CURSOR WITH HOLD FOR SELECT id FROM commit_cold",
                );
                if outcome == "timeout" {
                    success(
                        &mut conn,
                        &mut engine,
                        "SET LOCAL statement_timeout = '30s'",
                    );
                }
                query(&mut conn, "COMMIT");
            }

            let requests = server.requests.load(Ordering::Acquire);
            server.hold_response.store(true, Ordering::Release);
            assert!(matches!(step(&mut conn, &mut engine), Step::Parked));
            assert_eq!(conn.parked_wait, crate::sql::StatementWait::ObjectIo);
            assert!(conn.txn.commit_preparing());
            assert!(conn.txn.staged_commit().is_none());
            if matches!(outcome, "timeout" | "copy-timeout") {
                assert!(
                    conn.txn
                        .suspended_statement_deadline()
                        .is_some_and(|deadline| deadline > 0),
                    "{outcome}: commit preparation did not retain the statement deadline"
                );
            }
            assert!(!has_backend_message(
                conn.send.readable(),
                wire::MSG_READY_FOR_QUERY
            ));

            let deadline = crate::test_wait::deadline();
            while server.requests.load(Ordering::Acquire) == requests {
                assert!(
                    Instant::now() < deadline,
                    "{outcome}: no commit GET reached the server"
                );
                crate::mem::guard::forbid_alloc(|| {
                    let slots = engine.maintenance().block_read_slots();
                    for slot in 0..slots {
                        engine
                            .maintenance()
                            .advance_pending_block_read(slot)
                            .unwrap();
                    }
                });
                std::thread::yield_now();
            }
            if matches!(outcome, "cancel" | "copy-cancel") {
                assert!(crate::mem::guard::forbid_alloc(
                    || conn.cancel_parked(&mut engine)
                ));
            } else if matches!(outcome, "timeout" | "copy-timeout") {
                conn.txn.expire_suspended_statement_deadline();
                assert!(crate::mem::guard::forbid_alloc(|| {
                    conn.retry_parked(&mut engine, &[0; 16], true).is_some()
                }));
            }
            server.hold_response.store(false, Ordering::Release);

            if matches!(outcome, "recover" | "sync" | "copy") {
                let deadline = crate::test_wait::deadline();
                while conn.txn.staged_commit().is_none() {
                    assert!(conn.parked && std::time::Instant::now() < deadline);
                    crate::mem::guard::forbid_alloc(|| {
                        let slots = engine.maintenance().block_read_slots();
                        for slot in 0..slots {
                            engine
                                .maintenance()
                                .advance_pending_block_read(slot)
                                .unwrap();
                        }
                        let _ = conn.retry_parked(&mut engine, &[0; 16], true);
                    });
                    std::thread::yield_now();
                }
                assert!(!conn.txn.commit_preparing());
                assert!(!has_backend_message(
                    conn.send.readable(),
                    wire::MSG_READY_FOR_QUERY
                ));
                assert!(!crate::mem::guard::forbid_alloc(
                    || conn.cancel_parked(&mut engine)
                ));
                engine.commit_wal().unwrap();
                assert!(crate::mem::guard::forbid_alloc(|| {
                    conn.retry_parked(&mut engine, &[0; 16], true).is_some()
                }));
                assert!(!has_backend_message(
                    conn.send.readable(),
                    wire::MSG_ERROR_RESPONSE
                ));
                if outcome == "sync" {
                    assert_eq!(count_rows(&conn), 1);
                } else if outcome == "copy" {
                    assert!(
                        conn.send
                            .readable()
                            .windows(7)
                            .any(|bytes| bytes == b"COPY 1\0")
                    );
                } else {
                    assert!(has_backend_message(
                        conn.send.readable(),
                        wire::MSG_COMMAND_COMPLETE
                    ));
                }
            } else {
                assert!(
                    conn.send
                        .readable()
                        .windows(5)
                        .any(|bytes| bytes == b"57014")
                );
                assert!(!has_backend_message(
                    conn.send.readable(),
                    wire::MSG_COMMAND_COMPLETE
                ));
                assert!(
                    !engine.read_owner_awaits_read(),
                    "{outcome}: commit GET still held"
                );
            }
            assert!(
                !conn.parked && conn.recv.is_empty() && !conn.txn.is_active(),
                "{outcome}"
            );
            assert!(conn.send.readable().ends_with(b"Z\0\0\0\x05I"));

            if outcome == "recover" {
                // Drop the reply and the entire local store before reconnecting.
                drop((conn, engine));
                std::fs::remove_dir_all(&directory).unwrap();
                let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
                engine = Engine::new(&config, &mut budget).unwrap();
                conn = Conn::new(&config, &mut budget).unwrap();
                conn.enter_ready_for_tests(&engine);
            }
            success(&mut conn, &mut engine, "SELECT id FROM commit_rows");
            let committed = matches!(outcome, "recover" | "sync" | "copy");
            assert_eq!(count_rows(&conn), usize::from(committed));
            if committed {
                assert!(
                    conn.send
                        .readable()
                        .windows(6)
                        .any(|bytes| bytes == b"\0\0\0\x0219")
                );
            }
            success(&mut conn, &mut engine, "SELECT n FROM commit_audit");
            assert_eq!(count_rows(&conn), usize::from(committed));
            if committed {
                assert!(
                    conn.send
                        .readable()
                        .windows(6)
                        .any(|bytes| bytes == b"\0\0\0\x0220")
                );
            } else {
                query(&mut conn, "FETCH ALL FROM commit_hold");
                assert!(matches!(step(&mut conn, &mut engine), Step::Continue));
                assert!(
                    conn.send
                        .readable()
                        .windows(5)
                        .any(|bytes| bytes == b"34000")
                );
            }
            drop((conn, engine, server));
            std::fs::remove_dir_all(directory).unwrap();
            crate::object_store::sim::drop_namespace(&config.object_store_bucket);
        }
    }

    #[test]
    fn commit_admission_protocol_resumes_cancels_and_times_out_before_durability() {
        fn request(conn: &mut Conn, engine: &mut Engine, sql: &str) {
            conn.send.clear();
            let mut payload = sql.as_bytes().to_vec();
            payload.push(0);
            assert!(conn.recv.append(&frontend(wire::FMSG_QUERY, &payload)));
            assert!(matches!(
                crate::mem::guard::forbid_alloc(|| conn.process_message(engine)),
                Step::Continue
            ));
            assert!(
                !has_backend_message(conn.send.readable(), wire::MSG_ERROR_RESPONSE),
                "{sql}: {}",
                String::from_utf8_lossy(conn.send.readable())
            );
        }
        fn count(mut bytes: &[u8], kind: u8) -> usize {
            let mut found = 0;
            while !bytes.is_empty() {
                let length = u32::from_be_bytes(bytes[1..5].try_into().unwrap()) as usize + 1;
                found += usize::from(bytes[0] == kind);
                bytes = &bytes[length..];
            }
            found
        }
        for extended in [false, true] {
            for outcome in ["resume", "cancel", "timeout"] {
                let directory = std::env::temp_dir().join(format!(
                    "commit-admission-protocol-{extended}-{outcome}-{}",
                    std::process::id()
                ));
                let mut config = Config::default_dev();
                config.data_dir = directory.to_string_lossy().into_owned();
                config.max_connections = 2;
                config.max_tables = 3;
                config.max_sequences = 1;
                config.max_routines = 1;
                config.row_overlay_slots = 16;
                config.txn_rows = 8;
                config.max_ddl_per_transaction = 16;
                config.max_value_indexes = 4;
                config.value_index_rows = 16;
                let mut budget = crate::sql::test_engine_budget(&config, 1 << 29);
                let mut engine = Engine::new(&config, &mut budget).unwrap();
                let mut conn = Conn::new(&config, &mut budget).unwrap();
                let mut blocker = Conn::new(&config, &mut budget).unwrap();
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                let other_client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                let role = engine.role_login("postgres").unwrap().identity;
                for (connection, id) in [(&mut conn, 73), (&mut blocker, 74)] {
                    let (socket, _) = listener.accept().unwrap();
                    socket.set_nonblocking(true).unwrap();
                    connection.open(socket, id).unwrap();
                    connection.enter_ready_for_tests(&engine);
                    engine
                        .register_backend(
                            id,
                            crate::storage::DatabaseOid::POSTGRES,
                            role,
                            "",
                            None,
                            -1,
                            connection.backend_start,
                            false,
                            None,
                            None,
                            None,
                        )
                        .unwrap();
                }
                request(
                    &mut conn,
                    &mut engine,
                    "CREATE SEQUENCE protocol_admission_calls; \
                     CREATE TABLE protocol_admission_parent(id integer PRIMARY KEY DEFAULT nextval('protocol_admission_calls')); \
                     CREATE TABLE protocol_admission_child(parent_id integer REFERENCES protocol_admission_parent(id)); \
                     CREATE TABLE protocol_admission_audit(id integer); \
                     CREATE FUNCTION protocol_admission_trigger() RETURNS trigger LANGUAGE plpgsql AS \
                     $$BEGIN INSERT INTO protocol_admission_audit VALUES(nextval('protocol_admission_calls')); RETURN NEW; END$$; \
                     CREATE CONSTRAINT TRIGGER protocol_admission_deferred AFTER INSERT ON protocol_admission_parent \
                     DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION protocol_admission_trigger()",
                );
                request(
                    &mut blocker,
                    &mut engine,
                    "BEGIN; LOCK TABLE protocol_admission_child IN ROW EXCLUSIVE MODE",
                );
                conn.send.clear();
                if extended {
                    for (sql, describe) in [
                        (
                            "INSERT INTO protocol_admission_parent DEFAULT VALUES RETURNING id",
                            true,
                        ),
                        (
                            "ALTER TABLE protocol_admission_parent RENAME TO protocol_admission_renamed",
                            false,
                        ),
                    ] {
                        let mut parse = vec![0];
                        parse.extend_from_slice(sql.as_bytes());
                        parse.extend_from_slice(&[0, 0, 0]);
                        conn.recv.append(&frontend(wire::FMSG_PARSE, &parse));
                        conn.recv
                            .append(&frontend(wire::FMSG_BIND, b"\0\0\0\0\0\0\0\0"));
                        if describe {
                            conn.recv.append(&frontend(wire::FMSG_DESCRIBE, b"P\0"));
                        }
                        conn.recv
                            .append(&frontend(wire::FMSG_EXECUTE, b"\0\0\0\0\0"));
                    }
                    conn.recv.append(&frontend(wire::FMSG_SYNC, &[]));
                } else {
                    conn.recv.append(&frontend(wire::FMSG_QUERY,
                        b"INSERT INTO protocol_admission_parent DEFAULT VALUES RETURNING id; ALTER TABLE protocol_admission_parent RENAME TO protocol_admission_renamed\0"));
                }
                loop {
                    match crate::mem::guard::forbid_alloc(|| conn.process_message(&mut engine)) {
                        Step::Continue => assert!(
                            !conn.recv.is_empty(),
                            "admission must park before consuming the boundary"
                        ),
                        Step::Parked => break,
                        Step::NeedMoreData | Step::Close => panic!(
                            "query did not reach admission: {}",
                            String::from_utf8_lossy(conn.send.readable())
                        ),
                    }
                }
                assert_eq!(conn.parked_wait, crate::sql::StatementWait::Lock);
                assert!(
                    conn.txn.commit_admission().is_some() && conn.txn.staged_commit().is_none()
                );
                let sequence = engine
                    .publication_storage_for_tests()
                    .sequence_slot("public", "protocol_admission_calls", conn.txn.txid)
                    .unwrap();
                assert_eq!(
                    engine
                        .publication_storage_for_tests()
                        .sequence_value_for(sequence, conn.txn.txid),
                    (2, true)
                );
                let prefix = conn.send.readable().to_vec();
                // Another resource of the holder can clear this edge before
                // the relation lock itself is released.
                engine
                    .publication_storage_for_tests()
                    .wake_transaction_waiters(blocker.txn.txid);
                let pending = crate::mem::guard::forbid_alloc(|| {
                    conn.retry_parked(&mut engine, &[0; 16], true).unwrap()
                });
                assert_eq!(pending.after, After::Continue);
                assert!(conn.parked);
                assert_eq!(conn.send.readable(), prefix);
                assert_eq!(
                    engine
                        .publication_storage_for_tests()
                        .sequence_value_for(sequence, conn.txn.txid),
                    (2, true)
                );
                if outcome == "cancel" {
                    assert!(crate::mem::guard::forbid_alloc(
                        || conn.cancel_parked(&mut engine)
                    ));
                } else {
                    if outcome == "resume" {
                        request(&mut blocker, &mut engine, "ROLLBACK");
                    } else {
                        conn.parked_deadline = Some(Instant::now());
                    }
                    let pending = crate::mem::guard::forbid_alloc(|| {
                        conn.retry_parked(&mut engine, &[0; 16], true).unwrap()
                    });
                    assert_eq!(pending.after, After::Continue);
                }
                assert!(!conn.parked && conn.recv.is_empty());
                assert_eq!(conn.phase, Phase::Ready);
                assert!(!conn.txn.is_active());
                assert!(conn.txn.commit_admission().is_none());
                assert_eq!(count(conn.send.readable(), wire::MSG_ROW_DESCRIPTION), 1);
                assert_eq!(count(conn.send.readable(), wire::MSG_DATA_ROW), 1);
                // A simple Query reports its last tag only after the commit
                // succeeds; each Execute reports its own before Sync commits.
                assert_eq!(
                    count(conn.send.readable(), wire::MSG_COMMAND_COMPLETE),
                    if extended || outcome == "resume" {
                        2
                    } else {
                        1
                    }
                );
                assert_eq!(count(conn.send.readable(), wire::MSG_READY_FOR_QUERY), 1);
                assert_eq!(
                    has_backend_message(conn.send.readable(), wire::MSG_ERROR_RESPONSE),
                    outcome != "resume"
                );
                assert_eq!(
                    engine
                        .publication_storage_for_tests()
                        .find_table("public", "protocol_admission_renamed")
                        .is_some(),
                    outcome == "resume"
                );
                assert_eq!(
                    engine
                        .publication_storage_for_tests()
                        .sequence_value_for(sequence, 0),
                    (2, true)
                );
                if blocker.txn.is_active() {
                    request(&mut blocker, &mut engine, "ROLLBACK");
                }
                assert!(engine.fatal_commit_failure().is_none());
                engine.drop_connection(73);
                engine.drop_connection(74);
                drop((conn, blocker, client, other_client, engine));
                std::fs::remove_dir_all(directory).unwrap();
            }
        }
    }
}
