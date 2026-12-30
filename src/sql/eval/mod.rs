//! Expression evaluation with PostgreSQL semantics: three-valued logic,
//! NULL propagation through operators, checked integer arithmetic
//! (overflow is an error, not a wrap), and division by zero as SQLSTATE
//! 22012 for integers and floats alike.

use crate::mem::arena::Arena;
use crate::stack_format;
use crate::util::StackStr;

use super::ast::{BinaryOp, CastBinding, Collation, Expr, GroupingSet, UnaryOp};
use super::numeric::Numeric;
use super::types::{ArrElem, ColType, Datum, RecordField};

/// The selected callable identity, or the reason no unique callable was selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineCallSelection {
    Stored(usize),
    Builtin { oid: i32, schema: &'static str },
    Absent,
    Ambiguous,
    WrongKind { is_procedure: bool },
}

mod cast;
pub mod funcs;
pub use cast::{cast, cast_to, fit_bits, int_to_bits};
pub(crate) use cast::{
    cast_to_text, parse_bits_text, parse_bytea, parse_int_bounded, parse_int_literal, parse_oid,
    parse_uuid, validate_bits, validate_catalog_reference_cast, validate_geometry_cast,
    validate_geometry_type_cast,
};

pub(crate) mod args;
mod operators;
pub(crate) use args::*;

mod pattern;
pub(crate) use pattern::{RegexSplit, for_each_regex_split, regexp_match_array};
pub use pattern::{like_match, regex_split_count_pub, regex_split_piece_at_pub, regexp_options};
pub(crate) use pattern::{regex_substring, similar_to_posix, sql_regex_substring};

pub(crate) use operators::arithmetic;
pub(crate) use operators::hash_key_catalog;
pub(crate) use operators::{
    binary, builtin_record_field_type_name, check_record_field_types, coerce_unknown, membership_eq,
};
pub use operators::{
    compare_datums, compare_datums_collated, compare_datums_with_catalog, hash_key,
};
use operators::{compare_text_collated, logic, range_mismatch, unary};

pub use crate::sql::error_text::{DiagnosticText, DiagnosticWriter};

/// DETAIL/HINT for the next error or notice stay separate from `SqlError`.
/// Exception handlers and the wire responder consume this worker-local slot
/// when taking ownership of the diagnostic. The text is kept whole in the
/// error text pool (`error_text_bytes`, `error_text_leases`); text that does
/// not fit makes the diagnostic report that exhaustion's `54000` instead.
#[derive(Clone)]
pub struct Diagnostic {
    pub detail: Option<crate::sql::error_text::ErrorText>,
    pub hint: Option<crate::sql::error_text::ErrorText>,
    pub objects: ErrorObjects,
    /// Why a DETAIL or HINT could not be kept; the error or notice is
    /// reported as this `54000` in its place.
    pub(crate) exhausted: Option<crate::sql::error_text::TextExhausted>,
}

/// The longest schema, table, column, data type or constraint name an error
/// reports. Catalog names are at most 63 bytes; `RAISE ... USING` accepts
/// longer text up to this bound and rejects the rest with 54000.
pub const MAX_ERROR_OBJECT_BYTES: usize = 1024;

/// The database objects PostgreSQL names in an error's `s`, `t`, `c`, `d`
/// and `n` fields.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct ErrorObjects {
    pub schema: Option<StackStr<MAX_ERROR_OBJECT_BYTES>>,
    pub table: Option<StackStr<MAX_ERROR_OBJECT_BYTES>>,
    pub column: Option<StackStr<MAX_ERROR_OBJECT_BYTES>>,
    pub datatype: Option<StackStr<MAX_ERROR_OBJECT_BYTES>>,
    pub constraint: Option<StackStr<MAX_ERROR_OBJECT_BYTES>>,
}

impl ErrorObjects {
    /// A table's schema and name, as `errtable` reports them.
    pub fn table(schema: &str, table: &str) -> Self {
        Self {
            schema: Some(StackStr::from_str(schema)),
            table: Some(StackStr::from_str(table)),
            ..Self::default()
        }
    }

    /// A table constraint, as `errtableconstraint` reports it.
    pub fn table_constraint(schema: &str, table: &str, constraint: &str) -> Self {
        Self {
            constraint: Some(StackStr::from_str(constraint)),
            ..Self::table(schema, table)
        }
    }

    /// A table column, as `errtablecol` reports it.
    pub fn table_column(schema: &str, table: &str, column: &str) -> Self {
        Self {
            column: Some(StackStr::from_str(column)),
            ..Self::table(schema, table)
        }
    }

    /// A data type and optionally one of its constraints, as
    /// `errdatatype` and `errdomainconstraint` report them.
    pub fn datatype(schema: &str, datatype: &str, constraint: Option<&str>) -> Self {
        Self {
            schema: Some(StackStr::from_str(schema)),
            datatype: Some(StackStr::from_str(datatype)),
            constraint: constraint.map(StackStr::from_str),
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Each present field with its ErrorResponse code, in PostgreSQL's
    /// field order.
    pub fn fields(&self) -> impl Iterator<Item = (u8, &str)> {
        [
            (b's', &self.schema),
            (b't', &self.table),
            (b'c', &self.column),
            (b'd', &self.datatype),
            (b'n', &self.constraint),
        ]
        .into_iter()
        .filter_map(|(code, value)| value.as_ref().map(|value| (code, value.as_str())))
    }
}

std::thread_local! {
    static PENDING_DIAGNOSTIC: core::cell::RefCell<Option<Diagnostic>> =
        const { core::cell::RefCell::new(None) };
}

/// Pending errors and queued messages move with the connection between SQL threads.
#[derive(Default)]
pub(crate) struct ThreadCarry {
    diagnostic: Option<Diagnostic>,
    fold_error: Option<SqlError>,
    messages: Option<Box<EvalMessages>>,
}

impl ThreadCarry {
    pub(crate) fn new(
        budget: &mut crate::mem::budget::Budget,
    ) -> Result<Self, crate::mem::budget::BudgetError> {
        budget.draw(message_budget_bytes(), "connection evaluation messages")?;
        Ok(Self {
            messages: Some(Box::new(EvalMessages::new())),
            ..Self::default()
        })
    }

    pub(crate) fn reset(&mut self) {
        self.diagnostic = None;
        self.fold_error = None;
        if let Some(messages) = &mut self.messages {
            messages.clear_queue();
            messages.sequence.set(0);
            messages.converted.get_mut().len = 0;
            messages.folded.get_mut().len = 0;
        }
    }
}

/// Registers thread-local destructors before serving connections. Rust may
/// allocate outside the global allocator when a thread first accesses them.
pub(crate) fn prepare_thread_carry() {
    CONNECTION_MESSAGES.with(|_| ());
    PENDING_DIAGNOSTIC.with(|_| ());
    DEFERRED_FOLD_ERROR.with(|_| ());
}

pub(crate) fn take_thread_carry() -> ThreadCarry {
    ThreadCarry {
        diagnostic: PENDING_DIAGNOSTIC.with(|slot| slot.borrow_mut().take()),
        fold_error: DEFERRED_FOLD_ERROR.with(|slot| slot.borrow_mut().take()),
        messages: CONNECTION_MESSAGES.with(|slot| slot.borrow_mut().take()),
    }
}

pub(crate) fn put_thread_carry(
    ThreadCarry {
        diagnostic,
        fold_error,
        messages,
    }: ThreadCarry,
) {
    PENDING_DIAGNOSTIC.with(|slot| *slot.borrow_mut() = diagnostic);
    DEFERRED_FOLD_ERROR.with(|slot| *slot.borrow_mut() = fold_error);
    CONNECTION_MESSAGES.with(|slot| {
        let mut slot = slot.borrow_mut();
        assert!(
            slot.is_none(),
            "this thread already holds a connection's messages"
        );
        *slot = messages;
    });
}

pub fn stash_diagnostic(detail: Option<DiagnosticText>, hint: Option<DiagnosticText>) {
    stash_full_diagnostic(Diagnostic::new(detail, hint, ErrorObjects::default()));
}

/// Replaces the pending diagnostic, including the objects it names.
pub fn stash_full_diagnostic(diagnostic: Diagnostic) {
    PENDING_DIAGNOSTIC.with(|d| *d.borrow_mut() = Some(diagnostic));
}

/// Stashes `detail` and `objects` for the next error.
pub fn stash_object_diagnostic(detail: Option<&str>, objects: ErrorObjects) {
    stash_full_diagnostic(Diagnostic::new(
        detail.map(DiagnosticText::copy),
        None,
        objects,
    ));
}

/// Returns `error` after stashing its `DETAIL` line.
pub fn with_detail(error: SqlError, detail: core::fmt::Arguments<'_>) -> SqlError {
    stash_diagnostic(Some(DiagnosticText::format(detail)), None);
    error
}

impl Diagnostic {
    pub fn new(
        detail: Option<DiagnosticText>,
        hint: Option<DiagnosticText>,
        objects: ErrorObjects,
    ) -> Self {
        let mut exhausted = None;
        let mut keep = |text: Option<DiagnosticText>| match text.map(DiagnosticText::into_result) {
            Some(Ok(text)) => Some(text),
            Some(Err(error)) => {
                exhausted.get_or_insert(error);
                None
            }
            None => None,
        };
        let detail = keep(detail);
        let hint = keep(hint);
        Self {
            detail,
            hint,
            objects,
            exhausted,
        }
    }

    /// The `54000` reported in place of an error or notice whose DETAIL or
    /// HINT did not fit the error text pool.
    pub(crate) fn exhaustion(&self) -> Option<SqlError> {
        self.exhausted
            .map(crate::sql::error_text::TextExhausted::error)
    }
}

pub fn take_diagnostic() -> Option<Diagnostic> {
    PENDING_DIAGNOSTIC.with(|d| d.borrow_mut().take())
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod control_identity_tests;

/// A PostgreSQL SQLSTATE that has already passed the protocol's five-byte
/// grammar. Keeping this separate from arbitrary text prevents a dynamic
/// diagnostic from reaching a wire response or handler unvalidated.
#[derive(Clone, Copy)]
pub struct SqlState([u8; 5], ErrorOrigin);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorOrigin {
    Sql,
    InputExpression,
    /// A cast's length coercion (see [`SqlError::type_modifier_coercion`]).
    TypeModifierCoercion,
    Control(InternalControl),
    /// An [`InternalControl::IoWait`] for cache space that checkpoint cleanup
    /// frees, rather than for an object read.
    CacheSpaceWait,
    /// An [`InternalControl::IoWait`] that stops a shared step before what
    /// only an exclusive step may do; the statement reruns exclusively.
    ExclusiveStepWait,
    /// An [`InternalControl::IoWait`] for a free commit queue slot, which a
    /// published commit's receipt returns.
    CommitSlotWait,
    /// An [`InternalControl::LockWait`] that parks a writing statement in a
    /// shared step before what only an exclusive step may do; it resumes
    /// where it stopped, exclusively, as after a row-lock wait.
    ExclusiveStepLockWait,
    /// A retained plan node's build did not fit `plan_build_bytes`; the
    /// statement can still run the general executor's way.
    PlanBuild,
    /// A routine needs the resumable executor, which this evaluation lacks;
    /// the general executor can run the statement.
    RoutineEngine,
}

impl PartialEq for SqlState {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0 && self.internal_control() == other.internal_control()
    }
}

impl Eq for SqlState {}

/// Engine handoffs carry provenance; an application can raise any valid code
/// with the same spelling without creating an engine pause or completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InternalControl {
    LockWait,
    IoWait,
    RoutineInvocation,
    QueryConsumerComplete,
}

impl InternalControl {
    pub(crate) const fn diagnostic_code(self) -> &'static str {
        match self {
            Self::LockWait => "PZ001",
            Self::IoWait => "PZ002",
            Self::RoutineInvocation => "PZ003",
            Self::QueryConsumerComplete => "PZ004",
        }
    }
}

impl From<&'static str> for SqlState {
    fn from(code: &'static str) -> Self {
        Self::parse(code).expect("engine SQLSTATE constants must be valid")
    }
}

impl From<InternalControl> for SqlState {
    fn from(control: InternalControl) -> Self {
        let mut state = Self::from(control.diagnostic_code());
        state.1 = ErrorOrigin::Control(control);
        state
    }
}

impl PartialEq<InternalControl> for SqlState {
    fn eq(&self, control: &InternalControl) -> bool {
        self.internal_control() == Some(*control)
    }
}

impl PartialEq<SqlState> for InternalControl {
    fn eq(&self, state: &SqlState) -> bool {
        state.internal_control() == Some(*self)
    }
}

impl SqlState {
    /// Constructs a code used by the engine itself. Constants are audited at
    /// the call site, while client-provided values must use [`Self::parse`].
    pub(crate) fn known(code: impl Into<Self>) -> Self {
        code.into()
    }

    /// Whether this internal I/O wait resumes on freed cache space.
    pub(crate) fn awaits_cache_space(self) -> bool {
        self.1 == ErrorOrigin::CacheSpaceWait
    }

    /// Whether this internal I/O wait resumes on a freed commit queue slot.
    pub(crate) fn awaits_commit_slot(self) -> bool {
        self.1 == ErrorOrigin::CommitSlotWait
    }

    /// Whether this internal I/O wait reruns its statement as an exclusive
    /// step.
    pub(crate) fn awaits_exclusive_step(self) -> bool {
        matches!(
            self.1,
            ErrorOrigin::ExclusiveStepWait | ErrorOrigin::ExclusiveStepLockWait
        )
    }

    pub(crate) fn internal_control(self) -> Option<InternalControl> {
        match self.1 {
            ErrorOrigin::Control(control) => Some(control),
            ErrorOrigin::CacheSpaceWait
            | ErrorOrigin::ExclusiveStepWait
            | ErrorOrigin::CommitSlotWait => Some(InternalControl::IoWait),
            ErrorOrigin::ExclusiveStepLockWait => Some(InternalControl::LockWait),
            ErrorOrigin::Sql
            | ErrorOrigin::InputExpression
            | ErrorOrigin::TypeModifierCoercion
            | ErrorOrigin::PlanBuild
            | ErrorOrigin::RoutineEngine => None,
        }
    }

    pub(crate) fn can_report_input_failure(self) -> bool {
        self.1 == ErrorOrigin::Sql
            && (self.category() == *b"22"
                || self == sqlstate::NOT_NULL_VIOLATION
                || self == sqlstate::CHECK_VIOLATION)
    }

    /// Parses the PostgreSQL SQLSTATE grammar: five upper-case ASCII letters
    /// or digits.
    pub fn parse(code: &str) -> Option<Self> {
        Self::is_valid(code).then(|| {
            Self(
                code.as_bytes()
                    .try_into()
                    .expect("validated SQLSTATE width"),
                ErrorOrigin::Sql,
            )
        })
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.0).expect("validated ASCII SQLSTATE")
    }

    pub(crate) const fn category(self) -> [u8; 2] {
        [self.0[0], self.0[1]]
    }

    pub fn starts_with(self, prefix: &str) -> bool {
        self.as_str().starts_with(prefix)
    }

    pub fn is_successful_completion(self) -> bool {
        self == sqlstate::SUCCESSFUL_COMPLETION
    }

    fn is_valid(code: &str) -> bool {
        code.len() == 5
            && code
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
    }
}

impl core::fmt::Debug for SqlState {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_tuple("SqlState")
            .field(&self.as_str())
            .field(&self.1)
            .finish()
    }
}

impl AsRef<str> for SqlState {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl core::fmt::Display for SqlState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<&str> for SqlState {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

#[derive(Debug)]
pub struct SqlError {
    /// Five-character SQLSTATE per PostgreSQL's errcodes table.
    pub sqlstate: SqlState,
    /// The whole message; see [`crate::sql::error_text`].
    pub message: crate::sql::error_text::ErrorText,
}

impl SqlError {
    /// An error whose message is `args`, formatted whole. A message too long
    /// for the error text pool raises the pool's `54000` error instead.
    pub fn formatted(sqlstate: SqlState, args: core::fmt::Arguments<'_>) -> Self {
        match crate::sql::error_text::ErrorText::format(args) {
            Ok(message) => Self { sqlstate, message },
            Err(exhausted) => exhausted.error(),
        }
    }

    /// An error whose message is `message`, copied whole.
    pub fn new(sqlstate: impl Into<SqlState>, message: &str) -> Self {
        match crate::sql::error_text::ErrorText::copy(message) {
            Ok(message) => Self {
                sqlstate: sqlstate.into(),
                message,
            },
            Err(exhausted) => exhausted.error(),
        }
    }

    /// An exception while evaluating a domain CHECK is a hard error, even if
    /// its code also describes bad input. A false CHECK remains reportable.
    pub(crate) fn input_expression_failure(mut self) -> Self {
        if self.sqlstate.internal_control().is_none() {
            self.sqlstate.1 = ErrorOrigin::InputExpression;
        }
        self
    }

    /// Marks a type modifier's failure raised by a cast's length coercion,
    /// which PostgreSQL evaluates as a function after the input and so
    /// reports without a position.
    pub(crate) fn type_modifier_coercion(mut self) -> Self {
        if self.sqlstate.1 == ErrorOrigin::Sql {
            self.sqlstate.1 = ErrorOrigin::TypeModifierCoercion;
        }
        self
    }

    /// Whether a cast's length coercion raised this error.
    pub(crate) fn is_type_modifier_coercion(&self) -> bool {
        self.sqlstate.1 == ErrorOrigin::TypeModifierCoercion
    }

    /// Marks a `54000` raised because a retained sort or hash table did not
    /// fit `plan_build_bytes`.
    pub(crate) fn plan_build_exhausted(mut self) -> Self {
        self.sqlstate.1 = ErrorOrigin::PlanBuild;
        self
    }

    /// Whether only a retained build's capacity stopped the statement, so
    /// the general executor can run it instead.
    pub(crate) fn is_plan_build_exhausted(&self) -> bool {
        self.sqlstate.1 == ErrorOrigin::PlanBuild
    }

    /// An internal I/O wait that resumes when checkpoint cleanup frees cache
    /// space. Every path treats it as [`InternalControl::IoWait`]; only the
    /// parked connection's wake condition differs.
    pub(crate) fn cache_space_wait(args: core::fmt::Arguments<'_>) -> Self {
        let mut error = Self::formatted(sqlstate::INTERNAL_IO_WAIT.into(), args);
        // A message the error text pool cannot hold stays its own `54000`.
        if error.sqlstate == sqlstate::INTERNAL_IO_WAIT {
            error.sqlstate.1 = ErrorOrigin::CacheSpaceWait;
        }
        error
    }

    /// An internal I/O wait that reruns the statement as an exclusive step.
    /// Every path treats it as [`InternalControl::IoWait`]; only the parked
    /// connection's wake condition differs.
    pub(crate) fn exclusive_step_wait() -> Self {
        let mut error = Self::formatted(
            sqlstate::INTERNAL_IO_WAIT.into(),
            format_args!("statement waits for an exclusive step"),
        );
        if error.sqlstate == sqlstate::INTERNAL_IO_WAIT {
            error.sqlstate.1 = ErrorOrigin::ExclusiveStepWait;
        }
        error
    }

    /// An internal lock wait that parks a writing statement and resumes it
    /// where it stopped in an exclusive step. Every path treats it as
    /// [`InternalControl::LockWait`]; only the wake condition differs.
    pub(crate) fn exclusive_step_lock_wait() -> Self {
        let mut error = Self::formatted(
            sqlstate::INTERNAL_LOCK_WAIT.into(),
            format_args!("statement waits for an exclusive step"),
        );
        if error.sqlstate == sqlstate::INTERNAL_LOCK_WAIT {
            error.sqlstate.1 = ErrorOrigin::ExclusiveStepLockWait;
        }
        error
    }

    /// An internal I/O wait for a free commit queue slot. Every path treats
    /// it as [`InternalControl::IoWait`]; only the wake condition differs.
    pub(crate) fn commit_slot_wait() -> Self {
        let mut error = Self::formatted(
            sqlstate::INTERNAL_IO_WAIT.into(),
            format_args!("commit waits for a commit queue slot"),
        );
        if error.sqlstate == sqlstate::INTERNAL_IO_WAIT {
            error.sqlstate.1 = ErrorOrigin::CommitSlotWait;
        }
        error
    }

    /// Marks a `0A000` raised because a routine needs the resumable
    /// executor, which the evaluation that called it lacks.
    pub(crate) fn routine_engine_required(mut self) -> Self {
        self.sqlstate.1 = ErrorOrigin::RoutineEngine;
        self
    }

    /// Whether only the missing resumable executor stopped a routine call.
    pub(crate) fn requires_routine_engine(&self) -> bool {
        self.sqlstate.1 == ErrorOrigin::RoutineEngine
    }
}

#[macro_export]
macro_rules! sql_err {
    ($state:expr, $($arg:tt)*) => {
        $crate::sql::eval::SqlError::formatted(
            $crate::sql::eval::SqlState::known($state),
            format_args!($($arg)*),
        )
    };
}

/// NOTICE and WARNING messages a builtin raised while evaluating. Evaluation
/// has no client connection, so they wait here and the session's responder
/// sends them, in order, before its next protocol message. A statement that
/// raises more than this many before sending anything fails with SQLSTATE
/// 54000 instead of dropping one.
pub const MAX_PENDING_EVAL_MESSAGES: usize = 64;
pub const MAX_EVAL_MESSAGE_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvalMessageLevel {
    Notice,
    Warning,
}

/// The bytes the error context and internal queries of queued evaluation
/// messages share. A message whose context does not fit raises SQLSTATE
/// 54000 instead.
pub const MAX_EVAL_MESSAGE_CONTEXT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy)]
pub struct EvalMessage {
    pub level: EvalMessageLevel,
    pub sqlstate: SqlState,
    pub message: StackStr<MAX_EVAL_MESSAGE_BYTES>,
    pub detail: Option<&'static str>,
    /// The one-based character position in the client's statement of the
    /// literal whose input function raised the message.
    pub position: Option<usize>,
    /// The error context (`CONTEXT` lines) of the frames active when the
    /// message was raised.
    context: TextRange,
    /// The query a routine runs whose literal raised the message, with the
    /// one-based position of the literal in it (`QUERY:` and its caret).
    internal: Option<(TextRange, usize)>,
    /// The order the connection queued the message in.
    sequence: u64,
}

/// A range of the queued messages' context text.
#[derive(Clone, Copy)]
struct TextRange {
    start: usize,
    end: usize,
}

/// The context and internal query an evaluation message reports.
pub struct EvalMessageContext<'t> {
    pub context: &'t str,
    pub internal: Option<(&'t str, usize)>,
}

/// Runs `report` with the context and internal query `message` recorded
/// when it was raised.
pub fn with_eval_message_context<R>(
    message: &EvalMessage,
    report: impl FnOnce(EvalMessageContext<'_>) -> R,
) -> R {
    with_eval_messages(|messages| {
        let text = messages.context.borrow();
        let slice = |range: TextRange| text.as_str().get(range.start..range.end).unwrap_or("");
        report(EvalMessageContext {
            context: slice(message.context),
            internal: message
                .internal
                .map(|(query, position)| (slice(query), position)),
        })
    })
}

struct PendingEvalMessages {
    messages: [Option<EvalMessage>; MAX_PENDING_EVAL_MESSAGES],
    head: usize,
    len: usize,
}

struct EvalMessages {
    pending: core::cell::RefCell<PendingEvalMessages>,
    /// Context and internal query text, kept until the queue empties.
    context: core::cell::RefCell<StackStr<MAX_EVAL_MESSAGE_CONTEXT_BYTES>>,
    sequence: core::cell::Cell<u64>,
    converted: core::cell::RefCell<ConvertedLiterals>,
    folded: core::cell::RefCell<FoldedNoticeSources>,
}

impl EvalMessages {
    const fn new() -> Self {
        Self {
            pending: core::cell::RefCell::new(PendingEvalMessages {
                messages: [None; MAX_PENDING_EVAL_MESSAGES],
                head: 0,
                len: 0,
            }),
            context: core::cell::RefCell::new(StackStr::new()),
            sequence: core::cell::Cell::new(0),
            converted: core::cell::RefCell::new(ConvertedLiterals {
                literals: [(0, 0, 0); MAX_CONVERTED_LITERALS],
                len: 0,
            }),
            folded: core::cell::RefCell::new(FoldedNoticeSources {
                nodes: [0; MAX_FOLDED_NOTICE_SOURCES],
                len: 0,
            }),
        }
    }

    fn clear_queue(&self) {
        let mut pending = self.pending.borrow_mut();
        pending.messages = [None; MAX_PENDING_EVAL_MESSAGES];
        pending.head = 0;
        pending.len = 0;
        self.context.borrow_mut().clear();
    }
}

pub(crate) const fn message_budget_bytes() -> usize {
    core::mem::size_of::<EvalMessages>()
}

std::thread_local! {
    static CONNECTION_MESSAGES: core::cell::RefCell<Option<Box<EvalMessages>>> =
        const { core::cell::RefCell::new(None) };
    // Embedded evaluation runs inline without a reactor connection.
    static STANDALONE_MESSAGES: EvalMessages = const { EvalMessages::new() };
    static INPUT_SUBJECT: core::cell::Cell<Option<(*const u8, usize)>> =
        const { core::cell::Cell::new(None) };
}

fn with_eval_messages<T>(run: impl FnOnce(&EvalMessages) -> T) -> T {
    CONNECTION_MESSAGES.with(|slot| match slot.borrow().as_deref() {
        Some(messages) => run(messages),
        None => STANDALONE_MESSAGES.with(run),
    })
}

/// Runs `convert`, the input function of the statement's literal `subject`,
/// so the notices and warnings it raises point at the literal, as
/// PostgreSQL's parser position callback positions them.
///
/// PostgreSQL converts a literal once, when it analyses the statement, and
/// runs the constant it made. Here analysis converts it first and evaluation
/// may convert it again, per row: only the first conversion of `subject` in
/// the statement keeps its messages.
pub(crate) fn with_input_subject<T>(
    subject: &str,
    convert: impl FnOnce() -> Result<T, SqlError>,
) -> Result<T, SqlError> {
    struct Restore(Option<(*const u8, usize)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            INPUT_SUBJECT.with(|subject| subject.set(self.0));
        }
    }
    let messages = eval_message_mark();
    let first = with_eval_messages(|messages| messages.sequence.get());
    let value = {
        let _restore = Restore(
            INPUT_SUBJECT.with(|active| active.replace(Some((subject.as_ptr(), subject.len())))),
        );
        convert()?
    };
    if eval_message_mark() == messages {
        return Ok(value);
    }
    // A stored definition's literals were converted when it was defined:
    // PostgreSQL stores the constants, so reading it raises no notice.
    if in_stored_definition(subject)
        && crate::sql::error_position::notice_position(subject).is_none()
    {
        truncate_eval_messages(messages);
        return Ok(value);
    }
    let key = (subject.as_ptr().addr(), subject.len());
    let converted_before = with_eval_messages(|messages| {
        let converted = messages.converted.borrow();
        converted.literals[..converted.len]
            .iter()
            .any(|&(address, length, _)| (address, length) == key)
    });
    if converted_before {
        truncate_eval_messages(messages);
        return Ok(value);
    }
    with_eval_messages(|messages| {
        let mut converted = messages.converted.borrow_mut();
        let len = converted.len;
        if len == MAX_CONVERTED_LITERALS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "more than {} literals raised notices while converting in one statement",
                MAX_CONVERTED_LITERALS
            ));
        }
        converted.literals[len] = (key.0, key.1, first);
        converted.len = len + 1;
        Ok(value)
    })
}

/// The most literals whose conversion raised messages one statement tracks;
/// a statement with more fails with SQLSTATE 54000.
pub const MAX_CONVERTED_LITERALS: usize = 256;

struct ConvertedLiterals {
    /// Each literal's address and length, with the sequence number of the
    /// first message its conversion raised, in conversion order.
    literals: [(usize, usize, u64); MAX_CONVERTED_LITERALS],
    len: usize,
}

/// The most stored definitions holding quoted literals (view queries,
/// defaults, rules, policies) a statement holds parsed at once; one holding
/// more fails with SQLSTATE 54000.
pub const MAX_STORED_DEFINITIONS: usize = 1024;

struct StoredDefinitions {
    texts: [(usize, usize); MAX_STORED_DEFINITIONS],
    len: usize,
}

std::thread_local! {
    /// The texts of the stored definitions this statement parsed, as
    /// addresses and lengths, in the order its arena holds them.
    static STORED_DEFINITIONS: core::cell::RefCell<StoredDefinitions> =
        const {
            core::cell::RefCell::new(StoredDefinitions {
                texts: [(0, 0); MAX_STORED_DEFINITIONS],
                len: 0,
            })
        };
}

/// Notes that `text`, a stored definition the statement just copied into
/// its arena to parse, holds literals converted when the definition was
/// made.
pub(crate) fn note_stored_definition(text: &str) -> Result<(), SqlError> {
    // Only a quoted literal is converted with a notice.
    if !text.contains(['\'', '$']) {
        return Ok(());
    }
    let key = (text.as_ptr().addr(), text.len());
    STORED_DEFINITIONS.with(|stored| {
        let mut stored = stored.borrow_mut();
        // The arena allocates upward, so a text noted at or above this new
        // one was released with the arena space it occupied.
        let mut len = stored.len;
        while len > 0 && stored.texts[len - 1].0 >= key.0 {
            len -= 1;
        }
        if len == MAX_STORED_DEFINITIONS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "more than {} stored definitions with literals held by one statement",
                MAX_STORED_DEFINITIONS
            ));
        }
        stored.texts[len] = key;
        stored.len = len + 1;
        Ok(())
    })
}

fn in_stored_definition(subject: &str) -> bool {
    let (start, end) = (
        subject.as_ptr().addr(),
        subject.as_ptr().addr() + subject.len(),
    );
    STORED_DEFINITIONS.with(|stored| {
        let stored = stored.borrow();
        stored.texts[..stored.len]
            .iter()
            .any(|&(address, length)| start >= address && end <= address + length)
    })
}

/// Starts a top-level statement: it has read no stored definition.
pub fn clear_stored_definitions() {
    STORED_DEFINITIONS.with(|stored| stored.borrow_mut().len = 0);
}

/// The number of tracked converted literals, for an attempt that restarts
/// and raises its notices again.
pub fn converted_literal_mark() -> usize {
    with_eval_messages(|messages| messages.converted.borrow().len)
}

/// Forgets literals tracked after `mark`, whose notices the attempt withdrew.
pub fn truncate_converted_literals(mark: usize) {
    with_eval_messages(|messages| {
        let mut converted = messages.converted.borrow_mut();
        converted.len = converted.len.min(mark);
    });
}

/// Forgets literals whose messages, from sequence number `first` on, were
/// withdrawn unsent.
fn withdraw_converted_literals(converted: &mut ConvertedLiterals, first: u64) {
    let mut kept = 0;
    for index in 0..converted.len {
        let entry = converted.literals[index];
        if entry.2 < first {
            converted.literals[kept] = entry;
            kept += 1;
        }
    }
    converted.len = kept;
}

fn input_subject_position() -> Option<crate::sql::error_position::NoticePosition> {
    let (start, length) = INPUT_SUBJECT.with(core::cell::Cell::get)?;
    // SAFETY: `with_input_subject` borrows the subject until it restores
    // the previous one, and this runs within that call.
    let subject =
        unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(start, length)) };
    crate::sql::error_position::notice_position(subject)
}

/// Queues a client message raised by builtin evaluation.
pub fn raise_eval_message(
    level: EvalMessageLevel,
    sqlstate: &'static str,
    message: core::fmt::Arguments<'_>,
) -> Result<(), SqlError> {
    queue_eval_message(level, sqlstate, message, None)
}

/// [`raise_eval_message`] with a fixed DETAIL line.
pub fn raise_eval_message_with_detail(
    level: EvalMessageLevel,
    sqlstate: &'static str,
    message: core::fmt::Arguments<'_>,
    detail: &'static str,
) -> Result<(), SqlError> {
    queue_eval_message(level, sqlstate, message, Some(detail))
}

fn queue_eval_message(
    level: EvalMessageLevel,
    sqlstate: &'static str,
    message: core::fmt::Arguments<'_>,
    detail: Option<&'static str>,
) -> Result<(), SqlError> {
    let mut text = StackStr::<MAX_EVAL_MESSAGE_BYTES>::new();
    let _ = core::fmt::Write::write_fmt(&mut text, message);
    if text.is_truncated() {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "message exceeds {} bytes",
            MAX_EVAL_MESSAGE_BYTES
        ));
    }
    with_eval_messages(|messages| {
        let mut pending = messages.pending.borrow_mut();
        if pending.len == MAX_PENDING_EVAL_MESSAGES {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "more than {} notices and warnings raised before the next output message",
                MAX_PENDING_EVAL_MESSAGES
            ));
        }
        // A literal in a routine's query positions the message in that
        // query, as PostgreSQL's SPI callback turns the cursor into an
        // internal query.
        let (position, internal_position) = match input_subject_position() {
            Some(crate::sql::error_position::NoticePosition::Client(at)) => (Some(at), None),
            Some(crate::sql::error_position::NoticePosition::Internal(at)) => (None, Some(at)),
            None => (None, None),
        };
        let (context, internal) =
            record_message_context(&mut messages.context.borrow_mut(), internal_position)?;
        let at = (pending.head + pending.len) % MAX_PENDING_EVAL_MESSAGES;
        let sequence = messages.sequence.replace(messages.sequence.get() + 1);
        pending.messages[at] = Some(EvalMessage {
            level,
            sqlstate: SqlState::from(sqlstate),
            message: text,
            detail,
            position,
            context,
            internal,
            sequence,
        });
        pending.len += 1;
        Ok(())
    })
}

/// Appends the active frames' context, and the internal query that claims
/// `internal_position`, to the queued messages' context text.
fn record_message_context(
    text: &mut StackStr<MAX_EVAL_MESSAGE_CONTEXT_BYTES>,
    internal_position: Option<usize>,
) -> Result<(TextRange, Option<(TextRange, usize)>), SqlError> {
    let start = text.len();
    let written = crate::sql::error_context::write_live(text, internal_position);
    let context = TextRange {
        start,
        end: text.len(),
    };
    let mut internal = None;
    if let Ok(Some((query, at))) = written {
        let query_start = text.len();
        let _ = core::fmt::Write::write_str(text, query);
        internal = Some((
            TextRange {
                start: query_start,
                end: text.len(),
            },
            at,
        ));
    }
    if written.is_err() || text.is_truncated() {
        text.truncate(start);
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "notices and warnings raised before the next output message exceed {} bytes of context",
            MAX_EVAL_MESSAGE_CONTEXT_BYTES
        ));
    }
    Ok((context, internal))
}

/// The oldest queued evaluation message, left queued until
/// [`pop_eval_message`] confirms it was sent.
pub fn peek_eval_message() -> Option<EvalMessage> {
    with_eval_messages(|messages| {
        let pending = messages.pending.borrow();
        if pending.len == 0 {
            None
        } else {
            pending.messages[pending.head]
        }
    })
}

pub fn pop_eval_message() {
    with_eval_messages(|messages| {
        let mut pending = messages.pending.borrow_mut();
        if pending.len > 0 {
            let head = pending.head;
            pending.messages[head] = None;
            pending.head = (head + 1) % MAX_PENDING_EVAL_MESSAGES;
            pending.len -= 1;
            if pending.len == 0 {
                messages.context.borrow_mut().clear();
            }
        }
    });
}

/// The number of queued evaluation messages, for [`truncate_eval_messages`].
pub fn eval_message_mark() -> usize {
    with_eval_messages(|messages| messages.pending.borrow().len)
}

/// Drops the messages queued after `mark`, from an evaluation whose result
/// is discarded and recomputed.
pub fn truncate_eval_messages(mark: usize) {
    with_eval_messages(|messages| {
        let mut pending = messages.pending.borrow_mut();
        let mut first_dropped = None;
        while pending.len > mark {
            pending.len -= 1;
            let at = (pending.head + pending.len) % MAX_PENDING_EVAL_MESSAGES;
            first_dropped = pending.messages[at].take();
        }
        if let Some(message) = first_dropped {
            messages
                .context
                .borrow_mut()
                .truncate(message.context.start);
            withdraw_converted_literals(&mut messages.converted.borrow_mut(), message.sequence);
        }
    });
}

std::thread_local! {
    /// Whether planning-input discovery defers its folding errors to the
    /// statement's folding (see [`defer_fold_errors`]).
    static DEFER_FOLD_ERRORS: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    /// The first folding error discovery deferred.
    static DEFERRED_FOLD_ERROR: core::cell::RefCell<Option<SqlError>> =
        const { core::cell::RefCell::new(None) };
}

/// Runs planning-input discovery of a statement whose execution folds its
/// constants (`SELECT`, `INSERT`, `UPDATE`, `DELETE`). Discovery classifies
/// constants before the statement folds them, in its own order; a constant
/// whose evaluation fails there with a data exception is the statement's
/// error where PostgreSQL's planner folds it, after the warnings of the
/// constants folded before it.
/// The folding raises it (see [`finish_folding`]).
pub fn defer_fold_errors<R>(run: impl FnOnce() -> R) -> R {
    let previous = DEFER_FOLD_ERRORS.with(|defer| defer.replace(true));
    let result = run();
    DEFER_FOLD_ERRORS.with(|defer| defer.set(previous));
    result
}

/// Defers `error`, raised while discovery classified a constant of the
/// statement itself, when discovery defers folding errors: the data
/// exceptions constant folding raises (`1/0`, overflow, bad arguments).
pub fn defer_fold_error(error: SqlError) -> Result<(), SqlError> {
    let deferrable = DEFER_FOLD_ERRORS.with(core::cell::Cell::get)
        && error.sqlstate.internal_control().is_none()
        && error.sqlstate.as_str().starts_with("22");
    if !deferrable {
        return Err(error);
    }
    DEFERRED_FOLD_ERROR.with(|deferred| {
        let mut deferred = deferred.borrow_mut();
        if deferred.is_none() {
            *deferred = Some(error);
        }
    });
    Ok(())
}

/// Ends the statement's folding: a folding error stands, and a deferred one
/// the folding did not reach is reported now, before any row is read.
pub fn finish_folding<T>(folded: Result<T, SqlError>) -> Result<T, SqlError> {
    let deferred = DEFERRED_FOLD_ERROR.with(|deferred| deferred.borrow_mut().take());
    match (folded, deferred) {
        (Ok(_), Some(error)) => Err(error),
        (folded, _) => folded,
    }
}

/// Starts a top-level statement: no folding error is deferred.
pub fn clear_deferred_fold_error() {
    DEFERRED_FOLD_ERROR.with(|deferred| *deferred.borrow_mut() = None);
}

/// A deferred folding error no folding reported, which the statement
/// reports once it ends.
pub fn take_deferred_fold_error() -> Option<SqlError> {
    DEFERRED_FOLD_ERROR.with(|deferred| deferred.borrow_mut().take())
}

/// Discards queued messages before a fresh statement attempt.
pub fn clear_eval_messages() {
    with_eval_messages(EvalMessages::clear_queue);
}

/// The most constant expressions whose folding raised notices one statement
/// tracks; a statement that folds more fails with SQLSTATE 54000.
pub const MAX_FOLDED_NOTICE_SOURCES: usize = 256;

struct FoldedNoticeSources {
    /// Parsed expression addresses used to keep only the first folding's
    /// notices when an execution path plans the same query level again.
    nodes: [usize; MAX_FOLDED_NOTICE_SOURCES],
    len: usize,
}

/// The number of tracked folded expressions, for an attempt that restarts
/// and raises its notices again.
pub fn folded_notice_mark() -> usize {
    with_eval_messages(|messages| messages.folded.borrow().len)
}

/// Forgets folded expressions tracked after `mark`, whose notices
/// [`truncate_eval_messages`] withdrew.
pub fn truncate_folded_notices(mark: usize) {
    with_eval_messages(|messages| {
        let mut sources = messages.folded.borrow_mut();
        sources.len = sources.len.min(mark);
    });
}

/// Starts a top-level statement: no expression has been folded yet.
pub fn clear_folded_notices() {
    truncate_folded_notices(0);
}

/// Starts the analysis of a statement outside execution (the extended
/// protocol's Parse): no literal has been converted and no stored definition
/// read. Their addresses repeat across messages.
pub fn begin_statement_analysis() {
    clear_folded_notices();
    truncate_converted_literals(0);
    clear_stored_definitions();
}

/// Runs the folding `evaluate` of `source`, keeping the notices it raises
/// only the first time this statement folds `source`.
fn fold_once<T>(
    source: &Expr<'_>,
    evaluate: impl FnOnce() -> Result<T, SqlError>,
) -> Result<T, SqlError> {
    let node = core::ptr::from_ref(source).addr();
    let messages = eval_message_mark();
    let value = evaluate()?;
    if eval_message_mark() == messages {
        return Ok(value);
    }
    with_eval_messages(|state| {
        let mut sources = state.folded.borrow_mut();
        let len = sources.len;
        if sources.nodes[..len].contains(&node) {
            truncate_eval_messages(messages);
            return Ok(value);
        }
        if len == MAX_FOLDED_NOTICE_SOURCES {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "more than {} constant expressions raised notices while folding one statement",
                MAX_FOLDED_NOTICE_SOURCES
            ));
        }
        sources.nodes[len] = node;
        sources.len = len + 1;
        Ok(value)
    })
}

pub mod sqlstate {
    pub const SYNTAX_ERROR: &str = "42601";
    pub const INVALID_NAME: &str = "42602";
    pub const UNDEFINED_COLUMN: &str = "42703";
    pub const UNDEFINED_TABLE: &str = "42P01";
    pub const UNDEFINED_PARAMETER: &str = "42P02";
    pub const DUPLICATE_TABLE: &str = "42P07";
    pub const DUPLICATE_SCHEMA: &str = "42P06";
    pub const INSUFFICIENT_PRIVILEGE: &str = "42501";
    pub const WITH_CHECK_OPTION_VIOLATION: &str = "44000";
    pub const INVALID_GRANT_OPERATION: &str = "0LP01";
    pub const OBJECT_IN_USE: &str = "55006";
    pub const WARNING_PRIVILEGE_NOT_GRANTED: &str = "01007";
    pub const RESERVED_NAME: &str = "42939";
    pub const INVALID_AUTHORIZATION_SPECIFICATION: &str = "28000";
    pub const INVALID_SCHEMA_DEFINITION: &str = "42P15";
    pub const DUPLICATE_CURSOR: &str = "42P03";
    pub const INVALID_CURSOR_DEFINITION: &str = "42P11";
    pub const DUPLICATE_FUNCTION: &str = "42723";
    pub const UNDEFINED_CURSOR: &str = "34000";
    pub const INVALID_CURSOR_STATE: &str = "24000";
    pub const OBJECT_NOT_IN_PREREQUISITE_STATE: &str = "55000";
    pub const UNSAFE_NEW_ENUM_VALUE_USAGE: &str = "55P04";
    pub const AMBIGUOUS_ALIAS: &str = "42P09";
    pub const INVALID_SCHEMA_NAME: &str = "3F000";
    pub const INVALID_CATALOG_NAME: &str = "3D000";
    pub const DUPLICATE_DATABASE: &str = "42P04";
    pub const DEPENDENT_OBJECTS_STILL_EXIST: &str = "2BP01";
    pub const UNDEFINED_OBJECT: &str = "42704";
    pub const DATATYPE_MISMATCH: &str = "42804";
    pub const CANNOT_COERCE: &str = "42846";
    pub const DIVISION_BY_ZERO: &str = "22012";
    pub const CASE_NOT_FOUND: &str = "20000";
    pub const NUMERIC_OUT_OF_RANGE: &str = "22003";
    pub const INVALID_TEXT_REPRESENTATION: &str = "22P02";
    pub const INVALID_XML_DOCUMENT: &str = "2200M";
    pub const INVALID_XML_CONTENT: &str = "2200N";
    pub const INVALID_BINARY_REPRESENTATION: &str = "22P03";
    pub const NOT_NULL_VIOLATION: &str = "23502";
    pub const FEATURE_NOT_SUPPORTED: &str = "0A000";
    pub const PROGRAM_LIMIT_EXCEEDED: &str = "54000";
    pub const SEQUENCE_GENERATOR_LIMIT_EXCEEDED: &str = "2200H";
    pub const PROTOCOL_VIOLATION: &str = "08P01";
    pub const TRANSACTION_RESOLUTION_UNKNOWN: &str = "08007";
    pub const CONNECTION_FAILURE: &str = "08006";
    pub const SQLCLIENT_UNABLE_TO_ESTABLISH_SQLCONNECTION: &str = "08001";
    pub const TOO_MANY_CONNECTIONS: &str = "53300";
    pub const INVALID_PARAMETER_VALUE: &str = "22023";
    pub const UNDEFINED_FUNCTION: &str = "42883";
    pub const DATA_EXCEPTION: &str = "22000";
    pub const STRING_DATA_RIGHT_TRUNCATION: &str = "22001";
    pub const NULL_VALUE_NOT_ALLOWED: &str = "22004";
    pub const ERROR_IN_ASSIGNMENT: &str = "22005";
    pub const ZERO_LENGTH_CHARACTER_STRING: &str = "2200F";
    pub const INVALID_DATETIME_FORMAT: &str = "22007";
    pub const DATETIME_FIELD_OVERFLOW: &str = "22008";
    pub const INVALID_TIME_ZONE_DISPLACEMENT_VALUE: &str = "22009";
    pub const SUBSTRING_ERROR: &str = "22011";
    pub const INTERVAL_FIELD_OVERFLOW: &str = "22015";
    pub const INVALID_REGULAR_EXPRESSION: &str = "2201B";
    pub const INVALID_ARGUMENT_FOR_LOG: &str = "2201E";
    pub const INVALID_ARGUMENT_FOR_POWER_FUNCTION: &str = "2201F";
    pub const INVALID_ARGUMENT_FOR_WIDTH_BUCKET: &str = "2201G";
    pub const DUPLICATE_JSON_OBJECT_KEY_VALUE: &str = "22030";
    pub const INVALID_ARGUMENT_FOR_SQL_JSON_DATETIME_FUNCTION: &str = "22031";
    pub const INVALID_SQL_JSON_SUBSCRIPT: &str = "22033";
    pub const NON_NUMERIC_SQL_JSON_ITEM: &str = "22036";
    pub const SQL_JSON_ARRAY_NOT_FOUND: &str = "22039";
    pub const SQL_JSON_MEMBER_NOT_FOUND: &str = "2203A";
    pub const SQL_JSON_OBJECT_NOT_FOUND: &str = "2203C";
    pub const INVALID_ROW_COUNT_IN_RESULT_OFFSET: &str = "2201X";
    pub const CHARACTER_NOT_IN_REPERTOIRE: &str = "22021";
    pub const UNTRANSLATABLE_CHARACTER: &str = "22P05";
    pub const BAD_COPY_FILE_FORMAT: &str = "22P04";
    pub const INVALID_ESCAPE_SEQUENCE: &str = "22025";
    pub const STRING_DATA_LENGTH_MISMATCH: &str = "22026";
    pub const ARRAY_SUBSCRIPT_ERROR: &str = "2202E";
    pub const INVALID_TABLESAMPLE_REPEAT: &str = "2202G";
    pub const INVALID_TABLESAMPLE_ARGUMENT: &str = "2202H";
    pub const IN_FAILED_SQL_TRANSACTION: &str = "25P02";
    pub const INVALID_TRANSACTION_TERMINATION: &str = "2D000";
    pub const INVALID_SQL_STATEMENT_NAME: &str = "26000";
    pub const DUPLICATE_COLUMN: &str = "42701";
    pub const DUPLICATE_ALIAS: &str = "42712";
    pub const DUPLICATE_OBJECT: &str = "42710";
    pub const GROUPING_ERROR: &str = "42803";
    pub const WRONG_OBJECT_TYPE: &str = "42809";
    pub const INVALID_COLUMN_REFERENCE: &str = "42P10";
    pub const COLLATION_MISMATCH: &str = "42P21";
    pub const INDETERMINATE_DATATYPE: &str = "42P18";
    pub const AMBIGUOUS_PARAMETER: &str = "42P08";
    pub const INDETERMINATE_COLLATION: &str = "42P22";
    pub const INVALID_FUNCTION_DEFINITION: &str = "42P13";
    pub const FUNCTION_EXECUTED_NO_RETURN_STATEMENT: &str = "2F005";
    pub const WINDOWING_ERROR: &str = "42P20";
    pub const OUT_OF_MEMORY: &str = "53200";
    pub const STATEMENT_TOO_COMPLEX: &str = "54001";
    pub const TOO_MANY_COLUMNS: &str = "54011";
    pub const TOO_MANY_ARGUMENTS: &str = "54023";
    pub const QUERY_CANCELED: &str = "57014";
    pub const ADMIN_SHUTDOWN: &str = "57P01";
    pub const IO_ERROR: &str = "58030";
    pub const CONFIG_FILE_ERROR: &str = "F0000";
    pub const INTERNAL_ERROR: &str = "XX000";
    pub const ACTIVE_SQL_TRANSACTION: &str = "25001";
    pub const READ_ONLY_SQL_TRANSACTION: &str = "25006";
    pub const AMBIGUOUS_COLUMN: &str = "42702";
    pub const AMBIGUOUS_FUNCTION: &str = "42725";
    pub const CANT_CHANGE_RUNTIME_PARAM: &str = "55P02";
    pub const CARDINALITY_VIOLATION: &str = "21000";
    pub const TRIGGERED_DATA_CHANGE_VIOLATION: &str = "27000";
    pub const TRIGGER_PROTOCOL_VIOLATED: &str = "39P01";
    pub const CHECK_VIOLATION: &str = "23514";
    pub const EXCLUSION_VIOLATION: &str = "23P01";
    pub const DUPLICATE_PREPARED_STATEMENT: &str = "42P05";
    pub const FOREIGN_KEY_VIOLATION: &str = "23503";
    pub const RESTRICT_VIOLATION: &str = "23001";
    pub const INVALID_FOREIGN_KEY: &str = "42830";
    pub const INVALID_PRECEDING_OR_FOLLOWING_SIZE: &str = "22013";
    pub const INVALID_RECURSION: &str = "42P19";
    pub const INVALID_ROW_COUNT_IN_LIMIT_CLAUSE: &str = "2201W";
    pub const INVALID_SAVEPOINT_SPECIFICATION: &str = "3B001";
    pub const INVALID_TABLE_DEFINITION: &str = "42P16";
    pub const INVALID_OBJECT_DEFINITION: &str = "42P17";
    pub const FDW_ERROR: &str = "HV000";
    pub const FDW_INVALID_ATTRIBUTE_VALUE: &str = "HV024";
    pub const FDW_INVALID_OPTION_NAME: &str = "HV00D";
    pub const GENERATED_ALWAYS: &str = "428C9";
    pub const INVALID_USE_OF_ESCAPE_CHARACTER: &str = "2200C";
    pub const LOCK_NOT_AVAILABLE: &str = "55P03";
    pub const DEADLOCK_DETECTED: &str = "40P01";
    /// Private control-flow sentinel. The wire layer must park the connection
    /// and must never serialize this as an ErrorResponse.
    pub(crate) const INTERNAL_LOCK_WAIT: super::InternalControl = super::InternalControl::LockWait;
    /// A non-blocking block fetch is in progress; the statement must park and
    /// retry when the reactor completes the fetch.
    pub(crate) const INTERNAL_IO_WAIT: super::InternalControl = super::InternalControl::IoWait;
    /// Evaluation yielded a scalar routine which must run after the caller
    /// releases its immutable storage borrow.
    pub(crate) const INTERNAL_ROUTINE_INVOCATION: super::InternalControl =
        super::InternalControl::RoutineInvocation;
    pub(crate) const INTERNAL_QUERY_CONSUMER_COMPLETE: super::InternalControl =
        super::InternalControl::QueryConsumerComplete;
    pub const NAME_TOO_LONG: &str = "42622";
    pub const NO_ACTIVE_SQL_TRANSACTION: &str = "25P01";
    pub const SERIALIZATION_FAILURE: &str = "40001";
    pub const SUCCESSFUL_COMPLETION: &str = "00000";
    pub const WARNING: &str = "01000";
    pub const WARNING_PRIVILEGE_NOT_REVOKED: &str = "01006";
    pub const UNIQUE_VIOLATION: &str = "23505";
    pub const RAISE_EXCEPTION: &str = "P0001";
    pub const NO_DATA_FOUND: &str = "P0002";
    pub const TOO_MANY_ROWS: &str = "P0003";
    pub const ASSERT_FAILURE: &str = "P0004";
    pub const STACKED_DIAGNOSTICS_ACCESSED_WITHOUT_ACTIVE_HANDLER: &str = "0Z002";
}

/// Resolves column references during evaluation. Statements without a FROM
/// clause use [`NoColumns`].
/// Whether two column references resolve to the same scope column — the
/// semantic equality PostgreSQL uses for grouping keys, where `a` and `t.a`
/// are one key. False whenever either side is not a column or the lookup
/// cannot resolve identities.
fn same_resolved_column<'a>(row: &impl ColumnLookup<'a>, a: &Expr, b: &Expr) -> bool {
    let (
        Expr::Column {
            qualifier: qa,
            name: na,
        },
        Expr::Column {
            qualifier: qb,
            name: nb,
        },
    ) = (a, b)
    else {
        return false;
    };
    match (row.column_identity(*qa, na), row.column_identity(*qb, nb)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// An enclosing row read by a query whose own values live shorter than the
/// row's, such as a routine's variables read by a statement's derived source.
/// Whole-row expansion allocates in the row's own arena, which a shorter
/// query cannot supply, so it fails loudly as in any other row without it.
pub(crate) struct EnclosingRow<'s, 'a>(pub(crate) &'s dyn ColumnLookup<'a>);

impl<'b, 'a: 'b> ColumnLookup<'b> for EnclosingRow<'_, 'a> {
    fn resolve_column_type_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        self.0.resolve_column_type_unsuggested(qualifier, name)
    }

    fn lookup_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<Datum<'b>, SqlError> {
        self.0.lookup_unsuggested(qualifier, name)
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'b>, SqlError> {
        self.0.lookup(qualifier, name)
    }

    fn procedural_variable(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::sql::guc::VariableConflict> {
        self.0.procedural_variable(qualifier, name)
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        self.0.column_type_mod(qualifier, name)
    }

    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        self.0.resolve_column_type(qualifier, name)
    }

    fn is_empty_scope(&self) -> bool {
        self.0.is_empty_scope()
    }

    fn recursive_state(&self, qualifier: &str, index: usize) -> Result<Datum<'b>, SqlError> {
        self.0.recursive_state(qualifier, index)
    }

    fn column_identity(&self, qualifier: Option<&str>, name: &str) -> Option<(u32, u32)> {
        self.0.column_identity(qualifier, name)
    }

    fn whole_row_field_metadata(
        &self,
        table: &str,
        index: usize,
        catalog: Option<&dyn CatalogAccess>,
    ) -> Option<(StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        self.0.whole_row_field_metadata(table, index, catalog)
    }

    fn whole_row_present(&self, table: &str) -> Result<bool, SqlError> {
        self.0.whole_row_present(table)
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        self.0.col_type(qualifier, name)
    }

    fn column_type_oid(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        self.0.column_type_oid(qualifier, name)
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> crate::sql::ast::Collation {
        self.0.collation(qualifier, name)
    }

    fn column_user_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::storage::UserTypeName> {
        self.0.column_user_type(qualifier, name)
    }

    fn whole_row_is_scalar(&self, table: &str) -> bool {
        self.0.whole_row_is_scalar(table)
    }

    fn whole_row_type(&self, table: &str) -> Option<ColType> {
        self.0.whole_row_type(table)
    }
}

/// A correlated `WITH` query's reference that the query levels around its
/// reader do not resolve as PostgreSQL's analysis bound it.
fn shadowed_reference_unreachable(name: &str) -> SqlError {
    sql_err!(
        sqlstate::INTERNAL_ERROR,
        "a WITH query's reference to \"{}\" cannot reach the query level it reads",
        name
    )
}

/// Whether `level`, one query level's columns, answers `qualifier.name` as
/// a lookup chained in front of enclosing levels does ([`ColumnLookup::lookup`]
/// stops there): with a column, a whole row, or an error other than a
/// missing name.
pub(crate) fn level_answers(
    level: &dyn ColumnLookup<'_>,
    qualifier: Option<&str>,
    name: &str,
) -> bool {
    let saved = crate::sql::error_position::save_pending();
    let answers = match level.resolve_column_type_unsuggested(qualifier, name) {
        Ok(_) => true,
        Err(error)
            if matches!(
                error.sqlstate.as_str(),
                sqlstate::UNDEFINED_COLUMN | sqlstate::UNDEFINED_TABLE
            ) =>
        {
            level.whole_row_type(qualifier.unwrap_or(name)).is_some()
        }
        Err(_) => true,
    };
    crate::sql::error_position::restore_pending(saved);
    answers
}

/// What a correlated `WITH` query reads beyond its own FROM items when its
/// reader is nested below query levels that answer some of the names it
/// reads (`shadowed`): those names resolve past the levels in between,
/// which PostgreSQL's analysis of the `WITH` query never sees; every other
/// name resolves in `outer`, the reader's enclosing row.
pub(crate) struct ShadowedEnclosing<'r, 'a> {
    outer: &'r dyn ColumnLookup<'a>,
    shadowed: &'a [crate::sql::ast::ShadowedReference<'a>],
}

impl<'r, 'a> ShadowedEnclosing<'r, 'a> {
    /// `outer`, resolving `shadowed` past the levels that answer them.
    pub(crate) fn wrap(
        outer: Option<&'r dyn ColumnLookup<'a>>,
        shadowed: &'a [crate::sql::ast::ShadowedReference<'a>],
        slot: &'r mut Option<ShadowedEnclosing<'r, 'a>>,
    ) -> Option<&'r dyn ColumnLookup<'a>> {
        let outer = outer?;
        if shadowed.is_empty() {
            return Some(outer);
        }
        Some(&*slot.insert(ShadowedEnclosing { outer, shadowed }))
    }

    /// The lookup that resolves `qualifier.name`; `None` when no query
    /// level past those in between remains.
    fn target(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<Option<&dyn ColumnLookup<'a>>, SqlError> {
        match self
            .shadowed
            .iter()
            .find(|reference| reference.qualifier == qualifier && reference.name == name)
        {
            Some(reference) => self.outer.enclosing_past(qualifier, name, reference.levels),
            None => Ok(Some(self.outer)),
        }
    }

    /// [`Self::target`] for a probe that reports no error.
    fn quiet_target(&self, qualifier: Option<&str>, name: &str) -> Option<&dyn ColumnLookup<'a>> {
        self.target(qualifier, name).ok().flatten()
    }
}

impl<'a> ColumnLookup<'a> for ShadowedEnclosing<'_, 'a> {
    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        match self.target(qualifier, name)? {
            Some(target) => target.lookup(qualifier, name),
            None => Err(empty_scope_column_error(qualifier, name)),
        }
    }

    fn lookup_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<Datum<'a>, SqlError> {
        match self.target(qualifier, name)? {
            Some(target) => target.lookup_unsuggested(qualifier, name),
            None => Err(empty_scope_column_error(qualifier, name)),
        }
    }

    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        match self.target(qualifier, name)? {
            Some(target) => target.resolve_column_type(qualifier, name),
            None => Err(empty_scope_column_error(qualifier, name)),
        }
    }

    fn resolve_column_type_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        match self.target(qualifier, name)? {
            Some(target) => target.resolve_column_type_unsuggested(qualifier, name),
            None => Err(empty_scope_column_error(qualifier, name)),
        }
    }

    fn enclosing_past(
        &self,
        qualifier: Option<&str>,
        name: &str,
        levels: u32,
    ) -> Result<Option<&dyn ColumnLookup<'a>>, SqlError> {
        match self.target(qualifier, name)? {
            Some(target) => target.enclosing_past(qualifier, name, levels),
            None => Err(shadowed_reference_unreachable(name)),
        }
    }

    fn comparison_collations(&self) -> Option<(&ComparisonCollations, ScopeShape)> {
        self.outer.comparison_collations()
    }

    fn suggest_columns(
        &self,
        suggestion: &mut crate::sql::column_suggestion::ColumnSuggestion<'_>,
    ) {
        self.outer.suggest_columns(suggestion);
    }

    fn procedural_variable(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::sql::guc::VariableConflict> {
        self.outer.procedural_variable(qualifier, name)
    }

    fn outer_aggregate(&self, call: *const Expr<'_>) -> Option<Datum<'a>> {
        self.outer.outer_aggregate(call)
    }

    fn statement_subqueries(&self) -> StatementScope<'_, 'a> {
        self.outer.statement_subqueries()
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        self.quiet_target(qualifier, name)
            .map_or(-1, |target| target.column_type_mod(qualifier, name))
    }

    fn is_empty_scope(&self) -> bool {
        self.outer.is_empty_scope()
    }

    fn recursive_state(&self, qualifier: &str, index: usize) -> Result<Datum<'a>, SqlError> {
        self.outer.recursive_state(qualifier, index)
    }

    fn column_identity(&self, qualifier: Option<&str>, name: &str) -> Option<(u32, u32)> {
        self.quiet_target(qualifier, name)
            .and_then(|target| target.column_identity(qualifier, name))
    }

    fn check_unassigned_row_field(
        &self,
        qualifier: &str,
        name: &str,
        catalog: Option<&dyn CatalogAccess>,
        arena: &'a Arena,
    ) -> Result<(), SqlError> {
        self.outer
            .check_unassigned_row_field(qualifier, name, catalog, arena)
    }

    fn whole_row_fields(
        &self,
        table: &str,
        arena: &'a Arena,
    ) -> Result<Option<&'a [RecordField<'a>]>, SqlError> {
        match self.target(None, table)? {
            Some(target) => target.whole_row_fields(table, arena),
            None => Err(empty_scope_column_error(None, table)),
        }
    }

    fn whole_row_field_metadata(
        &self,
        table: &str,
        index: usize,
        catalog: Option<&dyn CatalogAccess>,
    ) -> Option<(StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        self.quiet_target(None, table)
            .and_then(|target| target.whole_row_field_metadata(table, index, catalog))
    }

    fn whole_row_expansion_fields(
        &self,
        table: &str,
        arena: &'a Arena,
    ) -> Result<&'a [RecordField<'a>], SqlError> {
        match self.target(None, table)? {
            Some(target) => target.whole_row_expansion_fields(table, arena),
            None => Err(empty_scope_column_error(None, table)),
        }
    }

    fn whole_row_present(&self, table: &str) -> Result<bool, SqlError> {
        match self.target(None, table)? {
            Some(target) => target.whole_row_present(table),
            None => Err(empty_scope_column_error(None, table)),
        }
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        self.quiet_target(qualifier, name)
            .and_then(|target| target.col_type(qualifier, name))
    }

    fn column_type_oid(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        self.quiet_target(qualifier, name)
            .and_then(|target| target.column_type_oid(qualifier, name))
    }

    fn row_variable(&self, name: &str) -> Option<RowVariable> {
        self.outer.row_variable(name)
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> crate::sql::ast::Collation {
        self.quiet_target(qualifier, name)
            .map_or(crate::sql::ast::Collation::None, |target| {
                target.collation(qualifier, name)
            })
    }

    fn column_user_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::storage::UserTypeName> {
        self.quiet_target(qualifier, name)
            .and_then(|target| target.column_user_type(qualifier, name))
    }

    fn whole_row_is_scalar(&self, table: &str) -> bool {
        self.quiet_target(None, table)
            .is_some_and(|target| target.whole_row_is_scalar(table))
    }

    fn whole_row_type(&self, table: &str) -> Option<ColType> {
        self.quiet_target(None, table)
            .and_then(|target| target.whole_row_type(table))
    }

    fn whole_row_relation(&self, table: &str) -> Option<(&str, &str)> {
        self.quiet_target(None, table)
            .and_then(|target| target.whole_row_relation(table))
    }
}

/// The routine variables of an enclosing row, as a `WITH` query sees them: a
/// `WITH` query reads a routine's variables, as PostgreSQL's parser hook binds
/// them, but not the columns of the query that reads it. Like
/// [`EnclosingRow`], it serves a query whose values live shorter than the row.
pub(crate) struct RoutineVariables<'s, 'a>(pub(crate) &'s dyn ColumnLookup<'a>);

impl RoutineVariables<'_, '_> {
    fn names(&self, qualifier: Option<&str>, name: &str) -> bool {
        self.0.procedural_variable(qualifier, name).is_some()
    }
}

impl<'b, 'a: 'b> ColumnLookup<'b> for RoutineVariables<'_, 'a> {
    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'b>, SqlError> {
        if self.names(qualifier, name) {
            return self.0.lookup(qualifier, name);
        }
        Err(crate::sql::error_position::column_reference(
            empty_scope_column_error(qualifier, name),
            qualifier,
            name,
        ))
    }

    fn procedural_variable(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::sql::guc::VariableConflict> {
        self.0.procedural_variable(qualifier, name)
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        if self.names(qualifier, name) {
            self.0.column_type_mod(qualifier, name)
        } else {
            -1
        }
    }

    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        if self.names(qualifier, name) {
            return self.0.resolve_column_type(qualifier, name);
        }
        Err(crate::sql::error_position::column_reference(
            empty_scope_column_error(qualifier, name),
            qualifier,
            name,
        ))
    }

    fn is_empty_scope(&self) -> bool {
        self.0.is_empty_scope()
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        self.names(qualifier, name)
            .then(|| self.0.col_type(qualifier, name))
            .flatten()
    }

    fn column_type_oid(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        self.names(qualifier, name)
            .then(|| self.0.column_type_oid(qualifier, name))
            .flatten()
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> crate::sql::ast::Collation {
        if self.names(qualifier, name) {
            self.0.collation(qualifier, name)
        } else {
            crate::sql::ast::Collation::None
        }
    }

    fn column_user_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::storage::UserTypeName> {
        self.names(qualifier, name)
            .then(|| self.0.column_user_type(qualifier, name))
            .flatten()
    }
}

pub trait ColumnLookup<'a> {
    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError>;

    /// The comparison collations bound for this row's scope, with the shape
    /// of the scope they were bound in. `None` resolves them per call.
    fn comparison_collations(&self) -> Option<(&ComparisonCollations, ScopeShape)> {
        None
    }

    /// [`Self::lookup`] for a caller that may still find the column in an
    /// enclosing scope: a missing column's spelling suggestion is left to the
    /// caller that reports the error.
    fn lookup_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<Datum<'a>, SqlError> {
        self.lookup(qualifier, name)
    }

    /// [`Self::resolve_column_type`] without the spelling suggestion, as
    /// [`Self::lookup_unsuggested`].
    fn resolve_column_type_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        self.resolve_column_type(qualifier, name)
    }

    /// Offers this scope's FROM items, then the enclosing queries' ones, to
    /// a missing column's spelling suggestion.
    fn suggest_columns(
        &self,
        _suggestion: &mut crate::sql::column_suggestion::ColumnSuggestion<'_>,
    ) {
    }

    /// The `plpgsql.variable_conflict` rule of the PL/pgSQL variable this
    /// scope or an enclosing one names `qualifier.name`, or None when no
    /// variable answers to it. A scope that puts a relation's columns in front
    /// of an enclosing scope asks this before letting a column win.
    fn procedural_variable(
        &self,
        _qualifier: Option<&str>,
        _name: &str,
    ) -> Option<crate::sql::guc::VariableConflict> {
        None
    }

    /// The current group's value of an aggregate that this scope's query, or
    /// an enclosing one, computes for a nested subquery (`Expr::OuterAggregate`).
    fn outer_aggregate(&self, _call: *const Expr<'_>) -> Option<Datum<'a>> {
        None
    }

    /// The lookup past the `levels` innermost query levels of this one that
    /// answer `qualifier.name` ([`level_answers`]), where a correlated `WITH`
    /// query read from below those levels resolves the name
    /// ([`ShadowedEnclosing`]); `None` when no level remains past them. A
    /// lookup that cannot tell its query levels apart fails.
    fn enclosing_past(
        &self,
        _qualifier: Option<&str>,
        name: &str,
        _levels: u32,
    ) -> Result<Option<&dyn ColumnLookup<'a>>, SqlError> {
        Err(shadowed_reference_unreachable(name))
    }

    /// The statement's slots for the uncorrelated subqueries nested in the
    /// queries it runs again for each row (correlated and `LATERAL`
    /// subqueries, set operations, functions in `FROM`). A nested query
    /// prepared for a row reuses its slot, so each runs once per statement,
    /// as PostgreSQL's initPlans do, however many rows run the query around
    /// it. The scope also carries the statement's bindings for the
    /// correlated subqueries nested in those queries, so each is analysed
    /// once per statement however many rows run its enclosing query.
    fn statement_subqueries(&self) -> StatementScope<'_, 'a> {
        StatementScope::default()
    }

    /// Declared size/precision, or the registered shape of a record column.
    fn column_type_mod(&self, _qualifier: Option<&str>, _name: &str) -> i32 {
        -1
    }

    /// Resolves declared types and scope errors without reading a row value.
    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        self.col_type(qualifier, name)
            .or_else(|| {
                qualifier
                    .is_none()
                    .then(|| self.whole_row_type(name))
                    .flatten()
            })
            .ok_or_else(|| {
                let error = if let Some(qualifier) = qualifier
                    && self.whole_row_type(qualifier).is_some()
                {
                    sql_err!(
                        sqlstate::UNDEFINED_COLUMN,
                        "column {}.{} does not exist",
                        qualifier,
                        name
                    )
                } else if self.is_empty_scope() {
                    empty_scope_column_error(qualifier, name)
                } else {
                    sql_err!(
                        sqlstate::UNDEFINED_COLUMN,
                        "column \"{}\" does not exist",
                        name
                    )
                };
                crate::sql::error_position::column_reference(error, qualifier, name)
            })
    }

    /// True only when this lookup has no relation scope, including outer scopes.
    fn is_empty_scope(&self) -> bool {
        false
    }

    fn recursive_state(&self, qualifier: &str, _index: usize) -> Result<Datum<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::INVALID_COLUMN_REFERENCE,
            "recursive state for \"{}\" is unavailable",
            qualifier
        ))
    }

    /// The scope-resolved identity of a column reference, when this lookup can
    /// name one — used to match a grouping key spelled `a` against a select
    /// item spelled `t.a` (PostgreSQL matches grouping keys semantically, not
    /// by spelling). The pair is (table index, column index), with a
    /// USING/NATURAL-merged column encoded as (u32::MAX, merge index).
    fn column_identity(&self, _qualifier: Option<&str>, _name: &str) -> Option<(u32, u32)> {
        None
    }

    /// Checks that `qualifier.name`, read as NULL from a row variable that
    /// holds no value yet, is one of the fields its declared row type has.
    fn check_unassigned_row_field(
        &self,
        _qualifier: &str,
        _name: &str,
        _catalog: Option<&dyn CatalogAccess>,
        _arena: &'a Arena,
    ) -> Result<(), SqlError> {
        Ok(())
    }

    /// The named table's row as record fields (name + type + value), or None
    /// for an outer-join null row. Used to build a `Datum::Record` for a
    /// whole-row reference; contexts without join rows reject it.
    fn whole_row_fields(
        &self,
        table: &str,
        _arena: &'a Arena,
    ) -> Result<Option<&'a [super::types::RecordField<'a>]>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "whole-row reference to \"{}\" is not supported in this context",
            table
        ))
    }

    /// Declared fields by position, without reading or evaluating row values.
    fn whole_row_field_metadata(
        &self,
        _table: &str,
        _index: usize,
        _catalog: Option<&dyn CatalogAccess>,
    ) -> Option<(StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        None
    }

    /// Fields used by `(row).*` and `ROW(row.*, ...)`. Unlike a whole-row
    /// value, expansion retains the declared shape of an outer-join null row.
    fn whole_row_expansion_fields(
        &self,
        table: &str,
        arena: &'a Arena,
    ) -> Result<&'a [super::types::RecordField<'a>], SqlError> {
        self.whole_row_fields(table, arena)?.ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "null whole-row expansion lacks its declared shape"
            )
        })
    }

    /// A whole-row reference (`t.*` as a value): Ok(true) when the row is
    /// present, Ok(false) when it is an outer-join null row. Contexts without
    /// join rows reject it.
    fn whole_row_present(&self, table: &str) -> Result<bool, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "whole-row reference to \"{}\" is not supported in this context",
            table
        ))
    }

    /// Static column type, if known — used to unify CASE branch types so a
    /// column reference contributes its declared type. Defaults to unknown.
    fn col_type(&self, _qualifier: Option<&str>, _name: &str) -> Option<ColType> {
        None
    }

    /// A record field retains its declared OID even when its value is NULL.
    /// Resolve its physical representation through the catalog, not the datum.
    fn column_type_oid(&self, _qualifier: Option<&str>, _name: &str) -> Option<i32> {
        None
    }

    /// The PL/pgSQL row or record variable `name`, when this scope has one.
    fn row_variable(&self, _name: &str) -> Option<RowVariable> {
        None
    }

    /// Declared collation of a resolved column.  The default makes synthetic
    /// scalar contexts explicitly non-collatable instead of guessing from the
    /// datum after expression identity has already been erased.
    fn collation(&self, _qualifier: Option<&str>, _name: &str) -> crate::sql::ast::Collation {
        crate::sql::ast::Collation::None
    }

    /// The stable user-defined type identity of a bare column, if any.
    fn column_user_type(
        &self,
        _qualifier: Option<&str>,
        _name: &str,
    ) -> Option<crate::storage::UserTypeName> {
        None
    }

    /// Whether a whole-row reference to `table` is a scalar (a
    /// set-returning-function scan's single output column) rather than a record.
    /// Defaults to false.
    fn whole_row_is_scalar(&self, _table: &str) -> bool {
        false
    }

    /// Declared whole-row identity, without looking up or constructing values.
    fn whole_row_type(&self, _table: &str) -> Option<ColType> {
        None
    }

    /// The stored relation whose row a whole-row reference to `table` reads,
    /// as its qualified name, when this lookup knows only its definition.
    /// [`declared_whole_row_type`] gives such a row the relation's row type.
    fn whole_row_relation(&self, _table: &str) -> Option<(&str, &str)> {
        None
    }
}

/// A whole-row reference's declared type: the lookup's own answer, or the
/// row type of the stored relation it names.
pub(crate) fn declared_whole_row_type<'a>(
    row: &(impl ColumnLookup<'a> + ?Sized),
    catalog: Option<&dyn CatalogAccess>,
    table: &str,
) -> Option<ColType> {
    let declared = row.whole_row_type(table)?;
    if declared != ColType::Record {
        return Some(declared);
    }
    Some(
        row.whole_row_relation(table)
            .and_then(|(schema, name)| catalog?.relation_row_type(schema, name))
            .map_or(ColType::Record, |creation| {
                ColType::Composite(Some(creation))
            }),
    )
}

/// A whole-row reference to a relation has the relation's row type; any other
/// FROM item yields an anonymous record.
fn whole_row_value<'a>(
    row: &dyn ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
    table: &str,
    fields: &'a [RecordField<'a>],
) -> Datum<'a> {
    match declared_whole_row_type(row, catalog, table) {
        Some(ColType::Composite(Some(slot))) => Datum::Composite { slot, fields },
        _ => Datum::Record(fields),
    }
}

/// Static type identity retained until a context decides how PostgreSQL
/// resolves an unconstrained expression.
#[derive(Clone, Copy)]
pub(crate) enum ExpressionTypeIdentity {
    Known(i32),
    Unresolved,
}

impl ExpressionTypeIdentity {
    pub(crate) const fn known_oid(self) -> Option<i32> {
        match self {
            Self::Known(oid) => Some(oid),
            Self::Unresolved => None,
        }
    }

    pub(crate) const fn record_field_oid(self) -> i32 {
        match self {
            Self::Known(oid) => oid,
            Self::Unresolved => super::types::oid::UNKNOWN,
        }
    }

    pub(crate) const fn routine_argument_oid(self) -> i32 {
        match self {
            Self::Known(oid) => oid,
            // Keep an unconstrained literal or parameter unknown until the
            // routine declaration supplies its call-site type. Its evaluated
            // datum representation (usually Text) must not pre-empt overload
            // resolution.
            Self::Unresolved => super::types::oid::UNKNOWN,
        }
    }
}

/// A PL/pgSQL row or record variable named as a qualifier (`r.f`).
#[derive(Clone, Copy)]
pub enum RowVariable {
    /// A row-typed variable: its declared fields exist even while it is NULL.
    Declared(crate::storage::TypeCreation),
    /// A `record` variable not yet assigned: it has no fields.
    Unassigned,
    /// An assigned row or record: its value carries the fields.
    Assigned,
}

/// The declared type of `variable.field` when `variable` is a NULL PL/pgSQL
/// row or an unassigned record, whose value carries no fields. PostgreSQL
/// reads a NULL row's field types from its declaration and rejects any field
/// of an unassigned record. `None` leaves the reference to the value scope.
pub(crate) fn row_variable_field(
    row: &dyn ColumnLookup<'_>,
    catalog: Option<&dyn CatalogAccess>,
    variable: &str,
    field: &str,
) -> Option<Result<crate::sql::exec::StaticTypeMeta, SqlError>> {
    match row.row_variable(variable)? {
        RowVariable::Assigned => None,
        RowVariable::Unassigned => {
            stash_diagnostic(
                Some(crate::sql::eval::DiagnosticText::copy(
                    "The tuple structure of a not-yet-assigned record is indeterminate.",
                )),
                None,
            );
            Some(Err(sql_err!(
                sqlstate::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "record \"{}\" is not assigned yet",
                variable
            )))
        }
        RowVariable::Declared(creation) => {
            let mut found = None;
            catalog?.visit_composite_fields(Some(creation), &mut |name, meta| {
                if name == field && found.is_none() {
                    found = Some(meta);
                }
            })?;
            Some(found.ok_or_else(|| {
                sql_err!(
                    sqlstate::UNDEFINED_COLUMN,
                    "record \"{}\" has no field \"{}\"",
                    variable,
                    field
                )
            }))
        }
    }
}

pub(crate) fn expression_type_identity<'a>(
    expression: &Expr<'a>,
    row: &dyn ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<ExpressionTypeIdentity, SqlError> {
    if let Expr::BoundDefault { type_oid, .. } | Expr::BoundLiteral { type_oid, .. } = expression {
        return Ok(ExpressionTypeIdentity::Known(*type_oid));
    }
    if let Expr::Collate { operand, .. } = expression {
        return expression_type_identity(operand, row, hooks);
    }
    if let Expr::Column { qualifier, name } = expression
        && let Some(type_oid) = row.column_type_oid(*qualifier, name)
    {
        return Ok(ExpressionTypeIdentity::Known(type_oid));
    }
    // A field of a NULL row-typed variable has its declared field type.
    if let Expr::Column {
        qualifier: Some(variable),
        name,
    } = expression
        && row.col_type(Some(variable), name).is_none()
        && let Some(field) = row_variable_field(row, hooks.catalog, variable, name)
    {
        return Ok(ExpressionTypeIdentity::Known(field?.type_oid));
    }
    if let Expr::Column {
        qualifier: Some(variable),
        name,
    } = expression
        && let Some(ColType::Composite(creation)) = row.col_type(None, variable)
        && let Some(catalog) = hooks.catalog
    {
        let mut found = None;
        catalog.visit_composite_fields(creation, &mut |field, meta| {
            if field == *name && found.is_none() {
                found = Some(meta.type_oid);
            }
        });
        if let Some(type_oid) = found {
            return Ok(ExpressionTypeIdentity::Known(type_oid));
        }
    }
    if let Expr::Column { qualifier, name } = expression
        && let Some(identity) = row.column_user_type(*qualifier, name)
    {
        return hooks
            .catalog
            .and_then(|catalog| {
                catalog.declared_user_type_oid(row.col_type(*qualifier, name)?, identity)
            })
            .map(ExpressionTypeIdentity::Known)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "evaluated user-defined column has no catalog identity"
                )
            });
    }
    if let Expr::Cast {
        operand, type_name, ..
    } = expression
    {
        if let Some(nonarray) = super::types::unchanged_polymorphic_cast(type_name) {
            if matches!(operand, Expr::Str(_)) {
                return Ok(ExpressionTypeIdentity::Known(super::types::oid::UNKNOWN));
            }
            let identity = expression_type_identity(operand, row, hooks)?;
            if nonarray {
                reject_polymorphic_array(identity.routine_argument_oid(), type_name)?;
            }
            return Ok(identity);
        }
        if let Some(ctype) = super::types::ColType::from_sql_name(type_name) {
            if ctype == super::types::ColType::Pseudo(super::types::PseudoType::Any) {
                // An untyped literal stays `unknown`.
                if matches!(operand, Expr::Str(_)) {
                    return Ok(ExpressionTypeIdentity::Known(super::types::oid::UNKNOWN));
                }
                return expression_type_identity(operand, row, hooks);
            }
            return Ok(ExpressionTypeIdentity::Known(ctype.oid()));
        }
        let Some(catalog) = hooks.catalog else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "evaluated user-type cast has no catalog identity"
            ));
        };
        return catalog
            .user_type_oid(type_name)
            .map(ExpressionTypeIdentity::Known)
            .ok_or_else(|| {
                crate::sql::type_name_miss::TypeNameMiss::of_written(type_name, |schema| {
                    catalog.type_schema_exists(schema)
                })
                .error()
            });
    }
    // An element of an `information_schema` domain array keeps the domain,
    // which its base-typed array representation does not record.
    if let Expr::Subscript { base, .. } = expression
        && let ExpressionTypeIdentity::Known(array) = expression_type_identity(base, row, hooks)?
        && let Some((domain, true)) =
            super::information_schema_domains::InformationSchemaDomain::from_oid(array)
    {
        return Ok(ExpressionTypeIdentity::Known(domain.oid()));
    }
    if let Expr::Array(elements) = expression {
        let plan = array_constructor_type(
            elements,
            None,
            &|item| Ok(expression_type_identity(item, row, hooks)?.record_field_oid()),
            &|oid| {
                hooks
                    .catalog
                    .and_then(|catalog| catalog.domain_base_type(oid))
            },
        )?;
        return Ok(ExpressionTypeIdentity::Known(plan.element.array_oid()));
    }
    if matches!(expression, Expr::Subquery(_) | Expr::ArraySubquery(_))
        && let Some(catalog) = hooks.catalog
        && let Some(type_oid) = catalog.subquery_type(expression, row)?
    {
        return Ok(ExpressionTypeIdentity::Known(type_oid));
    }
    if let Expr::Subquery(_) = expression
        && let Some(values) = hooks.subs
        && let Some((_, _, witness)) = values
            .scalars
            .iter()
            .find(|(node, _, _)| core::ptr::eq(*node, expression as *const _))
    {
        return Ok(ExpressionTypeIdentity::Known(witness.type_oid()));
    }
    if let Expr::ArraySubquery(_) = expression
        && let Some(values) = hooks.subs
        && let Some(list) = values
            .lists
            .iter()
            .find(|list| core::ptr::eq(list.node, expression as *const _ as *const ()))
    {
        let ctype = constructor_type_from_oid(list.witness.type_oid(), &|oid| {
            hooks
                .catalog
                .and_then(|catalog| catalog.domain_base_type(oid))
        })
        .ok_or_else(|| {
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "array subquery element type is not supported"
            )
        })?;
        let element = match ctype {
            ColType::Array(element) => element,
            scalar => ArrElem::from_coltype(scalar).ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "array subquery element type is not supported"
                )
            })?,
        };
        return Ok(ExpressionTypeIdentity::Known(element.array_oid()));
    }
    // ROW() determines the anonymous record identity from its constructor,
    // including `record.*` arguments whose individual expressions are not
    // scalar values. Do not recursively type those expansion sentinels.
    if let Expr::Call {
        kind: super::ast::CallKind::SqlSyntax,
        name,
        ..
    } = expression
        && name.eq_ignore_ascii_case("row")
    {
        return Ok(ExpressionTypeIdentity::Known(super::types::oid::RECORD));
    }
    if let Expr::Call { name, args, .. } = expression
        && matches!(
            *name,
            "json_populate_record"
                | "jsonb_populate_record"
                | "json_populate_recordset"
                | "jsonb_populate_recordset"
        )
        && let Some(base) = args.first()
    {
        return expression_type_identity(base, row, hooks);
    }
    if let Expr::Call {
        kind,
        name,
        bound_oid,
        args,
        argument_names,
        variadic,
        ..
    } = expression
        && args.len() <= crate::storage::MAX_ROUTINE_ARGUMENTS
        && let Some(catalog) = hooks.catalog
    {
        let mut argument_oids = [super::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
        let mut resolved = true;
        for (index, argument) in args.iter().enumerate() {
            match expression_type_identity(argument, row, hooks)? {
                ExpressionTypeIdentity::Known(oid) => argument_oids[index] = oid,
                ExpressionTypeIdentity::Unresolved => resolved = false,
            }
        }
        if resolved
            && let Some(result_oid) = catalog.routine_result_oid(
                name,
                *kind,
                *bound_oid,
                argument_names,
                *variadic,
                &argument_oids[..args.len()],
            )
        {
            return Ok(ExpressionTypeIdentity::Known(result_oid));
        }
    }
    let inferred = crate::sql::exec::infer_type_res(
        expression,
        &RuntimeColumnTypes {
            row,
            catalog: hooks.catalog,
        },
    );
    let oid = match inferred {
        Ok((oid, _)) => oid,
        // Evaluation has already resolved the value. Whole-row references and
        // some set-returning aliases intentionally have no scalar column
        // metadata, so overload resolution must use the datum identity.
        Err(error) if error.sqlstate == sqlstate::UNDEFINED_COLUMN => {
            return Ok(ExpressionTypeIdentity::Unresolved);
        }
        Err(error) => return Err(error),
    };
    match oid {
        super::types::oid::UNKNOWN => Ok(ExpressionTypeIdentity::Unresolved),
        oid => Ok(ExpressionTypeIdentity::Known(oid)),
    }
}

pub(crate) struct RuntimeColumnTypes<'row, 'datum> {
    pub(crate) row: &'row dyn ColumnLookup<'datum>,
    pub(crate) catalog: Option<&'row dyn CatalogAccess>,
}

pub(crate) fn stored_row_field_metadata(
    column: &crate::storage::ColumnMeta,
    catalog: Option<&dyn CatalogAccess>,
) -> Option<(StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
    let type_oid = match column.user_type {
        Some(identity) => catalog?.declared_user_type_oid(column.ctype, identity)?,
        None => column.ctype.oid(),
    };
    Some((
        StackStr::from_str(column.name.as_str()),
        crate::sql::exec::StaticTypeMeta {
            type_oid,
            ctype: column.ctype,
            type_mod: column.type_mod,
            collation: column.collation,
        },
    ))
}

impl crate::sql::exec::ColTypeResolver for RuntimeColumnTypes<'_, '_> {
    fn validate_enum_input_literal(&self, text: &str, target_oid: i32) -> Result<(), SqlError> {
        self.catalog
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "enum input validation requires a catalog"
                )
            })?
            .validate_enum_input_literal(text, target_oid)
    }

    fn validate_literal_input(&self, text: &str, target_oid: i32) -> Result<(), SqlError> {
        self.catalog.map_or(Ok(()), |catalog| {
            catalog.validate_literal_input(text, target_oid)
        })
    }

    fn validate_call_literal_inputs(
        &self,
        selection: RoutineCallSelection,
        args: &[&Expr<'_>],
        argument_names: &[Option<&str>],
        variadic: bool,
    ) -> Result<(), SqlError> {
        self.catalog.map_or(Ok(()), |catalog| {
            catalog.validate_call_literal_inputs(selection, args, argument_names, variadic)
        })
    }

    fn validate_explicit_cast(
        &self,
        source: i32,
        target_oid: i32,
        target: ColType,
    ) -> Result<(), SqlError> {
        match self.catalog {
            Some(catalog) => catalog.validate_explicit_cast(source, target_oid, target),
            None => validate_catalog_reference_cast(source, target),
        }
    }

    fn is_empty_scope(&self) -> bool {
        self.row.is_empty_scope()
    }

    fn type_name_fixed(&self, type_oid: i32) -> Result<Option<StackStr<260>>, SqlError> {
        let named = match self.catalog {
            Some(catalog) => catalog.type_name_fixed(type_oid)?,
            None => None,
        };
        Ok(named.or_else(|| super::exec::builtin_type_name_fixed(type_oid)))
    }

    fn column_meta(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::sql::exec::StaticTypeMeta> {
        if let Some(type_oid) = self.row.column_type_oid(qualifier, name) {
            let ctype =
                constructor_type_from_oid(type_oid, &|oid| self.catalog?.domain_base_type(oid))?;
            return Some(crate::sql::exec::StaticTypeMeta {
                type_oid,
                ctype,
                type_mod: self.row.column_type_mod(qualifier, name),
                collation: super::types::ColDesc::of_type(name, ctype).collation,
            });
        }
        let Some(ctype) = self.row.col_type(qualifier, name) else {
            return row_variable_field(self.row, self.catalog, qualifier?, name)?.ok();
        };
        let type_oid = match self.row.column_user_type(qualifier, name) {
            Some(identity) => self.catalog?.declared_user_type_oid(ctype, identity)?,
            None => ctype.oid(),
        };
        Some(crate::sql::exec::StaticTypeMeta {
            type_oid,
            ctype,
            type_mod: self.row.column_type_mod(qualifier, name),
            collation: self.row.collation(qualifier, name),
        })
    }

    fn resolve(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<super::types::ColType, SqlError> {
        if self.row.column_type_oid(qualifier, name).is_some() {
            self.column_meta(qualifier, name)
                .map(|metadata| metadata.ctype)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "record field's declared type is unavailable"
                    )
                })
        } else {
            self.row
                .resolve_column_type(qualifier, name)
                .map(|ctype| match (ctype, qualifier) {
                    // A bare relation name is its whole row.
                    (ColType::Record, None) if self.row.col_type(None, name).is_none() => {
                        declared_whole_row_type(self.row, self.catalog, name).unwrap_or(ctype)
                    }
                    _ => ctype,
                })
                .or_else(|error| {
                    match qualifier.and_then(|variable| {
                        row_variable_field(self.row, self.catalog, variable, name)
                    }) {
                        Some(field) => field.map(|field| field.ctype),
                        None => Err(error),
                    }
                })
        }
    }

    fn is_whole_row(&self, name: &str) -> bool {
        self.row.whole_row_type(name).is_some()
    }

    fn whole_row_composite_type(&self, name: &str) -> Option<ColType> {
        declared_whole_row_type(self.row, self.catalog, name)
            .filter(|ctype| matches!(ctype, ColType::Composite(_)))
    }

    fn whole_row_scalar_type(&self, name: &str) -> Option<ColType> {
        self.row
            .whole_row_type(name)
            .filter(|ctype| *ctype != ColType::Record)
    }

    fn whole_row_field(
        &self,
        name: &str,
        index: usize,
    ) -> Option<(StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        self.row.whole_row_field_metadata(name, index, self.catalog)
    }

    fn domain_base_type(&self, type_oid: i32) -> Option<ColType> {
        self.catalog
            .and_then(|catalog| catalog.domain_base_type(type_oid))
    }

    fn select_common_type(&self, inputs: &[i32]) -> Result<i32, crate::storage::CommonTypeFailure> {
        match self.catalog {
            Some(catalog) => catalog.select_common_type(inputs),
            None => crate::storage::builtin_select_common_type(inputs),
        }
    }

    fn operator_first_argument_type(
        &self,
        name: &str,
        left: i32,
        right: i32,
    ) -> Result<Option<crate::sql::exec::StaticTypeMeta>, SqlError> {
        let Some(catalog) = self.catalog else {
            return Ok(None);
        };
        let Some(type_oid) = catalog.operator_first_argument_type(name, left, right)? else {
            return Ok(None);
        };
        let Some(ctype) = constructor_type_from_oid(type_oid, &|oid| self.domain_base_type(oid))
        else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "operator input type identity is unavailable"
            ));
        };
        Ok(Some(crate::sql::exec::StaticTypeMeta {
            type_oid,
            ctype,
            type_mod: -1,
            collation: crate::sql::ast::Collation::Default,
        }))
    }

    fn named_type_oid(&self, type_name: &str) -> Option<i32> {
        self.catalog
            .and_then(|catalog| catalog.user_type_oid(type_name))
            .or_else(|| super::types::ColType::from_sql_name(type_name).map(|ctype| ctype.oid()))
    }

    fn subquery_type(&self, expression: &Expr<'_>) -> Result<Option<(i32, i16)>, SqlError> {
        match self.catalog {
            Some(catalog) => catalog.subquery_type(expression, self.row).map(|oid| {
                oid.map(|oid| (oid, ColType::from_oid(oid).map_or(-1, ColType::typlen)))
            }),
            None => Ok(None),
        }
    }

    fn routine_call_selection(
        &self,
        name: &str,
        kind: super::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
    ) -> Option<RoutineCallSelection> {
        self.catalog?.routine_call_selection(
            name,
            kind,
            bound_oid,
            argument_names,
            variadic,
            arguments,
        )
    }

    fn routine_result(
        &self,
        name: &str,
        kind: crate::sql::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
    ) -> Option<crate::sql::exec::StaticTypeMeta> {
        let type_oid = self.catalog?.routine_result_oid(
            name,
            kind,
            bound_oid,
            argument_names,
            variadic,
            arguments,
        )?;
        let ctype = constructor_type_from_oid(type_oid, &|oid| self.domain_base_type(oid))?;
        Some(crate::sql::exec::StaticTypeMeta {
            type_oid,
            ctype,
            type_mod: -1,
            collation: crate::sql::ast::Collation::Default,
        })
    }

    fn operator_result(
        &self,
        name: &str,
        left: i32,
        right: i32,
    ) -> Option<crate::sql::exec::StaticTypeMeta> {
        let encoded = stack_format!(
            260,
            "{}\u{1f}{}",
            super::ast::CATALOG_OPERATOR_CALL_PREFIX,
            name
        );
        self.routine_result(
            encoded.as_str(),
            super::ast::CallKind::SqlSyntax,
            None,
            &[],
            false,
            &[left, right],
        )
    }

    fn routine_record_field(
        &self,
        name: &str,
        kind: crate::sql::ast::CallKind,
        bound_oid: Option<i32>,
        argument_names: &[Option<&str>],
        variadic: bool,
        arguments: &[i32],
        index: usize,
    ) -> Option<(crate::util::StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        self.catalog?.routine_record_field(
            name,
            kind,
            bound_oid,
            argument_names,
            variadic,
            arguments,
            index,
        )
    }

    fn visit_composite_fields(
        &self,
        creation: Option<crate::storage::TypeCreation>,
        visit: &mut dyn FnMut(&str, crate::sql::exec::StaticTypeMeta),
    ) -> Option<usize> {
        self.catalog?.visit_composite_fields(creation, visit)
    }

    fn visit_named_composite_fields(
        &self,
        name: &str,
        visit: &mut dyn FnMut(&str, crate::sql::exec::StaticTypeMeta),
    ) -> Result<Option<usize>, SqlError> {
        match self.catalog {
            Some(catalog) => catalog.visit_named_composite_fields(name, visit),
            None => Ok(None),
        }
    }
}

/// A reference to a lookup is itself a lookup, so `&dyn ColumnLookup` can be
/// passed to the generic `eval`/`where_passes` helpers.
impl<'a, T: ColumnLookup<'a> + ?Sized> ColumnLookup<'a> for &T {
    fn outer_aggregate(&self, call: *const Expr<'_>) -> Option<Datum<'a>> {
        (**self).outer_aggregate(call)
    }

    fn enclosing_past(
        &self,
        qualifier: Option<&str>,
        name: &str,
        levels: u32,
    ) -> Result<Option<&dyn ColumnLookup<'a>>, SqlError> {
        (**self).enclosing_past(qualifier, name, levels)
    }

    fn suggest_columns(
        &self,
        suggestion: &mut crate::sql::column_suggestion::ColumnSuggestion<'_>,
    ) {
        (**self).suggest_columns(suggestion);
    }

    fn statement_subqueries(&self) -> StatementScope<'_, 'a> {
        (**self).statement_subqueries()
    }

    fn check_unassigned_row_field(
        &self,
        qualifier: &str,
        name: &str,
        catalog: Option<&dyn CatalogAccess>,
        arena: &'a Arena,
    ) -> Result<(), SqlError> {
        (**self).check_unassigned_row_field(qualifier, name, catalog, arena)
    }

    fn procedural_variable(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::sql::guc::VariableConflict> {
        (**self).procedural_variable(qualifier, name)
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        (**self).column_type_mod(qualifier, name)
    }
    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        (**self).resolve_column_type(qualifier, name)
    }

    fn resolve_column_type_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        (**self).resolve_column_type_unsuggested(qualifier, name)
    }

    fn lookup_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<Datum<'a>, SqlError> {
        (**self).lookup_unsuggested(qualifier, name)
    }

    fn is_empty_scope(&self) -> bool {
        (**self).is_empty_scope()
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        (**self).lookup(qualifier, name)
    }

    fn recursive_state(&self, qualifier: &str, index: usize) -> Result<Datum<'a>, SqlError> {
        (**self).recursive_state(qualifier, index)
    }

    fn whole_row_present(&self, table: &str) -> Result<bool, SqlError> {
        (**self).whole_row_present(table)
    }

    fn whole_row_field_metadata(
        &self,
        table: &str,
        index: usize,
        catalog: Option<&dyn CatalogAccess>,
    ) -> Option<(StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        (**self).whole_row_field_metadata(table, index, catalog)
    }

    fn whole_row_fields(
        &self,
        table: &str,
        arena: &'a Arena,
    ) -> Result<Option<&'a [super::types::RecordField<'a>]>, SqlError> {
        (**self).whole_row_fields(table, arena)
    }

    fn whole_row_expansion_fields(
        &self,
        table: &str,
        arena: &'a Arena,
    ) -> Result<&'a [super::types::RecordField<'a>], SqlError> {
        (**self).whole_row_expansion_fields(table, arena)
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        (**self).col_type(qualifier, name)
    }

    fn column_type_oid(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        (**self).column_type_oid(qualifier, name)
    }

    fn row_variable(&self, name: &str) -> Option<RowVariable> {
        (**self).row_variable(name)
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> crate::sql::ast::Collation {
        (**self).collation(qualifier, name)
    }

    fn whole_row_is_scalar(&self, table: &str) -> bool {
        (**self).whole_row_is_scalar(table)
    }

    fn whole_row_type(&self, table: &str) -> Option<ColType> {
        (**self).whole_row_type(table)
    }

    fn whole_row_relation(&self, table: &str) -> Option<(&str, &str)> {
        (**self).whole_row_relation(table)
    }

    fn column_identity(&self, qualifier: Option<&str>, name: &str) -> Option<(u32, u32)> {
        (**self).column_identity(qualifier, name)
    }

    fn column_user_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::storage::UserTypeName> {
        (**self).column_user_type(qualifier, name)
    }
}

/// Whether a qualifier answers to one concrete table: its bare name, or the
/// composed `schema.table` a three-part reference resolves through.
pub fn qualifier_answers_single(def: crate::storage::RelationDefinition<'_>, q: &str) -> bool {
    match q.split_once('.') {
        None => q == def.name.as_str(),
        Some((schema, table)) => schema == def.schema.as_str() && table == def.name.as_str(),
    }
}

/// A DML correlation name replaces its target relation name everywhere that
/// statement can name the target.
pub fn qualifier_answers_target(
    def: crate::storage::RelationDefinition<'_>,
    alias: Option<&str>,
    q: &str,
) -> bool {
    match alias {
        Some(alias) => alias.eq_ignore_ascii_case(q),
        None => qualifier_answers_single(def, q),
    }
}

/// PostgreSQL's error for `qualifier`, which names no source of a DML
/// statement whose only source is its target: the target's own name hidden
/// by `alias` is out of reach, with a hint naming the alias.
pub(crate) fn unknown_target_qualifier(
    def: crate::storage::RelationDefinition<'_>,
    alias: Option<&str>,
    qualifier: &str,
) -> SqlError {
    match alias {
        Some(alias) if qualifier_answers_single(def, qualifier) => {
            crate::sql::error_position::with_computed_hint(
                sql_err!(
                    sqlstate::UNDEFINED_TABLE,
                    "invalid reference to FROM-clause entry for table \"{}\"",
                    qualifier
                ),
                format_args!(
                    "Perhaps you meant to reference the table alias \"{}\".",
                    alias
                ),
            )
        }
        _ => sql_err!(
            sqlstate::UNDEFINED_TABLE,
            "missing FROM-clause entry for table \"{}\"",
            qualifier
        ),
    }
}

pub struct NoColumns;

/// The column lookup a parameter reference skips when its variable wins: it
/// reads as no column of that name, so the parameter branch answers.
pub(crate) fn parameter_wins() -> SqlError {
    sql_err!(
        sqlstate::UNDEFINED_COLUMN,
        "a PL/pgSQL variable takes precedence over the column"
    )
}

/// Which meaning a name has when a relation in front of `outer` has a column
/// of that name and a PL/pgSQL variable in `outer` may share it, as
/// PostgreSQL's `plpgsql.variable_conflict` decides: Ok(true) for the column,
/// Ok(false) for the variable, and PostgreSQL's ambiguity error otherwise.
pub(crate) fn column_precedes_variable(
    outer: Option<&dyn ColumnLookup<'_>>,
    qualifier: Option<&str>,
    name: &str,
) -> Result<bool, SqlError> {
    use crate::sql::guc::VariableConflict;
    match outer.and_then(|outer| outer.procedural_variable(qualifier, name)) {
        None | Some(VariableConflict::UseColumn) => Ok(true),
        Some(VariableConflict::UseVariable) => Ok(false),
        Some(VariableConflict::Error) => Err(ambiguous_procedural_reference(qualifier, name)),
    }
}

/// [`column_precedes_variable`] for a lookup that cannot report an error:
/// an ambiguous name reads as the column, and the lookup that reports errors
/// for the same reference raises the ambiguity.
pub(crate) fn column_precedes_variable_quietly(
    outer: Option<&dyn ColumnLookup<'_>>,
    qualifier: Option<&str>,
    name: &str,
) -> bool {
    outer.and_then(|outer| outer.procedural_variable(qualifier, name))
        != Some(crate::sql::guc::VariableConflict::UseVariable)
}

/// PostgreSQL's report of a name that is both a PL/pgSQL variable and a
/// column, positioned at the reference.
pub(crate) fn ambiguous_procedural_reference(qualifier: Option<&str>, name: &str) -> SqlError {
    stash_diagnostic(
        Some(crate::sql::eval::DiagnosticText::copy(
            "It could refer to either a PL/pgSQL variable or a table column.",
        )),
        None,
    );
    crate::sql::error_position::column_reference(
        sql_err!(
            sqlstate::AMBIGUOUS_COLUMN,
            "column reference \"{}{}{}\" is ambiguous",
            qualifier.unwrap_or(""),
            if qualifier.is_some() { "." } else { "" },
            name
        ),
        qualifier,
        name,
    )
}

pub(crate) fn empty_scope_column_error(qualifier: Option<&str>, name: &str) -> SqlError {
    let error = match qualifier {
        Some(table) => sql_err!(
            sqlstate::UNDEFINED_TABLE,
            "missing FROM-clause entry for table \"{}\"",
            table
        ),
        None => sql_err!(
            sqlstate::UNDEFINED_COLUMN,
            "column \"{}\" does not exist",
            name
        ),
    };
    crate::sql::error_position::column_reference(error, qualifier, name)
}

impl<'a> ColumnLookup<'a> for NoColumns {
    fn is_empty_scope(&self) -> bool {
        true
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        Err(empty_scope_column_error(qualifier, name))
    }
}

/// No bound parameters (simple queries).
pub const NO_PARAMS: &[Datum<'static>] = &[];

/// Values injected into evaluation by the grouping/aggregation machinery
/// and by pre-evaluated subqueries, matched by AST equality (group keys)
/// or node identity (aggregates, subqueries).
#[derive(Clone, Copy)]
pub struct EvalHooks<'h, 'a> {
    /// Grouping expressions, this group's key values, and the active set.
    pub group: Option<(&'h [&'h Expr<'h>], &'h [Datum<'a>], GroupingSet<'h>)>,
    /// (aggregate-call nodes by address, this group's results).
    pub aggs: Option<(&'h [*const Expr<'h>], &'h [Datum<'a>])>,
    /// (subquery nodes by address, their pre-evaluated results).
    pub subs: Option<&'h SubqueryValues<'h, 'a>>,
    /// Executes a reached subquery when this context has no prepared value.
    pub subquery_executor: Option<&'h dyn SubqueryExecution>,
    /// (window-function call nodes by address, the current row's values).
    pub windows: Option<(&'h [*const Expr<'h>], &'h [Datum<'a>])>,
    /// Resolves catalog OIDs to reconstructed definition text for
    /// `pg_get_indexdef` (psql `\d`). A trait object so evaluation stays
    /// decoupled from `Storage`; `None` outside catalog-backed queries. Its
    /// generic method keeps `EvalHooks` variance unchanged.
    pub catalog: Option<&'h dyn CatalogAccess>,
    /// The current 1-based expansion index of a set-returning function
    /// (`_pg_expandarray`) in the projection; `None` outside such expansion.
    pub srf_index: Option<usize>,
    /// Materialized catalog SRFs keyed by their expression node. Built-in SRFs
    /// compute by index; SQL routines retain their one execution here.
    pub project_sets: Option<&'h [ProjectSetValue<'a>]>,
    /// Sequence side-effects for `nextval`/`currval`/`lastval`/`setval`. `None`
    /// in contexts where a sequence function cannot appear (catalog synthesis,
    /// constraint checks); the volatile functions error `0A000`-style if called
    /// without it. A trait object with interior mutability so evaluation stays
    /// `&`-only while advancing the generator.
    pub sequences: Option<&'h dyn SequenceAccess>,
    /// Action selected for a MERGE `RETURNING` row.
    pub merge_action: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub struct ProjectSetValue<'a> {
    pub node: Option<&'a Expr<'a>>,
    pub values: &'a [Datum<'a>],
    /// Nested project-set levels select their input independently of the
    /// outer level currently being expanded.
    pub fixed_index: Option<usize>,
}

#[derive(Clone, Copy)]
pub enum SequenceReference<'a> {
    Name(&'a str),
    Oid(u32),
}

impl core::fmt::Display for SequenceReference<'_> {
    fn fmt(&self, output: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Name(name) => output.write_str(name),
            Self::Oid(oid) => core::fmt::Display::fmt(oid, output),
        }
    }
}

/// The side-effecting sequence functions, abstracted so `eval` need not depend
/// on `Storage`. The implementor advances/reads generators (through `Cell`
/// interior mutability) and the session's `currval`/`lastval` state.
pub trait SequenceAccess {
    fn nextval(&self, name: SequenceReference<'_>) -> Result<i64, SqlError>;
    fn currval(&self, name: SequenceReference<'_>) -> Result<i64, SqlError>;
    fn lastval(&self) -> Result<i64, SqlError>;
    fn setval(
        &self,
        name: SequenceReference<'_>,
        value: i64,
        is_called: bool,
    ) -> Result<i64, SqlError>;

    /// False for a dry run that previews values without consuming them.
    fn has_effects(&self) -> bool {
        true
    }
}

/// Reconstructs catalog definition text (index / constraint DDL) that psql's
/// `\d` obtains through functions like `pg_get_indexdef`. Implemented over
/// `Storage`; abstract here so `eval` need not depend on the catalog.
#[derive(Clone, Copy)]
pub enum DescriptionTarget<'a> {
    Local {
        catalog: Option<&'a str>,
        column: i32,
    },
    Shared {
        catalog: &'a str,
    },
}

/// Parser-created SQL expressions are syntax, not namespace-resolved routines.
pub(crate) fn is_sql_syntax_call(expression: &Expr<'_>) -> bool {
    matches!(
        expression,
        Expr::Call {
            kind: super::ast::CallKind::SqlSyntax,
            ..
        }
    )
}

/// The type modifier PostgreSQL's `exprTypmod` gives an expression: a
/// column's declared modifier, a cast's target modifier, otherwise none.
pub(crate) fn expression_type_mod<'v>(expression: &Expr<'_>, row: &dyn ColumnLookup<'v>) -> i32 {
    match expression {
        Expr::Column { qualifier, name } => row.column_type_mod(*qualifier, name),
        Expr::Cast { type_mod, .. } | Expr::BoundLiteral { type_mod, .. } => *type_mod,
        Expr::Collate { operand, .. } => expression_type_mod(operand, row),
        _ => -1,
    }
}

pub(crate) fn sql_syntax_call_name(name: &str) -> bool {
    matches!(
        name,
        "coalesce"
            | "greatest"
            | "least"
            | "nullif"
            | "row"
            | "grouping"
            | "json_scalar"
            | "xmlconcat"
            | "merge_action"
            | "current_date"
            | "current_timestamp"
            | "current_time"
            | "localtimestamp"
            | "localtime"
            | "current_user"
            | "current_role"
            | "session_user"
            | "user"
            | "current_catalog"
            | "current_schema"
            | "similar to"
            | "overlaps periods"
            | "rows not distinct"
            | "__is_json_scalar"
            | "__is_json_array"
            | "__is_json_object"
            | "__is_json_value"
            | "__is_json_scalar_unique"
            | "__is_json_array_unique"
            | "__is_json_object_unique"
            | "__is_json_value_unique"
            | "__xmlparse_document"
            | "__xmlparse_content"
            | "__xmlserialize"
            | "__xmlelement"
            | "__xmlforest"
            | "__xmlpi"
            | "__xmlroot"
            | "__xmlexists"
            | "__json_unique"
            | "__json"
            | "__json_format"
            | "__json_array_absent_json"
            | "__json_array_absent_jsonb"
            | "__json_array_absent_text"
            | "__json_array_absent_bytea"
            | "__json_array_null_json"
            | "__json_array_null_jsonb"
            | "__json_array_null_text"
            | "__json_array_null_bytea"
            | "__json_object_unique_json"
            | "__json_object_unique_jsonb"
            | "__json_object_unique_text"
            | "__json_object_unique_bytea"
            | "__json_object_json"
            | "__json_object_jsonb"
            | "__json_object_text"
            | "__json_object_bytea"
            | "__json_serialize_bytea"
            | "__json_serialize_text"
            | "__json_fit_varchar"
            | "__json_fit_bpchar"
            | "__json_exists_true"
            | "__json_exists_unknown"
            | "__json_exists_error"
            | "__json_exists_false"
            | "__json_value"
            | "__json_query_json"
            | "__json_query_jsonb"
            | "__json_query_text"
            | "__json_query_bytea"
            | "__json_arrayagg_absent_json"
            | "__json_arrayagg_null_json"
            | "__json_arrayagg_absent_jsonb"
            | "__json_arrayagg_null_jsonb"
            | "__json_objectagg_null_json"
            | "__json_objectagg_absent_json"
            | "__json_objectagg_null_unique_json"
            | "__json_objectagg_absent_unique_json"
            | "__json_objectagg_null_jsonb"
            | "__json_objectagg_absent_jsonb"
            | "__json_objectagg_null_unique_jsonb"
            | "__json_objectagg_absent_unique_jsonb"
            | "__json_table_passing"
            | "__xml_namespaces"
            | "__xml_table_ordinality"
            | "__xml_table_column"
            | "__xml_table_columns"
            | "__json_record_column"
            | "__json_record_columns"
            | "__json_table_columns"
            | "__json_table_nested"
            | "__json_table_ordinality"
            | "__json_table_exists"
            | "__json_table_value"
            | "__jsonb_subscript_set"
            | "__array_subscript_set"
            | "__assign_path"
    )
}

/// A callee chosen before evaluating its inputs. Stored functions keep their
/// catalog identity and named/variadic input mapping through argument effects.
#[derive(Clone, Copy)]
pub enum RoutineCallTarget<'name> {
    Builtin {
        oid: i32,
        schema: &'static str,
    },
    Stored {
        oid: i32,
        argument_mapping: [u8; crate::storage::MAX_ROUTINE_ARGUMENTS],
        variadic: bool,
        /// Null-input behavior selected when the enclosing query was bound.
        bound_strict: Option<bool>,
    },
    Operator {
        schema: Option<&'name str>,
        name: &'name str,
    },
}

/// Component privileges belong to the aggregate owner; its function body still
/// executes with the query caller's identity unless SECURITY DEFINER applies.
#[derive(Clone, Copy)]
pub enum RoutineCallAccess {
    Caller,
    Aggregate(i32),
}

pub trait CatalogAccess {
    /// Runs a data change's subquery as of its `command`, so it does not see
    /// the rows the statement wrote before (see [`DeferredRunner::AsOf`]).
    #[expect(
        clippy::too_many_arguments,
        reason = "a subquery run's evaluation context"
    )]
    fn data_change_subquery<'a>(
        &self,
        _txid: u32,
        _command: u32,
        _expression: &Expr<'a>,
        _arena: &'a Arena,
        _params: &[Datum<'a>],
        _outer: &dyn ColumnLookup<'a>,
        _sequences: Option<&dyn SequenceAccess>,
    ) -> Result<SubqueryResult<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a data change's subquery was evaluated without its storage"
        ))
    }

    /// The row type of the stored table or view `schema.name`.
    fn relation_row_type(
        &self,
        _schema: &str,
        _name: &str,
    ) -> Option<crate::storage::TypeCreation> {
        None
    }

    fn validate_enum_input_literal(&self, _text: &str, _target_oid: i32) -> Result<(), SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "enum input validation requires a catalog"
        ))
    }

    /// Runs a built-in type's input routine on an UNKNOWN literal
    /// during analysis. A scope without a catalog leaves the check to the
    /// evaluation that converts the literal.
    fn validate_literal_input(&self, _text: &str, _target_oid: i32) -> Result<(), SqlError> {
        Ok(())
    }

    /// [`Self::validate_literal_input`] for the UNKNOWN literals
    /// a selected routine call passes.
    fn validate_call_literal_inputs(
        &self,
        _selection: RoutineCallSelection,
        _args: &[&super::ast::Expr<'_>],
        _argument_names: &[Option<&str>],
        _variadic: bool,
    ) -> Result<(), SqlError> {
        Ok(())
    }

    fn validate_explicit_cast(
        &self,
        source: i32,
        _target_oid: i32,
        target: ColType,
    ) -> Result<(), SqlError> {
        validate_catalog_reference_cast(source, target)
    }

    /// PostgreSQL's `inline_function` for `call`, a routine call whose
    /// arguments are folded, typed by `columns`; `active` names the
    /// functions whose inlined bodies enclose it.
    fn inline_sql_function<'a>(
        &self,
        _call: &'a Expr<'a>,
        _columns: &dyn crate::sql::exec::ColTypeResolver,
        _active: &dyn Fn(i32) -> bool,
        _arena: &'a Arena,
    ) -> Result<Inlining<'a>, SqlError> {
        Ok(Inlining::Kept)
    }

    fn current_backend_pid(&self) -> Result<i32, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "backend identity access is unavailable"
        ))
    }
    fn blocking_backend_pids(&self, _backend_pid: i32, _output: &mut [i32]) -> usize {
        0
    }
    fn blocking_backend_pid_count(&self, _backend_pid: i32) -> usize {
        0
    }
    fn signal_backend(&self, _backend_pid: i32, _terminate: bool) -> Result<bool, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "backend signaling is unavailable"
        ))
    }
    /// `pg_log_backend_memory_contexts`: logs the memory contexts of a
    /// server process and reports whether `backend_pid` named one.
    fn log_backend_memory_contexts(&self, _backend_pid: i32) -> Result<bool, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "backend signaling is unavailable"
        ))
    }
    fn listening_channel_count(&self) -> usize {
        0
    }
    /// Rows of `pg_available_extensions()` (or, with `versions`,
    /// `pg_available_extension_versions()`).
    fn available_extension_rows<'a>(
        &self,
        _versions: bool,
        _arena: &'a crate::mem::arena::Arena,
    ) -> Result<&'a [&'a [Datum<'a>]], SqlError> {
        Ok(&[])
    }
    fn listening_channel_at(&self, _index: usize) -> Option<crate::sql::notify::Channel> {
        None
    }
    fn acquire_advisory_lock(
        &self,
        _class_id: u32,
        _object_id: u32,
        _object_sub_id: i16,
        _shared: bool,
        _transaction_scope: bool,
        _try_only: bool,
    ) -> Result<bool, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "advisory locks are unavailable"
        ))
    }
    fn unlock_all_advisory_locks(&self) -> Result<(), SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "advisory locks are unavailable"
        ))
    }
    /// Returns this session's top-level transaction identity. `assign` mirrors
    /// PostgreSQL's distinction between assigning an identity and merely
    /// observing one that was already assigned.
    fn current_transaction_id(&self, _assign: bool) -> Result<Option<u64>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "transaction identity access is unavailable"
        ))
    }
    fn brin_summarize_new_values(&self, _index_oid: i32) -> Result<i32, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "BRIN maintenance access is unavailable"
        ))
    }
    fn brin_summarize_range(&self, _index_oid: i32, _block: u64) -> Result<i32, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "BRIN maintenance access is unavailable"
        ))
    }
    fn brin_desummarize_range(&self, _index_oid: i32, _block: u64) -> Result<(), SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "BRIN maintenance access is unavailable"
        ))
    }
    fn current_transaction_snapshot<'a>(
        &self,
        _arena: &'a Arena,
    ) -> Result<crate::sql::snapshot::Snapshot<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "transaction snapshot access is unavailable"
        ))
    }
    fn transaction_status(&self, _transaction_id: u64) -> Result<Option<&'static str>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "transaction status access is unavailable"
        ))
    }
    fn transaction_id_age(&self, _transaction_id: u32) -> Result<i32, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "transaction identity access is unavailable"
        ))
    }
    fn replica_identity_index_oid(&self, _relation_oid: i32) -> Option<i32> {
        None
    }
    /// Resolves a transaction-visible collation name to its stable identity.
    fn resolve_collation(&self, _schema: Option<&str>, _name: &str) -> Option<Collation> {
        None
    }
    /// The error for a collation name [`Self::resolve_collation`] did not find.
    fn collation_miss(&self, schema: Option<&str>, name: &str) -> SqlError {
        collation_not_found(schema, name)
    }
    /// Resolve PostgreSQL's identifier syntax used by `regcollation` input.
    fn collation_oid(&self, _name: &str) -> Option<i32> {
        None
    }
    /// Render a collation OID using the current search path.
    fn collation_name<'a>(
        &self,
        _oid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// Resolves a transaction-visible text-search configuration to its stable
    /// `regconfig` identity.
    fn resolve_text_search_configuration(&self, _schema: Option<&str>, _name: &str) -> Option<i32> {
        None
    }
    /// Returns the transaction-visible display name of a text-search
    /// configuration identity.
    fn text_search_configuration_name(&self, _oid: i32) -> Option<crate::util::StackStr<128>> {
        None
    }
    fn resolve_text_search_dictionary(&self, _schema: Option<&str>, _name: &str) -> Option<i32> {
        None
    }
    fn text_search_dictionary_name(&self, _oid: i32) -> Option<crate::util::StackStr<128>> {
        None
    }
    fn lexize_text_search_dictionary<'a>(
        &self,
        _dictionary_oid: i32,
        _token: &str,
        _arena: &'a Arena,
    ) -> Result<super::full_text::TextSearchLexeme<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "text-search catalog access is unavailable"
        ))
    }
    fn rewrite_text_search_query<'a>(
        &self,
        _source: &str,
        _query: &str,
        _arena: &'a Arena,
    ) -> Result<&'a str, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "text-search rewrite query execution is unavailable"
        ))
    }
    /// Applies the parser token mapping and its ordered dictionary chain.
    fn normalize_text_search_token<'a>(
        &self,
        _configuration_oid: i32,
        _token_type: u8,
        _token: &str,
        _arena: &'a Arena,
    ) -> Result<super::full_text::TextSearchLexeme<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "text-search catalog access is unavailable"
        ))
    }
    fn materialize_enum<'a>(
        &self,
        value: Datum<'a>,
        _arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "enum catalog access is unavailable: {}",
            value
        ))
    }

    fn enum_member_identity(
        &self,
        _slot: crate::storage::TypeCreation,
        _label: &str,
    ) -> Result<Option<super::types::EnumMemberId>, SqlError> {
        Ok(None)
    }

    /// Materializes a durable named-composite row value into its catalog field
    /// layout. The default is a loud capability error: raw composite text is
    /// never treated as an anonymous record.
    fn materialize_composite<'a>(
        &self,
        _slot: crate::storage::TypeCreation,
        _physical_fields: u16,
        _text: &'a str,
        _arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "named composite catalog access is unavailable"
        ))
    }
    /// The physical attribute index of the active field `name` of the named
    /// composite `slot`, and the field's own named composite type when it
    /// has one; `None` when it has no such field.
    fn composite_field(
        &self,
        _slot: crate::storage::TypeCreation,
        _name: &str,
    ) -> Result<Option<(usize, Option<crate::storage::TypeCreation>)>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "named composite catalog access is unavailable"
        ))
    }
    /// The fields a stored composite keeps by physical attribute, dropped
    /// attributes included, for sizing the datum.
    fn stored_composite_fields<'a>(
        &self,
        _slot: crate::storage::TypeCreation,
        _physical_fields: u16,
        _text: &'a str,
        _arena: &'a Arena,
    ) -> Result<&'a [super::types::RecordField<'a>], SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "named composite catalog access is unavailable"
        ))
    }
    /// Normalizes one named-composite array member into its durable scalar
    /// representation before the array codec sees it.
    fn composite_array_element<'a>(
        &self,
        _value: Datum<'a>,
        _slot: crate::storage::TypeCreation,
        _arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "named composite catalog access is unavailable"
        ))
    }
    /// Produces the declared fields of a null named-composite value. `None`
    /// means the OID is not a visible named composite.
    fn null_composite_fields<'a>(
        &self,
        _type_oid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<&'a [super::types::RecordField<'a>]>, SqlError> {
        Ok(None)
    }

    fn visit_composite_fields(
        &self,
        _creation: Option<crate::storage::TypeCreation>,
        _visit: &mut dyn FnMut(&str, crate::sql::exec::StaticTypeMeta),
    ) -> Option<usize> {
        None
    }

    fn visit_named_composite_fields(
        &self,
        _name: &str,
        _visit: &mut dyn FnMut(&str, crate::sql::exec::StaticTypeMeta),
    ) -> Result<Option<usize>, SqlError> {
        Ok(None)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "record fields require the explicit bound call contract and field index"
    )]
    fn routine_record_field(
        &self,
        _name: &str,
        _kind: crate::sql::ast::CallKind,
        _bound_oid: Option<i32>,
        _argument_names: &[Option<&str>],
        _variadic: bool,
        _arguments: &[i32],
        _index: usize,
    ) -> Option<(crate::util::StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        None
    }
    /// Resolves a named composite or a domain over one to the composite OID
    /// that defines its physical fields.
    fn composite_base_type_oid(&self, type_oid: i32) -> Option<i32> {
        matches!(ColType::from_oid(type_oid), Some(ColType::Composite(_))).then_some(type_oid)
    }
    /// Declared modifiers for all active row fields, in their declared order.
    fn composite_field_type_mods<'a>(
        &self,
        _type_oid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<&'a [i32]>, SqlError> {
        Ok(None)
    }
    /// Whether a SQL type name resolves to a named composite. SQL/JSON query
    /// conversion must preserve an object/array value for composites instead
    /// of first reducing it to scalar text as domains and enums require.
    fn is_composite_type_name(&self, _type_name: &str) -> bool {
        false
    }
    /// Orders values holding stored named composites (see
    /// [`operators::needs_catalog_order`]); their fields come from the
    /// catalog.
    /// The row type OID of the table in `slot`, as a row variable declares it.
    fn table_row_type_oid(&self, _slot: usize) -> Option<i32> {
        None
    }
    fn compare_stored(
        &self,
        _collation: Collation,
        _left: &Datum<'_>,
        _right: &Datum<'_>,
    ) -> Result<core::cmp::Ordering, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "named composite catalog access is unavailable"
        ))
    }
    /// Compares text with a resolved database collation. A query executor must
    /// supply this for the database default; an evaluator without a catalog
    /// cannot silently substitute a process-global locale.
    fn compare_text(
        &self,
        _collation: Collation,
        _left: &str,
        _right: &str,
    ) -> Result<core::cmp::Ordering, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "database collation comparator is unavailable"
        ))
    }

    /// Whether this collation selects PostgreSQL's full Unicode case maps.
    /// Catalog identities need the concrete catalog adapter; treating an
    /// unknown copied collation as C casing would silently change results.
    fn uses_full_unicode_case_mapping(&self, collation: Collation) -> Result<bool, SqlError> {
        match collation {
            Collation::PgUnicodeFast => Ok(true),
            Collation::Catalog(_) => Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "catalog collation casing is unavailable"
            )),
            _ => Ok(false),
        }
    }

    fn convert_encoding<'a>(
        &self,
        _source: crate::storage::PgEncoding,
        _destination: crate::storage::PgEncoding,
        _input: &[u8],
        _arena: &'a Arena,
    ) -> Result<&'a [u8], SqlError> {
        Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "encoding conversion catalog is unavailable"
        ))
    }
    /// Resolve without running arguments. A missing overload must not consume
    /// input effects before another dispatch path or an undefined-function error.
    fn has_routine_candidate(&self, _name: &str, _arity: usize) -> bool {
        false
    }

    fn resolve_routine_call<'name>(
        &self,
        _name: &'name str,
        _kind: super::ast::CallKind,
        _bound_oid: Option<i32>,
        _argument_names: &[Option<&str>],
        _variadic: bool,
        _argument_type_oids: &[i32],
    ) -> Result<Option<RoutineCallTarget<'name>>, SqlError> {
        Ok(None)
    }

    fn routine_evaluation(
        &self,
        _name: &str,
        _kind: super::ast::CallKind,
        _bound_oid: Option<i32>,
        _argument_names: &[Option<&str>],
        _variadic: bool,
        _argument_type_oids: &[i32],
    ) -> Result<Option<ExpressionEvaluation>, SqlError> {
        Ok(None)
    }

    fn operator_evaluation(
        &self,
        _schema: Option<&str>,
        _name: &str,
        _argument_type_oids: &[i32],
    ) -> Result<Option<ExpressionEvaluation>, SqlError> {
        Ok(None)
    }

    /// Calls a stored routine or catalog operator.
    fn call_routine<'a>(
        &self,
        _target: RoutineCallTarget<'_>,
        _arguments: &[&'a Expr<'a>],
        _argument_type_oids: &[i32],
        _argument_collation: &dyn Fn(&'a Expr<'a>) -> Result<Option<DerivedCollation>, SqlError>,
        _evaluate: &mut dyn FnMut(&'a Expr<'a>) -> Result<Datum<'a>, SqlError>,
        _arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "resolved routine execution is unavailable"
        ))
    }
    /// Executes a support function already bound to a durable catalog object.
    /// Aggregate and JSON conversion definitions use this boundary so a later
    /// rename cannot turn a validated dependency into an unresolved text lookup.
    fn call_routine_oid<'a>(
        &self,
        _oid: i32,
        _arguments: &[Datum<'a>],
        _argument_type_oids: &[i32],
        _input_collation: super::ast::Collation,
        _access: RoutineCallAccess,
        _arena: &'a Arena,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        Ok(None)
    }
    /// JSON's Other category may use a function cast after array/composite
    /// categorization; source_type_oid retains the peeled declaration.
    fn json_serialization_cast(
        &self,
        _type_oid: i32,
    ) -> Result<Option<JsonSerializationCast>, SqlError> {
        Ok(None)
    }

    /// Registered casts expose whether planning may evaluate them.
    fn cast_evaluation(
        &self,
        _source_oid: i32,
        _target_oid: i32,
    ) -> Result<Option<ExpressionEvaluation>, SqlError> {
        Ok(None)
    }
    /// Selects a registered cast or array-element conversion before effects.
    /// `None` means no applicable registered conversion exists in this context.
    fn bind_defined_cast(
        &self,
        _source_oid: i32,
        _target_oid: i32,
        _context: DefinedCastContext,
    ) -> Result<Option<BoundCast>, SqlError> {
        Ok(None)
    }

    /// Runs a selected cast of `value`.
    fn execute_bound_cast<'a>(
        &self,
        _cast: &BoundCast,
        _value: Datum<'a>,
        _target_type_mod: i32,
        _input_collation: super::ast::Collation,
        _arena: &'a Arena,
        _sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<Datum<'a>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "selected cast execution is unavailable"
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "cast execution preserves target type modifier and input collation"
    )]
    fn cast_defined<'a>(
        &self,
        _source_oid: i32,
        _target_oid: i32,
        _target_type_mod: i32,
        _value: Datum<'a>,
        _context: DefinedCastContext,
        _input_collation: super::ast::Collation,
        _arena: &'a Arena,
        _sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        Ok(None)
    }
    /// Whether resolving this unqualified symbol can select a user-defined
    /// operator. Callers use this before asking for static operand identities.
    fn has_operator_candidate(&self, _name: &str) -> bool {
        false
    }
    fn operator_first_argument_type(
        &self,
        _name: &str,
        _left: i32,
        _right: i32,
    ) -> Result<Option<i32>, SqlError> {
        Ok(None)
    }
    /// Executes a search-path-resolved user-defined binary operator. `None`
    /// means the catalog has no matching definition and builtin resolution
    /// continues.
    #[expect(
        clippy::too_many_arguments,
        reason = "operator keeps selected and per-argument collations"
    )]
    fn call_operator<'a>(
        &self,
        _name: &str,
        _arguments: [Datum<'a>; 2],
        _argument_type_oids: [i32; 2],
        _input_collation: super::ast::Collation,
        _argument_collations: [super::ast::Collation; 2],
        _nulls: OperatorNulls,
        _arena: &'a Arena,
    ) -> Result<Option<OperatorEvaluation<'a>>, SqlError> {
        Ok(None)
    }
    /// The declared result identity of a catalog routine. This is separate
    /// from execution because a domain result shares its base datum layout.
    fn subquery_type(
        &self,
        _expression: &Expr<'_>,
        _outer: &dyn ColumnLookup<'_>,
    ) -> Result<Option<i32>, SqlError> {
        Ok(None)
    }

    fn routine_call_selection(
        &self,
        _name: &str,
        _kind: super::ast::CallKind,
        _bound_oid: Option<i32>,
        _argument_names: &[Option<&str>],
        _variadic: bool,
        _arguments: &[i32],
    ) -> Option<RoutineCallSelection> {
        None
    }

    fn routine_result_oid(
        &self,
        _name: &str,
        _kind: crate::sql::ast::CallKind,
        _bound_oid: Option<i32>,
        _argument_names: &[Option<&str>],
        _variadic: bool,
        _argument_type_oids: &[i32],
    ) -> Option<i32> {
        None
    }
    fn sequence_state_by_oid(&self, _oid: i32) -> Option<(i64, bool)> {
        None
    }
    /// `pg_describe_object` text of a `pg_default_acl` row, if it exists.
    fn default_acl_description<'a>(
        &self,
        _oid: i32,
        _arena: &'a crate::mem::arena::Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// `user mapping for ROLE on server SERVER`, PostgreSQL's description of
    /// a visible `pg_user_mapping` OID.
    fn user_mapping_description<'a>(
        &self,
        _oid: i32,
        _arena: &'a crate::mem::arena::Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// The table OID and publication name of a visible `pg_publication_rel`
    /// row.
    fn publication_relation(
        &self,
        _oid: i32,
    ) -> Result<Option<(i32, crate::storage::SqlName)>, SqlError> {
        Ok(None)
    }
    /// The name of a visible database.
    fn database_name_by_oid(&self, _oid: i32) -> Option<crate::storage::SqlName> {
        None
    }
    /// The relation and column a visible `pg_attrdef` OID belongs to.
    fn attribute_default_column(&self, _oid: i32) -> Option<(i32, i32)> {
        None
    }
    /// The source and target types of the cast with this `pg_cast` OID.
    fn cast_type_oids(&self, _oid: i32) -> Option<(i32, i32)> {
        None
    }
    /// Whether this OID names a relation visible to the current query.
    fn relation_is_visible(&self, oid: i32) -> Option<bool>;
    /// Whether this OID names a type visible to the current query.
    fn type_is_visible(&self, oid: i32) -> Option<bool>;
    /// Whether this OID names a function visible to the current query.
    fn function_is_visible(&self, oid: i32) -> Option<bool>;
    fn operator_is_visible(&self, _oid: i32) -> Option<bool> {
        None
    }
    fn operator_class_is_visible(&self, _oid: i32) -> Option<bool> {
        None
    }
    fn operator_family_is_visible(&self, _oid: i32) -> Option<bool> {
        None
    }
    fn conversion_is_visible(&self, _oid: i32) -> Option<bool> {
        None
    }
    fn statistics_object_is_visible(&self, _oid: i32) -> Option<bool> {
        None
    }
    fn text_search_is_visible(
        &self,
        _oid: i32,
        _kind: crate::sql::ast::TextSearchObjectKind,
    ) -> Option<bool> {
        None
    }
    fn catalog_object(
        &self,
        _class_id: i32,
        _object_id: i32,
        _sub_id: i32,
    ) -> Result<crate::sql::event_trigger::EventObject, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "catalog object introspection is unavailable"
        ))
    }
    fn catalog_object_address(
        &self,
        _object_type: &str,
        _names: &[&str],
        _arguments: &[&str],
    ) -> Result<(i32, i32, i32), SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "catalog object address resolution is unavailable"
        ))
    }
    fn serial_sequence_name<'a>(
        &self,
        _table: &str,
        _column: &str,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// The canonical SQL definition for a function OID, if this catalog owns it.
    /// `pg_get_function_sqlbody` of a routine's SQL-standard body.
    fn function_sqlbody<'a>(
        &self,
        _oid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    fn function_def<'a>(&self, _oid: i32, _arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    fn trigger_def<'a>(
        &self,
        _oid: i32,
        _pretty: bool,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    fn function_arguments<'a>(
        &self,
        _oid: i32,
        _identity: bool,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    fn function_result<'a>(
        &self,
        _oid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    fn statistics_columns<'a>(
        &self,
        _oid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    fn statistics_definition<'a>(
        &self,
        _oid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    fn statistics_expressions<'a>(
        &self,
        _oid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        Ok(None)
    }
    /// Whether this OID names a collation visible to the current query.
    fn collation_is_visible(&self, oid: i32) -> Option<bool>;
    fn tablespace_location<'a>(
        &self,
        _oid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// Whether this OID names a relation eligible for a publication.
    fn relation_is_publishable(&self, oid: i32) -> Option<bool>;
    fn current_temporary_namespace_oid(&self) -> i32 {
        0
    }
    fn is_other_temporary_namespace(&self, _oid: i32) -> bool {
        false
    }
    /// The index definition for this OID: `col == 0` gives the whole
    /// `btree (col, ...)` form; `col > 0` gives the name of that 1-based indexed
    /// column. `None` if no such index is known.
    fn index_def<'a>(
        &self,
        oid: i32,
        col: i32,
        pretty: bool,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError>;
    fn expression_def<'a>(
        &self,
        _node: &str,
        _relation: i32,
        _pretty: bool,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "catalog expression deparsing requires catalog access"
        ))
    }
    /// The `FOREIGN KEY (...) REFERENCES ...` definition of the constraint with
    /// this OID, or `None` if no such foreign-key constraint is known.
    fn constraint_def<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError>;
    /// `pg_get_constraintdef` with PostgreSQL's pretty-printing flag.
    fn constraint_def_pretty<'a>(
        &self,
        oid: i32,
        _pretty: bool,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        self.constraint_def(oid, arena)
    }
    /// A relation and its partition ancestors as regclass values, nearest first.
    fn partition_ancestors<'a>(
        &self,
        _relation: i32,
        _arena: &'a Arena,
    ) -> Result<&'a [Datum<'a>], SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "partition ancestry requires catalog access"
        ))
    }
    /// `satisfies_hash_partition` over evaluated key values of `types`.
    fn satisfies_hash_partition(
        &self,
        _oid: i32,
        _modulus: i32,
        _remainder: i32,
        _types: &[i32],
        _values: &[Datum<'_>],
    ) -> Result<bool, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "satisfies_hash_partition requires catalog access"
        ))
    }
    /// A partition's implicit constraint, as `pg_get_partition_constraintdef`.
    fn partition_constraint_def<'a>(
        &self,
        _oid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "partition constraints require catalog access"
        ))
    }
    /// The executable `RANGE|LIST|HASH (...)` clause for a partitioned table.
    fn partition_key_def<'a>(
        &self,
        oid: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError>;
    /// The relation name for an OID, for rendering `oid::regclass`.
    fn relname<'a>(&self, oid: i32, arena: &'a Arena) -> Result<Option<&'a str>, SqlError>;
    /// The OID of the relation named `name`, for `'relname'::regclass`.
    fn reloid(&self, name: &str) -> Result<Option<i32>, SqlError>;
    /// Resolve a role OID to its catalog name.
    fn role_name<'a>(&self, _oid: i32, _arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// Resolve a role name to its catalog OID.
    fn role_oid(&self, _name: &str) -> Option<i32> {
        None
    }
    /// Resolve PostgreSQL identifier spelling supplied to a `regrole` input function.
    fn written_role_oid(&self, name: &str) -> Option<i32> {
        self.role_oid(name)
    }
    fn object_acl<'a>(
        &self,
        _classid: u32,
        _objid: u32,
        _objsubid: i32,
        _arena: &'a Arena,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        Ok(None)
    }
    /// Resolve a namespace OID to its catalog name.
    fn schema_name<'a>(&self, _oid: i32, _arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// Whether the schema written before a type name exists, as
    /// PostgreSQL's `LookupExplicitNamespace` decides (`pg_temp` names the
    /// session's temporary schema once it has one).
    fn type_schema_exists(&self, schema: &str) -> bool;
    /// Resolve a namespace name to its catalog OID.
    fn schema_oid(&self, _name: &str) -> Option<i32> {
        None
    }
    /// Resolve PostgreSQL identifier spelling supplied to a `regnamespace` input function.
    fn written_schema_oid(&self, name: &str) -> Option<i32> {
        self.schema_oid(name)
    }
    /// Resolve a routine OID to its catalog spelling. `signature` selects the
    /// regprocedure spelling with argument types rather than regproc's name.
    fn routine_name<'a>(
        &self,
        _oid: i32,
        _signature: bool,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// Resolve a routine catalog spelling to its OID.
    fn routine_oid(&self, _name: &str, _signature: bool) -> Result<Option<i32>, SqlError> {
        Ok(None)
    }
    /// Resolve an operator OID to its catalog spelling. `signature` selects
    /// regoperator's argument-bearing spelling rather than regoper's name.
    fn operator_name<'a>(
        &self,
        _oid: i32,
        _signature: bool,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// Resolve an operator catalog spelling to its OID.
    fn operator_oid(&self, _name: &str, _signature: bool) -> Result<Option<i32>, SqlError> {
        Ok(None)
    }
    /// PostgreSQL privilege inquiry functions. `None` represents a missing
    /// object or role, for which PostgreSQL returns NULL in the OID forms.
    fn has_table_privilege(
        &self,
        _role: Option<&str>,
        _relation: PrivilegeRelation<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    fn has_column_privilege(
        &self,
        _role: Option<&str>,
        _relation: PrivilegeRelation<'_>,
        _column: PrivilegeColumn<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    fn has_any_column_privilege(
        &self,
        _role: Option<&str>,
        _relation: PrivilegeRelation<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    fn has_sequence_privilege(
        &self,
        _role: Option<&str>,
        _sequence: PrivilegeRelation<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    fn has_schema_privilege(
        &self,
        _role: Option<&str>,
        _schema: PrivilegeObject<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    /// `pg_has_role`: whether `role` (the current role when absent) is a
    /// member of, has the privileges of, or may SET ROLE to `target`.
    fn has_role_privilege(
        &self,
        _role: Option<&str>,
        _target: PrivilegeObject<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    fn has_type_privilege(
        &self,
        _role: Option<&str>,
        _target: PrivilegeObject<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    fn has_language_privilege(
        &self,
        _role: Option<&str>,
        _language: PrivilegeObject<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    fn has_function_privilege(
        &self,
        _role: Option<&str>,
        _function: PrivilegeObject<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    /// Checks the current role's `EXECUTE` privilege on a selected built-in
    /// routine in the current database.
    fn require_builtin_routine_execute(&self, _oid: i32) -> Result<(), SqlError> {
        Ok(())
    }
    /// Whether any built-in routine has a catalog row that can carry a
    /// privilege. Without one every built-in is executable by `PUBLIC`, so
    /// operator and cast evaluation can skip resolving their functions.
    fn builtin_routine_privileges_present(&self) -> bool {
        false
    }
    /// Whether any routine, built-in or user-defined, can deny `EXECUTE`,
    /// so a plan's routine calls must be checked before it runs.
    fn routine_privileges_present(&self) -> bool {
        self.builtin_routine_privileges_present()
    }
    /// Checks the current role's `EXECUTE` privilege on a selected
    /// user-defined routine.
    fn require_stored_routine_execute(&self, _oid: i32) -> Result<(), SqlError> {
        Ok(())
    }
    /// Checks `EXECUTE` on the routines a subquery's plan calls, its outer
    /// references resolving against `outer`. `EXISTS` discards its select
    /// list, so `exists` skips it.
    fn require_subquery_routine_execute<'a>(
        &self,
        _select: &super::ast::Select<'a>,
        _outer: &dyn ColumnLookup<'a>,
        _exists: bool,
    ) -> Result<(), SqlError> {
        Ok(())
    }
    /// The `proisstrict` of a built-in routine in the current database.
    fn builtin_routine_strict(&self, oid: i32) -> Option<bool> {
        super::catalog::builtin_callable_by_oid(oid).map(|routine| routine.catalog.strict)
    }
    fn has_database_privilege(
        &self,
        _role: Option<&str>,
        _database: PrivilegeObject<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }

    fn has_tablespace_privilege(
        &self,
        _role: Option<&str>,
        _tablespace: PrivilegeObject<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    fn has_foreign_data_wrapper_privilege(
        &self,
        _role: Option<&str>,
        _wrapper: PrivilegeObject<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    fn has_server_privilege(
        &self,
        _role: Option<&str>,
        _server: PrivilegeObject<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }
    fn has_largeobject_privilege(
        &self,
        _role: Option<&str>,
        _large_object: PrivilegeObject<'_>,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }

    fn has_parameter_privilege(
        &self,
        _role: Option<&str>,
        _parameter: &str,
        _privileges: &str,
    ) -> Result<Option<bool>, SqlError> {
        Ok(None)
    }

    /// Fails unless the current role may set `parameter` (`set_config`).
    fn authorize_parameter_set(&self, _parameter: &str) -> Result<(), SqlError> {
        Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "parameter privileges require the session catalog"
        ))
    }

    /// The comment text on the object with this OID and column `subid` (0 for
    /// the object itself), or `None`. `catalog_name` selects the owning
    /// catalog (`pg_class`, `pg_namespace`, or `pg_type`). Backs
    /// `obj_description`/`col_description`.
    fn comment<'a>(
        &self,
        target: DescriptionTarget<'_>,
        oid: u32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError>;
    /// SQL spelling of a user-defined type OID without statement allocation.
    fn type_name_fixed(&self, _oid: i32) -> Result<Option<StackStr<260>>, SqlError> {
        Ok(None)
    }

    /// SQL spelling of a user-defined type OID for `format_type`.
    fn type_name<'a>(&self, _oid: i32, _arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// Stored SELECT text of a view or materialized view OID.
    fn view_def<'a>(&self, _oid: i32, _arena: &'a Arena) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// `pg_get_viewdef` with PostgreSQL's pretty-printing flag and wrap column.
    fn view_def_pretty<'a>(
        &self,
        oid: i32,
        _pretty: bool,
        _wrap_column: i32,
        arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        self.view_def(oid, arena)
    }
    fn rule_def<'a>(
        &self,
        _oid: i32,
        _pretty: bool,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// Bytes occupied by the relation's stored row images. Relations without
    /// physical row storage (plain views and catalog-only indexes) report zero.
    fn relation_size(&self, _oid: i32) -> Result<Option<i64>, SqlError> {
        Ok(None)
    }
    /// Total bytes occupied by all stored row images in the current database.
    fn database_size(&self) -> Result<i64, SqlError> {
        Ok(0)
    }
    /// The name of the enum type in catalog `slot`, for `pg_typeof` on an enum
    /// value. `None` if the slot holds no live enum.
    fn enum_name<'a>(
        &self,
        _slot: crate::storage::TypeCreation,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// The sort key of `label` in the enum type at `slot`, resolving a text
    /// literal against an enum in a comparison. `None` if the slot holds no
    /// live enum or the label is not a member.
    fn enum_label_sort(
        &self,
        _slot: crate::storage::TypeCreation,
        _label: &str,
    ) -> Result<Option<f64>, SqlError> {
        Ok(None)
    }
    fn ensure_enum_label_safe(
        &self,
        _slot: crate::storage::TypeCreation,
        _label: &str,
    ) -> Result<(), SqlError> {
        Ok(())
    }
    /// Ordered members of a visible enum, materialized into the statement
    /// arena for `enum_first`/`enum_last`/`enum_range`.
    fn enum_values<'a>(
        &self,
        _slot: crate::storage::TypeCreation,
        _arena: &'a Arena,
    ) -> Result<Option<&'a [Datum<'a>]>, SqlError> {
        Ok(None)
    }
    /// The catalog slot of the (possibly schema-qualified) enum type named
    /// `type_name`, or `None` if no such live enum is visible — used to
    /// resolve `value::enumtype` casts, which base-type name lookup cannot.
    fn enum_creation_of_name(&self, _type_name: &str) -> Option<crate::storage::TypeCreation> {
        None
    }
    /// Casts `value` to a catalog-defined domain, enum, or
    /// its automatically-created array type. `Ok(None)` means the name is not
    /// a visible user-defined type; `Some` contains the fully coerced and
    /// validated value.
    fn cast_user_type<'a>(
        &self,
        _type_name: &str,
        _value: Datum<'a>,
        _coercion: DomainCoercion,
        _arena: &'a Arena,
        _sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        Ok(None)
    }
    /// The base-type conversion of a cast to the domain `type_name` under
    /// `coercion`, without the domain's own rules; `Ok(None)` when the name
    /// is no visible domain.
    fn coerce_domain_base<'a>(
        &self,
        _type_name: &str,
        _value: Datum<'a>,
        _coercion: DomainCoercion,
        _arena: &'a Arena,
    ) -> Result<Option<Datum<'a>>, SqlError> {
        Ok(None)
    }
    /// Canonical visible name of a user-defined scalar or array type spelling.
    fn user_type_name<'a>(
        &self,
        _type_name: &str,
        _arena: &'a Arena,
    ) -> Result<Option<&'a str>, SqlError> {
        Ok(None)
    }
    /// Resolves the exact OID of a visible user-defined scalar or array type.
    fn user_type_oid(&self, _type_name: &str) -> Option<i32> {
        None
    }
    /// The row type, or its array, of the visible information_schema
    /// relation a type name spells.
    fn information_schema_row_type_oid(&self, _type_name: &str) -> Option<i32> {
        None
    }
    /// Resolves the declaration rather than inferring scalar/array identity
    /// from its representation: a scalar domain may itself contain an array.
    fn declared_user_type_oid(
        &self,
        ctype: ColType,
        identity: crate::storage::UserTypeName,
    ) -> Option<i32> {
        self.user_type_identity_oid(identity, matches!(ctype, ColType::Array(_)))
    }
    /// The representation of a visible domain, excluding arrays of domains.
    fn domain_base_type(&self, _type_oid: i32) -> Option<ColType> {
        None
    }
    /// `typcollation` of a visible domain (or its array type).
    fn domain_collation(&self, _type_oid: i32) -> Option<Collation> {
        None
    }
    /// The common element type of one call's `anycompatible` inputs, each
    /// `(is_array, type_oid)`, or `None` when PostgreSQL finds none.
    fn compatible_element_oid(&self, inputs: &[(bool, i32)]) -> Option<i32> {
        crate::storage::builtin_compatible_element_oid(inputs)
    }
    /// PostgreSQL's `select_common_type` over input type OIDs.
    fn select_common_type(&self, inputs: &[i32]) -> Result<i32, crate::storage::CommonTypeFailure> {
        crate::storage::builtin_select_common_type(inputs)
    }
    /// Resolves a durable schema-qualified identity without reparsing it as
    /// SQL text.
    fn user_type_identity_oid(
        &self,
        _identity: crate::storage::UserTypeName,
        _array: bool,
    ) -> Option<i32> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpressionEvaluation {
    Immutable,
    Runtime,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonSerializationCast {
    pub source_type_oid: i32,
    pub function_oid: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefinedCastContext {
    Explicit,
    Assignment,
    Implicit,
}

/// How a domain's base type modifier applies, as PostgreSQL decides it.
/// An input function (`domain_in`, an array's or record's text) passes the
/// modifier to the base type's input, which rejects an over-length value at
/// the literal. A cast applies it afterwards through the type's length
/// coercion function (`coerce_to_domain`), whose failures carry no position:
/// an assignment or implicit coercion rejects an over-length value and an
/// explicit cast truncates it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DomainCoercion {
    Input,
    Assignment,
    Explicit,
}

impl DomainCoercion {
    /// The rule a cast node of `context` applies.
    pub(crate) const fn of_cast(context: super::ast::CastContext) -> Self {
        match context {
            super::ast::CastContext::Explicit => Self::Explicit,
            super::ast::CastContext::Assignment | super::ast::CastContext::Implicit => {
                Self::Assignment
            }
        }
    }
}

/// The catalog cast context a cast node of `context` may use.
const fn defined_cast_context(context: super::ast::CastContext) -> DefinedCastContext {
    match context {
        super::ast::CastContext::Explicit => DefinedCastContext::Explicit,
        super::ast::CastContext::Assignment => DefinedCastContext::Assignment,
        super::ast::CastContext::Implicit => DefinedCastContext::Implicit,
    }
}

/// A selected conversion retains its catalog definition while an array source
/// or an earlier element runs. Execution must not resolve its name again.
#[derive(Clone, Copy)]
pub struct BoundCast {
    pub(crate) source_oid: i32,
    pub(crate) target_oid: i32,
    pub(crate) leaf_source_oid: i32,
    pub(crate) leaf_target_oid: i32,
    pub(crate) definition: crate::storage::CastDef,
    pub(crate) context: DefinedCastContext,
    pub(crate) strict: bool,
    pub(crate) volatility: crate::storage::RoutineVolatility,
    pub(crate) leakproof: bool,
}

#[derive(Clone, Copy)]
pub enum PrivilegeColumn<'a> {
    Name(&'a str),
    Number(i16),
}

#[derive(Clone, Copy)]
pub enum PrivilegeRelation<'a> {
    Name(&'a str),
    Oid(i32),
}

#[derive(Clone, Copy)]
pub enum PrivilegeObject<'a> {
    Name(&'a str),
    Oid(i32),
}

/// A bounded membership source for an `IN (subquery)` result.
///
/// Small/local results use the inline `values` slice on [`SubqueryList`].
/// Durable execution may instead keep the encoded result in an immutable
/// object-backed run and implement this probe by streaming that run. Keeping
/// the seam here prevents the expression evaluator from knowing about block
/// stores, cache tiers, or provider adapters.
pub trait SubqueryListProbe: 'static {
    fn is_empty(&self) -> bool;

    /// Returns `(matched, saw_unknown)`. `value` has already been coerced to
    /// the subquery column's type.
    fn probe<'a>(
        &self,
        value: Datum<'a>,
        columns: QuantifiedColumns<'_>,
        catalog: Option<&dyn CatalogAccess>,
        arena: &'a Arena,
    ) -> Result<(bool, bool), SqlError>;

    fn quantify<'a>(
        &self,
        value: Datum<'a>,
        operator: BinaryOp,
        all: bool,
        columns: QuantifiedColumns<'_>,
        catalog: Option<&dyn CatalogAccess>,
        arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError>;

    /// A copy of this probe in `owner`'s persistent tail, so a list kept for
    /// the rest of the statement outlives the row that ran it.
    fn persist(&self, owner: &Arena)
    -> Result<core::ptr::NonNull<dyn SubqueryListProbe>, SqlError>;
}

/// How a quantified subquery's operand meets each member: a `ROW(...)`
/// operand compares field by field with a multi-column subquery, any other
/// operand compares as one value.
#[derive(Clone, Copy)]
pub struct QuantifiedColumns<'c> {
    pub row_constructor: bool,
    pub collations: &'c [Collation],
}

/// One pre-evaluated `IN (subquery)` result.
#[derive(Clone, Copy)]
pub struct SubqueryList<'a> {
    pub node: *const (),
    pub values: &'a [Datum<'a>],
    /// Statement-arena pointer to a probe whose concrete type is `'static`.
    /// The pointed allocation is valid for the same lifetime as `values`.
    pub probe: Option<core::ptr::NonNull<dyn SubqueryListProbe>>,
    pub saw_null: bool,
    pub witness: Datum<'a>,
    /// Declared types of the compared columns (one per row field). Operator
    /// resolution reads these: a pseudo-type such as `cstring` has no value
    /// witness, and an empty set must still resolve the operator.
    pub column_types: &'a [i32],
    pub collations: &'a [Collation],
}

/// Prepared subquery results, matched by expression-node identity.
pub struct SubqueryValues<'h, 'a> {
    /// Scalar subqueries: (node address, value, type-witness datum — the
    /// result column's type even when the value is NULL, for describes).
    pub scalars: &'h [(*const Expr<'h>, Datum<'a>, Datum<'a>)],
    /// IN-subqueries: (node address, member list, saw a NULL member, a
    /// type-witness datum of the subquery's result column). The witness lets
    /// the operand be coerced to the column type even when the set is empty or
    /// all-NULL, matching PostgreSQL (which type-checks `x IN (...)` regardless
    /// of contents).
    pub lists: &'h [SubqueryList<'a>],
    /// Subqueries run where evaluation reaches them, as PostgreSQL runs a
    /// subplan or an initPlan: those with effects, so their calls, sequence
    /// values and data-modifying `WITH` reads keep PostgreSQL's order, and a
    /// query's uncorrelated scalar subqueries, so an expression no row
    /// reaches never runs its subquery.
    pub deferred: &'h [DeferredSubquery<'h>],
    /// The statement's slots for the uncorrelated subqueries nested in the
    /// queries it runs for each row, and its bindings for the correlated
    /// ones; see [`ColumnLookup::statement_subqueries`].
    pub statement: StatementScope<'h, 'a>,
    /// The correlated scalar and `ARRAY` subqueries analysed once for the
    /// statement, before any outer row.
    pub(crate) bindings: &'a [crate::sql::query::SubqueryBinding<'a>],
    /// Runs the query's correlated subqueries where evaluation reaches them,
    /// against the row the query bound last
    /// ([`crate::sql::query::CorrelatedSubqueries::bind_row`]).
    pub(crate) correlated: Option<&'h crate::sql::query::CorrelatedSubqueries<'h, 'a>>,
}

/// What runs a [`DeferredSubquery`].
#[derive(Clone, Copy)]
pub(crate) enum DeferredRunner<'h> {
    Executor(&'h dyn SubqueryExecution),
    /// A data change's subquery, run as of its `command` through the
    /// evaluating catalog's storage
    /// ([`CatalogAccess::data_change_subquery`]): the statement writes
    /// between evaluations, so the subquery keeps no storage borrow.
    AsOf {
        txid: u32,
        command: u32,
    },
}

/// A subquery run when evaluation first reaches it. An uncorrelated one runs
/// once per statement, like PostgreSQL's initplan, and keeps its value in
/// retained bytes that outlive per-row memory.
#[derive(Clone, Copy)]
pub struct DeferredSubquery<'h> {
    pub(crate) node: *const (),
    pub(crate) origin: *const (),
    pub(crate) executor: DeferredRunner<'h>,
    pub(crate) owner: &'h Arena,
    pub(crate) cache: Option<&'h core::cell::Cell<DeferredSubqueryCache>>,
}

impl<'h> DeferredSubquery<'h> {
    /// The statement slot in `slots` for `node`: the slot made for that very
    /// node, or else the one slot for the same sublink, which `node` copies
    /// after a per-row rewrite. A sublink written twice (a `BETWEEN` operand
    /// is compared twice) has a slot per copy, as PostgreSQL plans one
    /// subquery per copy, so a rewritten copy of it matches none.
    pub(crate) fn find(slots: &[Self], node: &Expr<'_>) -> Option<Self> {
        let address = (node as *const Expr<'_>).cast::<()>();
        if let Some(slot) = slots.iter().find(|slot| core::ptr::eq(slot.node, address)) {
            return Some(*slot);
        }
        let sublink = Sublink::of(node)?;
        let mut same = slots.iter().filter(|slot| {
            // SAFETY: a slot's node is an expression of the statement that
            // owns the slot, which outlives every query that reads it.
            Sublink::of(unsafe { &*slot.node.cast::<Expr<'_>>() }) == Some(sublink)
        });
        let slot = same.next()?;
        same.next().is_none().then_some(Self {
            node: address,
            ..*slot
        })
    }
}

/// Whether `left` and `right` are the same sublink, one perhaps a per-row
/// rewritten copy of the other (see [`Sublink`]).
pub(crate) fn same_sublink(left: &Expr<'_>, right: &Expr<'_>) -> bool {
    core::ptr::eq(
        (left as *const Expr<'_>).cast::<()>(),
        (right as *const Expr<'_>).cast::<()>(),
    ) || Sublink::of(left).is_some_and(|sublink| Sublink::of(right) == Some(sublink))
}

/// Which sublink a subquery expression is. A query rewritten for an outer
/// row (a FROM subquery merged into it, a restriction pushed into one)
/// copies the nodes over the columns it substitutes, so an `IN` whose
/// operand reads a merged column gets a new node each row; the subquery's
/// own `SELECT` reads none of those columns, so the rewrite keeps it, and it
/// names the sublink however often the node around it is copied.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Sublink {
    select: *const crate::sql::ast::Select<'static>,
    kind: SublinkKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SublinkKind {
    Scalar,
    Row(u8),
    Exists,
    Array,
    In { negated: bool },
    Quantified { operator: BinaryOp, all: bool },
}

impl Sublink {
    fn of(node: &Expr<'_>) -> Option<Self> {
        let (select, kind) = match *node {
            Expr::Subquery(select) => (select, SublinkKind::Scalar),
            Expr::RowSubquery { select, arity } => (select, SublinkKind::Row(arity)),
            Expr::Exists(select) => (select, SublinkKind::Exists),
            Expr::ArraySubquery(select) => (select, SublinkKind::Array),
            Expr::InSubquery {
                select, negated, ..
            } => (select, SublinkKind::In { negated }),
            Expr::QuantifiedSubquery {
                select,
                operator,
                all,
                ..
            } => (select, SublinkKind::Quantified { operator, all }),
            _ => return None,
        };
        Some(Self {
            select: (select as *const crate::sql::ast::Select<'_>).cast(),
            kind,
        })
    }
}

/// The statement state a query run again for each row inherits: slots for
/// the uncorrelated subqueries nested in it and bindings for the correlated
/// ones.
#[derive(Clone, Copy, Default)]
pub struct StatementScope<'h, 'a> {
    pub(crate) slots: &'h [DeferredSubquery<'h>],
    pub(crate) bindings: Option<crate::sql::query::NestedBindings<'a>>,
}

impl StatementScope<'_, '_> {
    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty() && self.bindings.is_none()
    }
}

/// A row lookup that also carries the statement's scope for nested
/// subqueries ([`ColumnLookup::statement_subqueries`]) into a query run for
/// that row.
pub(crate) struct StatementSubqueryScope<'r, 'a> {
    pub(crate) row: &'r dyn ColumnLookup<'a>,
    pub(crate) scope: StatementScope<'r, 'a>,
}

impl<'a> StatementSubqueryScope<'_, 'a> {
    /// `row`, carrying `statement` unless it already carries the statement's.
    pub(crate) fn wrap<'r>(
        row: &'r dyn ColumnLookup<'a>,
        statement: StatementScope<'r, 'a>,
        scope: &'r mut Option<StatementSubqueryScope<'r, 'a>>,
    ) -> &'r dyn ColumnLookup<'a> {
        if statement.is_empty() || !row.statement_subqueries().is_empty() {
            return row;
        }
        &*scope.insert(StatementSubqueryScope {
            row,
            scope: statement,
        })
    }
}

impl<'a> ColumnLookup<'a> for StatementSubqueryScope<'_, 'a> {
    fn resolve_column_type_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        self.row.resolve_column_type_unsuggested(qualifier, name)
    }

    fn lookup_unsuggested(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<Datum<'a>, SqlError> {
        self.row.lookup_unsuggested(qualifier, name)
    }

    fn statement_subqueries(&self) -> StatementScope<'_, 'a> {
        self.scope
    }

    fn outer_aggregate(&self, call: *const Expr<'_>) -> Option<Datum<'a>> {
        self.row.outer_aggregate(call)
    }

    fn enclosing_past(
        &self,
        qualifier: Option<&str>,
        name: &str,
        levels: u32,
    ) -> Result<Option<&dyn ColumnLookup<'a>>, SqlError> {
        self.row.enclosing_past(qualifier, name, levels)
    }

    fn check_unassigned_row_field(
        &self,
        qualifier: &str,
        name: &str,
        catalog: Option<&dyn CatalogAccess>,
        arena: &'a Arena,
    ) -> Result<(), SqlError> {
        self.row
            .check_unassigned_row_field(qualifier, name, catalog, arena)
    }

    fn procedural_variable(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::sql::guc::VariableConflict> {
        self.row.procedural_variable(qualifier, name)
    }

    fn column_type_mod(&self, qualifier: Option<&str>, name: &str) -> i32 {
        self.row.column_type_mod(qualifier, name)
    }

    fn resolve_column_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Result<ColType, SqlError> {
        self.row.resolve_column_type(qualifier, name)
    }

    fn is_empty_scope(&self) -> bool {
        self.row.is_empty_scope()
    }

    fn lookup(&self, qualifier: Option<&str>, name: &str) -> Result<Datum<'a>, SqlError> {
        self.row.lookup(qualifier, name)
    }

    fn recursive_state(&self, qualifier: &str, index: usize) -> Result<Datum<'a>, SqlError> {
        self.row.recursive_state(qualifier, index)
    }

    fn whole_row_present(&self, table: &str) -> Result<bool, SqlError> {
        self.row.whole_row_present(table)
    }

    fn whole_row_field_metadata(
        &self,
        table: &str,
        index: usize,
        catalog: Option<&dyn CatalogAccess>,
    ) -> Option<(StackStr<64>, crate::sql::exec::StaticTypeMeta)> {
        self.row.whole_row_field_metadata(table, index, catalog)
    }

    fn whole_row_fields(
        &self,
        table: &str,
        arena: &'a Arena,
    ) -> Result<Option<&'a [super::types::RecordField<'a>]>, SqlError> {
        self.row.whole_row_fields(table, arena)
    }

    fn whole_row_expansion_fields(
        &self,
        table: &str,
        arena: &'a Arena,
    ) -> Result<&'a [super::types::RecordField<'a>], SqlError> {
        self.row.whole_row_expansion_fields(table, arena)
    }

    fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
        self.row.col_type(qualifier, name)
    }

    fn column_type_oid(&self, qualifier: Option<&str>, name: &str) -> Option<i32> {
        self.row.column_type_oid(qualifier, name)
    }

    fn row_variable(&self, name: &str) -> Option<RowVariable> {
        self.row.row_variable(name)
    }

    fn collation(&self, qualifier: Option<&str>, name: &str) -> crate::sql::ast::Collation {
        self.row.collation(qualifier, name)
    }

    fn whole_row_is_scalar(&self, table: &str) -> bool {
        self.row.whole_row_is_scalar(table)
    }

    fn whole_row_type(&self, table: &str) -> Option<ColType> {
        self.row.whole_row_type(table)
    }

    fn whole_row_relation(&self, table: &str) -> Option<(&str, &str)> {
        self.row.whole_row_relation(table)
    }

    fn column_identity(&self, qualifier: Option<&str>, name: &str) -> Option<(u32, u32)> {
        self.row.column_identity(qualifier, name)
    }

    fn column_user_type(
        &self,
        qualifier: Option<&str>,
        name: &str,
    ) -> Option<crate::storage::UserTypeName> {
        self.row.column_user_type(qualifier, name)
    }
}

/// An uncorrelated deferred subquery's saved result in `owner`'s persistent
/// tail, which per-row rewinds and resumed attempts do not reclaim. Raw
/// extents keep the hooks covariant.
#[derive(Clone, Copy, Default)]
pub struct DeferredSubqueryCache {
    saved: Option<SavedSubquery>,
    pub(crate) scanned_rows: ScannedRows,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum ScannedRows {
    #[default]
    Unread,
    Rescan,
    Retained(usize),
    External(usize),
    Sorted(usize),
}

/// Memory and original syntax of an uncorrelated scanned list subquery.
#[derive(Clone, Copy)]
pub struct ScannedList<'h> {
    pub(crate) owner: &'h Arena,
    pub(crate) cache: &'h core::cell::Cell<DeferredSubqueryCache>,
    pub(crate) origin: *const (),
}

#[derive(Clone, Copy)]
enum SavedSubquery {
    /// A scalar, `EXISTS`, `ARRAY` or row subquery: its value and type
    /// witness encoded as one projected row.
    Scalar { encoded: (usize, usize) },
    /// An `IN`, `ANY` or `ALL` list, probed in place: members encoded as
    /// one-column rows, or the external run they were written to. Each
    /// reading row probes the members without decoding the whole list.
    List {
        probe: core::ptr::NonNull<dyn SubqueryListProbe>,
        /// The result column's type witness encoded as one projected row.
        witness: (usize, usize),
        saw_null: bool,
        collations: (usize, usize),
        column_types: (usize, usize),
    },
}

impl<'h> DeferredSubquery<'h> {
    /// Runs the subquery, or reads the value an earlier run kept. A data
    /// change's subquery reads through the storage of `catalog`.
    fn evaluate<'a>(
        &self,
        expression: &Expr<'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        row: &dyn ColumnLookup<'a>,
        hooks: &EvalHooks<'_, 'a>,
    ) -> Result<SubqueryResult<'a>, SqlError> {
        if let Some(saved) = self.cache.and_then(|cache| cache.get().saved) {
            return read_saved_subquery(saved, self.node, arena);
        }
        let run = || match self.executor {
            DeferredRunner::Executor(executor) => {
                executor.evaluate(expression, arena, params, row, hooks.sequences)
            }
            DeferredRunner::AsOf { txid, command } => hooks
                .catalog
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "a data change's subquery was evaluated without its catalog"
                    )
                })?
                .data_change_subquery(
                    txid,
                    command,
                    expression,
                    arena,
                    params,
                    row,
                    hooks.sequences,
                ),
        };
        let result = match self.cache {
            Some(_) => super::query::evaluate_initplan(self.node, run)?,
            None => run()?,
        };
        if let Some(cache) = self.cache {
            cache.set(DeferredSubqueryCache {
                saved: Some(save_subquery_result(&result, self.owner)?),
                ..cache.get()
            });
        }
        Ok(result)
    }
}

fn saved_subquery_full() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "an uncorrelated subquery's value exceeds the statement's memory"
    )
}

/// Encodes `values` as one projected row in `owner`'s persistent tail.
fn keep_projected_row(values: &[Datum<'_>], owner: &Arena) -> Result<(usize, usize), SqlError> {
    let bytes = owner
        .alloc_persistent_slice_with(super::exec::projected_row_len(values)?, |_| 0u8)
        .map_err(|_| saved_subquery_full())?;
    super::exec::encode_projected_into(values, bytes)?;
    Ok((bytes.as_ptr() as usize, bytes.len()))
}

fn keep_slice<T: Copy>(values: &[T], owner: &Arena) -> Result<(usize, usize), SqlError> {
    let kept = owner
        .alloc_persistent_slice_with(values.len(), |index| values[index])
        .map_err(|_| saved_subquery_full())?;
    Ok((kept.as_ptr() as usize, kept.len()))
}

fn save_subquery_result(
    result: &SubqueryResult<'_>,
    owner: &Arena,
) -> Result<SavedSubquery, SqlError> {
    match result {
        SubqueryResult::Scalar { value, witness } => Ok(SavedSubquery::Scalar {
            encoded: keep_projected_row(&[*value, *witness], owner)?,
        }),
        SubqueryResult::List(list) => {
            let probe = match list.probe {
                Some(probe) => {
                    debug_assert!(
                        list.values.is_empty(),
                        "a probed list has no inline members"
                    );
                    // SAFETY: see the lifetime invariant on `SubqueryList::probe`.
                    unsafe { probe.as_ref() }.persist(owner)?
                }
                None => {
                    let mut length = 0usize;
                    for member in list.values {
                        length = length
                            .checked_add(super::exec::projected_row_len(core::slice::from_ref(
                                member,
                            ))?)
                            .ok_or_else(saved_subquery_full)?;
                    }
                    let members = owner
                        .alloc_persistent_slice_with(length, |_| 0u8)
                        .map_err(|_| saved_subquery_full())?;
                    let mut at = 0usize;
                    for member in list.values {
                        at += super::exec::encode_projected_into(
                            core::slice::from_ref(member),
                            &mut members[at..],
                        )?;
                    }
                    let probe = owner
                        .alloc_persistent_slice_with(1, |_| EncodedSubqueryList {
                            members: members.as_ptr(),
                            len: length,
                        })
                        .map_err(|_| saved_subquery_full())?;
                    let probe: &mut dyn SubqueryListProbe = &mut probe[0];
                    core::ptr::NonNull::from(probe)
                }
            };
            Ok(SavedSubquery::List {
                probe,
                witness: keep_projected_row(core::slice::from_ref(&list.witness), owner)?,
                saw_null: list.saw_null,
                collations: keep_slice(list.collations, owner)?,
                column_types: keep_slice(list.column_types, owner)?,
            })
        }
    }
}

fn read_saved_subquery<'a>(
    saved: SavedSubquery,
    node: *const (),
    arena: &'a Arena,
) -> Result<SubqueryResult<'a>, SqlError> {
    // SAFETY (every extent below): it was written into the owner's
    // persistent tail, which outlives every evaluation of the statement or
    // reader that keeps this cache.
    let bytes = |(address, length): (usize, usize)| -> &'a [u8] {
        unsafe { core::slice::from_raw_parts(address as *const u8, length) }
    };
    match saved {
        SavedSubquery::Scalar { encoded } => {
            let encoded = bytes(encoded);
            Ok(SubqueryResult::Scalar {
                value: super::exec::decode_projected_col_record(encoded, 0, arena)?,
                witness: super::exec::decode_projected_col_record(encoded, 1, arena)?,
            })
        }
        SavedSubquery::List {
            probe,
            witness,
            saw_null,
            collations,
            column_types,
        } => Ok(SubqueryResult::List(SubqueryList {
            node,
            values: &[],
            probe: Some(probe),
            saw_null,
            witness: super::exec::decode_projected_col_record(bytes(witness), 0, arena)?,
            column_types: unsafe {
                core::slice::from_raw_parts(column_types.0 as *const i32, column_types.1)
            },
            collations: unsafe {
                core::slice::from_raw_parts(collations.0 as *const Collation, collations.1)
            },
        })),
    }
}

/// A kept `IN`/`ANY`/`ALL` list's members, encoded back to back as
/// one-column projected rows in an arena's persistent tail.
#[derive(Clone, Copy)]
struct EncodedSubqueryList {
    members: *const u8,
    len: usize,
}

impl EncodedSubqueryList {
    fn rows<'s>(&'s self) -> impl FnMut() -> Result<Option<&'s [u8]>, SqlError> + 's {
        // SAFETY: the extent lives in the persistent tail of the arena that
        // owns this probe, which outlives every evaluation reading it.
        let bytes = unsafe { core::slice::from_raw_parts(self.members, self.len) };
        let mut at = 0usize;
        move || {
            if at == bytes.len() {
                return Ok(None);
            }
            let length = super::exec::projected_prefix_len(&bytes[at..], 1);
            let row = &bytes[at..at + length];
            at += length;
            Ok(Some(row))
        }
    }
}

impl SubqueryListProbe for EncodedSubqueryList {
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn probe<'a>(
        &self,
        value: Datum<'a>,
        columns: QuantifiedColumns<'_>,
        catalog: Option<&dyn CatalogAccess>,
        arena: &'a Arena,
    ) -> Result<(bool, bool), SqlError> {
        probe_member_rows(self.rows(), value, columns, catalog, arena)
    }

    fn quantify<'a>(
        &self,
        value: Datum<'a>,
        operator: BinaryOp,
        all: bool,
        columns: QuantifiedColumns<'_>,
        catalog: Option<&dyn CatalogAccess>,
        arena: &'a Arena,
    ) -> Result<Datum<'a>, SqlError> {
        quantify_member_rows(self.rows(), value, operator, all, columns, catalog, arena)
    }

    fn persist(
        &self,
        _owner: &Arena,
    ) -> Result<core::ptr::NonNull<dyn SubqueryListProbe>, SqlError> {
        Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "a kept subquery list was kept again"
        ))
    }
}

/// `value = ANY (members)` over one-column projected member rows: whether a
/// member matched, and whether a comparison was unknown.
pub(crate) fn probe_member_rows<'a, 'r>(
    mut next: impl FnMut() -> Result<Option<&'r [u8]>, SqlError>,
    value: Datum<'a>,
    columns: QuantifiedColumns<'_>,
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<(bool, bool), SqlError> {
    let mut saw_unknown = false;
    while let Some(row) = next()? {
        crate::sql::query::check_timeout()?;
        let mark = arena.mark();
        // SAFETY: the row outlives this iteration, and every value decoded
        // from it is dead before the arena rewinds below.
        let row: &'a [u8] = unsafe { core::slice::from_raw_parts(row.as_ptr(), row.len()) };
        let member = super::exec::decode_projected_col_record(row, 0, arena)?;
        let matched = if member.is_null() {
            saw_unknown = true;
            false
        } else {
            let left = coerce_unknown(value, &member)?;
            let right = coerce_unknown(member, &left)?;
            match quantified_comparison(
                BinaryOp::Eq,
                left,
                right,
                columns.row_constructor,
                columns.collations,
                catalog,
                arena,
            )? {
                Datum::Bool(matched) => matched,
                Datum::Null => {
                    saw_unknown = true;
                    false
                }
                _ => unreachable!("equality returns boolean or NULL"),
            }
        };
        // SAFETY: the decoded member is consumed by the comparison above;
        // `value` was allocated below the mark by the caller.
        unsafe { arena.rewind_to(mark) };
        if matched {
            return Ok((true, saw_unknown));
        }
    }
    Ok((false, saw_unknown))
}

/// `value operator ANY|ALL (members)` over one-column projected member rows.
pub(crate) fn quantify_member_rows<'a, 'r>(
    mut next: impl FnMut() -> Result<Option<&'r [u8]>, SqlError>,
    value: Datum<'a>,
    operator: BinaryOp,
    all: bool,
    columns: QuantifiedColumns<'_>,
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let mut saw_unknown = false;
    while let Some(row) = next()? {
        crate::sql::query::check_timeout()?;
        let mark = arena.mark();
        // SAFETY: as in `probe_member_rows`.
        let row: &'a [u8] = unsafe { core::slice::from_raw_parts(row.as_ptr(), row.len()) };
        let member = super::exec::decode_projected_col_record(row, 0, arena)?;
        let left = coerce_unknown(value, &member)?;
        let right = coerce_unknown(member, &left)?;
        let result = quantified_comparison(
            operator,
            left,
            right,
            columns.row_constructor,
            columns.collations,
            catalog,
            arena,
        )?;
        let decided = match result {
            Datum::Bool(true) if !all => Some(true),
            Datum::Bool(false) if all => Some(false),
            Datum::Null => {
                saw_unknown = true;
                None
            }
            Datum::Bool(_) => None,
            _ => {
                return Err(sql_err!(
                    sqlstate::WRONG_OBJECT_TYPE,
                    "op ANY/ALL (array) requires operator to yield boolean"
                ));
            }
        };
        // SAFETY: decoded values are dead after the comparison.
        unsafe { arena.rewind_to(mark) };
        if let Some(decided) = decided {
            return Ok(Datum::Bool(decided));
        }
    }
    Ok(if saw_unknown {
        Datum::Null
    } else {
        Datum::Bool(all)
    })
}

pub enum SubqueryResult<'a> {
    Scalar {
        value: Datum<'a>,
        witness: Datum<'a>,
    },
    List(SubqueryList<'a>),
}

/// Runs one reached subquery. Returned values own arena-backed bytes or borrow
/// static data; they never retain the executor's storage or outer-row borrow.
pub trait SubqueryExecution {
    fn evaluate<'a>(
        &self,
        expression: &Expr<'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        outer: &dyn ColumnLookup<'a>,
        sequences: Option<&dyn SequenceAccess>,
    ) -> Result<SubqueryResult<'a>, SqlError>;

    /// Runs the `IN`, `ANY` or `ALL` subquery `expression`, handing its
    /// rows to `visit` as lists until `visit` returns `false`, and returns
    /// the list's description without members. This executor runs the
    /// subquery whole and hands over one list, as a hashed or once-run
    /// subplan reads all its rows first; one running a correlated subquery
    /// hands over each row as it comes, as PostgreSQL's per-row subplan
    /// compares a row before it reads the next.
    fn evaluate_list<'a>(
        &self,
        expression: &Expr<'a>,
        arena: &'a Arena,
        params: &[Datum<'a>],
        outer: &dyn ColumnLookup<'a>,
        sequences: Option<&dyn SequenceAccess>,
        visit: &mut ListVisitor<'_, 'a>,
    ) -> Result<SubqueryList<'a>, SqlError> {
        let SubqueryResult::List(list) =
            self.evaluate(expression, arena, params, outer, sequences)?
        else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "a list subquery produced a scalar"
            ));
        };
        let empty = list.values.is_empty()
            && list.probe.is_none_or(|probe| {
                // SAFETY: see the lifetime invariant on `SubqueryList::probe`.
                unsafe { probe.as_ref() }.is_empty()
            });
        if !empty {
            visit(list)?;
        }
        Ok(SubqueryList {
            values: &[],
            probe: None,
            saw_null: false,
            ..list
        })
    }

    /// Reads an uncorrelated list used by a scanned, rather than hashed,
    /// comparison. The executor chooses whether to retain or rescan its rows.
    #[expect(
        clippy::too_many_arguments,
        reason = "a list read carries its execution and cache scopes"
    )]
    fn evaluate_scanned_list<'a>(
        &self,
        _expression: &Expr<'a>,
        _arena: &'a Arena,
        _params: &[Datum<'a>],
        _outer: &dyn ColumnLookup<'a>,
        _sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
        _scanned: ScannedList<'_>,
        _visit: &mut ListVisitor<'_, 'a>,
    ) -> Result<Option<SubqueryList<'a>>, SqlError> {
        Ok(None)
    }
}

/// Receives an `IN`, `ANY` or `ALL` subquery's rows as lists and answers
/// whether to read on.
pub type ListVisitor<'v, 'a> = dyn FnMut(SubqueryList<'a>) -> Result<bool, SqlError> + 'v;

pub const NO_HOOKS: EvalHooks<'static, 'static> = EvalHooks {
    group: None,
    aggs: None,
    subs: None,
    subquery_executor: None,
    windows: None,
    catalog: None,
    srf_index: None,
    project_sets: None,
    sequences: None,
    merge_action: None,
};

pub fn eval<'a>(
    expression: &Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
) -> Result<Datum<'a>, SqlError> {
    eval_full(expression, arena, params, row, &NO_HOOKS)
}

/// Surfaces errors from every maximal constant subexpression, as
/// PostgreSQL's plan-time constant folding does: `SELECT 1/0` and
/// `... OR 0.0/0.0 > 1` error even when no row would reach them. Constant
/// subtrees are evaluated once here; per-row evaluation (with short-circuit)
/// handles the rest.
pub fn check_constant_errors<'a>(
    expression: &'a Expr<'a>,
    arena: &'a Arena,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<(), SqlError> {
    probe_constants(|| fold_check(expression, arena, catalog).map(|_| ()))
}

/// [`fold`] as a probe: the folded boolean value, without rebuilding.
fn fold_check<'a>(
    expression: &'a Expr<'a>,
    arena: &'a Arena,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<Option<bool>, SqlError> {
    let folding = Folding {
        catalog,
        replace: false,
        columns: None,
        active: None,
    };
    Ok(fold(expression, arena, folding)?.1)
}

std::thread_local! {
    static CONSTANT_PROBE_DEPTH: core::cell::Cell<usize> = const { core::cell::Cell::new(0) };
}

/// Runs a planning-time probe that evaluates constant expressions only to
/// report their errors. A probe that succeeds is evaluated again at run time,
/// which raises its notices then; a failing one is the statement's error, and
/// PostgreSQL has sent the notices its folding raised before it.
pub fn probe_constants(probe: impl FnOnce() -> Result<(), SqlError>) -> Result<(), SqlError> {
    let messages = eval_message_mark();
    let depth = CONSTANT_PROBE_DEPTH.with(|depth| depth.replace(depth.get() + 1));
    let result = probe();
    CONSTANT_PROBE_DEPTH.with(|probe_depth| probe_depth.set(depth));
    if depth == 0 && result.is_ok() {
        truncate_eval_messages(messages);
    }
    result
}

fn catalog_evaluation(
    expression: &Expr<'_>,
    catalog: &dyn CatalogAccess,
) -> Result<Option<ExpressionEvaluation>, SqlError> {
    let mut found = None;
    if let Expr::Call {
        kind,
        name,
        bound_oid,
        args,
        argument_names,
        variadic,
        ..
    } = expression
        && (bound_oid.is_some()
            || catalog.has_routine_candidate(name, args.len())
            || super::catalog::intrinsic_routine_has_name(name)
            || super::ast::catalog_operator_call(name).is_some())
    {
        let hooks = EvalHooks {
            catalog: Some(catalog),
            ..NO_HOOKS
        };
        let mut types = [super::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
        if args.len() <= types.len() {
            for (target, argument) in types.iter_mut().zip(*args) {
                *target =
                    expression_type_identity(argument, &NoColumns, &hooks)?.routine_argument_oid();
            }
            let types = &types[..args.len()];
            if *kind == super::ast::CallKind::SqlSyntax
                && let Some((schema, operator)) = super::ast::catalog_operator_call(name)
            {
                found = catalog.operator_evaluation(schema, operator, types)?;
            } else {
                found = super::catalog::intrinsic_routine_evaluation(name, types, |from, to| {
                    let physical =
                        |oid| constructor_type_from_oid(oid, &|oid| catalog.domain_base_type(oid));
                    match (physical(from), physical(to)) {
                        (Some(from), Some(to)) => super::types::builtin_implicit_cast(from, to),
                        _ => false,
                    }
                });
                if found != Some(ExpressionEvaluation::Runtime)
                    && let Some(evaluation) = catalog.routine_evaluation(
                        name,
                        *kind,
                        *bound_oid,
                        argument_names,
                        *variadic,
                        types,
                    )?
                {
                    found = Some(evaluation);
                }
            }
        }
    }
    if let Expr::Binary {
        operator,
        left,
        right,
        ..
    } = expression
        && let Some(name) = operator.operator_name()
        && catalog.has_operator_candidate(name)
    {
        let hooks = EvalHooks {
            catalog: Some(catalog),
            ..NO_HOOKS
        };
        let types = [
            expression_type_identity(left, &NoColumns, &hooks)?.routine_argument_oid(),
            expression_type_identity(right, &NoColumns, &hooks)?.routine_argument_oid(),
        ];
        found = catalog.operator_evaluation(None, name, &types)?;
    }
    if let Expr::Cast {
        operand,
        type_name,
        binding,
        ..
    } = expression
    {
        let hooks = EvalHooks {
            catalog: Some(catalog),
            ..NO_HOOKS
        };
        let target = ColType::from_sql_name(type_name)
            .map(ColType::oid)
            .or_else(|| catalog.user_type_oid(type_name));
        // PostgreSQL resolves an array constructor's target type before
        // the constructor.
        if target.is_none()
            && matches!(operand, Expr::Array(_))
            && super::types::unchanged_polymorphic_cast(type_name).is_none()
        {
            return Err(crate::sql::error_position::at_subject(
                crate::sql::type_name_miss::TypeNameMiss::of_written(type_name, |schema| {
                    catalog.type_schema_exists(schema)
                })
                .error(),
                type_name,
            ));
        }
        let source = if let Expr::Array(items) = operand
            && let Some(ColType::Array(element)) = target.and_then(|oid| {
                constructor_type_from_oid(oid, &|oid| catalog.domain_base_type(oid))
            }) {
            array_constructor_type(
                items,
                Some(element),
                &|item| Ok(expression_type_identity(item, &NoColumns, &hooks)?.record_field_oid()),
                &|oid| catalog.domain_base_type(oid),
            )?
            .element
            .array_oid()
        } else {
            expression_type_identity(operand, &NoColumns, &hooks)?.routine_argument_oid()
        };
        if let Some(target) = target {
            found = if ColType::from_oid(target)
                .is_some_and(|ctype| ctype.is_reg_object() || ctype == ColType::Regtype)
            {
                // Name resolution needs this catalog even for a constant cast.
                // Strict null folding includes CASE and nested builtin casts.
                Some(ExpressionEvaluation::Immutable)
            } else if *binding == CastBinding::Resolve {
                catalog.cast_evaluation(source, target)?
            } else {
                None
            };
            if found.is_none()
                && let Some((kind, _, _)) = crate::storage::NamedTypeKind::from_oid(target)
            {
                // UNKNOWN labels have already passed effect-free type input.
                // Typed text uses stable enum input at runtime; domain and
                // composite conversions can execute checks.
                found = Some(
                    if kind == crate::storage::NamedTypeKind::Enum
                        && (source == super::types::oid::UNKNOWN || source == target)
                    {
                        ExpressionEvaluation::Immutable
                    } else {
                        ExpressionEvaluation::Runtime
                    },
                );
            }
            if *binding == CastBinding::Resolve
                && let Some(ColType::Array(element)) =
                    constructor_type_from_oid(target, &|oid| catalog.domain_base_type(oid))
            {
                let columns = RuntimeColumnTypes {
                    row: &NoColumns,
                    catalog: Some(catalog),
                };
                super::exec::visit_array_constructor_conversions(
                    operand,
                    element,
                    &columns,
                    &mut |source, target| {
                        if found != Some(ExpressionEvaluation::Runtime) {
                            if let Some(evaluation) = catalog.cast_evaluation(source, target)? {
                                found = Some(evaluation);
                            } else if let Some((kind, _, _)) =
                                crate::storage::NamedTypeKind::from_oid(target)
                            {
                                found = Some(
                                    if kind == crate::storage::NamedTypeKind::Enum
                                        && (source == super::types::oid::UNKNOWN
                                            || source == target)
                                    {
                                        ExpressionEvaluation::Immutable
                                    } else {
                                        ExpressionEvaluation::Runtime
                                    },
                                );
                            }
                        }
                        Ok(())
                    },
                )?;
            }
        }
    }
    super::query::walk_children(expression, &mut |child| {
        if found != Some(ExpressionEvaluation::Runtime)
            && let Some(evaluation) = catalog_evaluation(child, catalog)?
        {
            found = Some(evaluation);
        }
        Ok(())
    })?;
    Ok(found)
}

pub(super) fn constant_evaluation(
    expression: &Expr<'_>,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<Option<ExpressionEvaluation>, SqlError> {
    if !expression.is_constant(catalog.is_some()) {
        return Ok(Some(ExpressionEvaluation::Runtime));
    }
    match catalog {
        Some(catalog) => catalog_evaluation(expression, catalog),
        None => Ok(None),
    }
}

thread_local! {
    /// The parameter values of the custom plan being planned, if any.
    static CUSTOM_PLAN_PARAMETERS: core::cell::Cell<(*const Datum<'static>, usize)> =
        const { core::cell::Cell::new((core::ptr::null(), 0)) };
    /// The bound parameter types (address and length) of the statement
    /// whose `$n` the custom plan's values stand for, with the procedural
    /// frame it runs in; `None` until that statement installs its types.
    static CUSTOM_PLAN_STATEMENT: core::cell::Cell<Option<(usize, usize, usize)>> =
        const { core::cell::Cell::new(None) };
}

struct CustomPlanScope(
    (*const Datum<'static>, usize),
    Option<(usize, usize, usize)>,
);

impl Drop for CustomPlanScope {
    fn drop(&mut self) {
        CUSTOM_PLAN_PARAMETERS.with(|slot| slot.set(self.0));
        CUSTOM_PLAN_STATEMENT.with(|slot| slot.set(self.1));
    }
}

/// Plans `run` as a custom plan of a prepared statement (`BuildCachedPlan`
/// with `boundParams`): planner folding replaces each `$n` with its value
/// in `values`, so conditions on it fold and print as constants. The values
/// belong to the statement whose bound parameter types are installed now,
/// or, when none of `values`' length are, to the next one installed; a
/// routine or trigger body the statement runs, in a frame of its own, binds
/// its own `$n`.
pub(crate) fn with_custom_plan_parameters<R>(values: &[Datum<'_>], run: impl FnOnce() -> R) -> R {
    let current = (values.as_ptr().cast::<Datum<'static>>(), values.len());
    let statement = super::exec::bound_parameter_statement()
        .filter(|(_, len)| *len == values.len())
        .map(|(types, len)| (types, len, crate::sql::error_context::frame_mark()));
    let _scope = CustomPlanScope(
        CUSTOM_PLAN_PARAMETERS.with(|slot| slot.replace(current)),
        CUSTOM_PLAN_STATEMENT.with(|slot| slot.replace(statement)),
    );
    run()
}

/// Restores the custom plan's statement binding when a bound parameter
/// scope ends.
pub(crate) struct CustomPlanClaim(Option<Option<(usize, usize, usize)>>);

impl Drop for CustomPlanClaim {
    fn drop(&mut self) {
        if let Some(prior) = self.0 {
            CUSTOM_PLAN_STATEMENT.with(|slot| slot.set(prior));
        }
    }
}

/// Binds a pending custom plan's values to the statement installing the
/// bound parameter types `statement`, when their counts agree.
pub(crate) fn claim_custom_plan(statement: (usize, usize)) -> CustomPlanClaim {
    let (values, len) = CUSTOM_PLAN_PARAMETERS.with(core::cell::Cell::get);
    let pending = CUSTOM_PLAN_STATEMENT.with(core::cell::Cell::get).is_none();
    if values.is_null() || !pending || len != statement.1 {
        return CustomPlanClaim(None);
    }
    let claimed = (
        statement.0,
        statement.1,
        crate::sql::error_context::frame_mark(),
    );
    CustomPlanClaim(Some(
        CUSTOM_PLAN_STATEMENT.with(|slot| slot.replace(Some(claimed))),
    ))
}

/// The custom plan's values while its own statement's parameters are the
/// ones bound, or none.
fn active_custom_plan() -> (*const Datum<'static>, usize) {
    let (values, len) = CUSTOM_PLAN_PARAMETERS.with(core::cell::Cell::get);
    let statement = CUSTOM_PLAN_STATEMENT.with(core::cell::Cell::get);
    let current = super::exec::bound_parameter_statement()
        .map(|(types, len)| (types, len, crate::sql::error_context::frame_mark()));
    if values.is_null() || statement.is_none() || statement != current {
        return (core::ptr::null(), 0);
    }
    (values, len)
}

/// Runs a prepared statement's execution under the plan chosen for it: a
/// custom plan's folding reads `values` as constants, a generic plan's
/// startup prunes with them.
pub(crate) fn with_plan_choice<R>(
    custom: bool,
    values: &[Datum<'_>],
    run: impl FnOnce() -> R,
) -> R {
    match (values.is_empty(), custom) {
        (true, _) => run(),
        (false, true) => with_custom_plan_parameters(values, run),
        (false, false) => with_generic_plan_parameters(values, run),
    }
}

thread_local! {
    /// The argument values of the generic plan being explained, if any.
    static GENERIC_PLAN_PARAMETERS: core::cell::Cell<(*const Datum<'static>, usize)> =
        const { core::cell::Cell::new((core::ptr::null(), 0)) };
}

struct GenericPlanScope((*const Datum<'static>, usize));

impl Drop for GenericPlanScope {
    fn drop(&mut self) {
        GENERIC_PLAN_PARAMETERS.with(|slot| slot.set(self.0));
    }
}

/// Plans `run` as the generic plan of a prepared statement explained with
/// the arguments `values`, which its executor startup reads to prune
/// partitions (`ExecInitNode`'s initial pruning) while the plan keeps `$n`.
pub(crate) fn with_generic_plan_parameters<R>(values: &[Datum<'_>], run: impl FnOnce() -> R) -> R {
    let current = (values.as_ptr().cast::<Datum<'static>>(), values.len());
    let _scope = GenericPlanScope(GENERIC_PLAN_PARAMETERS.with(|slot| slot.replace(current)));
    run()
}

/// The arguments of the generic plan being explained, or none.
pub(crate) fn generic_plan_parameters<'v>() -> &'v [Datum<'v>] {
    let (values, len) = GENERIC_PLAN_PARAMETERS.with(core::cell::Cell::get);
    if values.is_null() {
        return NO_PARAMS;
    }
    // SAFETY: `with_generic_plan_parameters` keeps the slice alive while it
    // is installed; planning copies what it keeps before the scope ends.
    unsafe { core::slice::from_raw_parts(values.cast::<Datum<'v>>(), len) }
}

/// Whether the plan being planned or run is a prepared statement's generic
/// plan, which knows no parameter's value.
pub(crate) fn generic_plan_active() -> bool {
    !GENERIC_PLAN_PARAMETERS
        .with(core::cell::Cell::get)
        .0
        .is_null()
}

/// Whether a custom plan being planned binds `$index` to a value, which
/// makes it a planner constant.
pub(crate) fn custom_plan_binds(index: u32) -> bool {
    let (_, len) = active_custom_plan();
    index >= 1 && (index as usize) <= len
}

/// The custom plan's parameter values, or none outside one.
pub(crate) fn custom_plan_parameters<'v>() -> &'v [Datum<'v>] {
    let (values, len) = active_custom_plan();
    if values.is_null() {
        return NO_PARAMS;
    }
    // SAFETY: as in `custom_plan_parameter`; the slice is read only while
    // folding within the installing scope.
    unsafe { core::slice::from_raw_parts(values.cast::<Datum<'v>>(), len) }
}

/// The custom plan's value of `$index`, read only within the scope that
/// installed it; [`folded_literal`] copies it before the scope ends.
pub(crate) fn custom_plan_parameter<'v>(index: u32) -> Option<Datum<'v>> {
    let index = index.checked_sub(1)? as usize;
    let (values, len) = active_custom_plan();
    // SAFETY: `with_custom_plan_parameters` keeps the slice alive while it
    // is installed and restores the prior slice before returning.
    (index < len).then(|| unsafe { *values.add(index).cast::<Datum<'v>>() })
}

std::thread_local! {}

/// What [`CatalogAccess::inline_sql_function`] decided for a call.
pub enum Inlining<'a> {
    /// The call stays: PostgreSQL keeps it (`inline_function` returns
    /// NULL), or pos3ql does not inline its shape.
    Kept,
    /// The call's body with its arguments in place of its parameters.
    Inlined(InlinedCall<'a>),
}

/// A SQL function call replaced by its body, as `inline_function` does.
pub struct InlinedCall<'a> {
    pub(crate) expression: &'a Expr<'a>,
    pub(crate) oid: i32,
    pub(crate) name: &'a str,
    pub(crate) body: &'a str,
    /// Where the parser's copied tokens of the inlined expression were
    /// written in `body`.
    pub(crate) copies: &'a [crate::sql::error_position::SourceCopy],
}

/// A function whose inlined body [`fold`] is folding: `inline_function`
/// never inlines a call of a function already being inlined.
#[derive(Clone, Copy)]
pub(crate) struct ActiveFunction<'c> {
    oid: i32,
    outer: Option<&'c ActiveFunction<'c>>,
}

impl ActiveFunction<'_> {
    pub(crate) fn contains(active: Option<&Self>, oid: i32) -> bool {
        let mut at = active;
        while let Some(function) = at {
            if function.oid == oid {
                return true;
            }
            at = function.outer;
        }
        false
    }
}

/// How [`fold`] treats the constant subexpressions it evaluates.
#[derive(Clone, Copy)]
struct Folding<'c> {
    catalog: Option<&'c dyn CatalogAccess>,
    /// Replace each folded subexpression with its value, so the statement
    /// does not evaluate it again for every row. A probe only reports errors.
    replace: bool,
    /// The column types of the query level being folded, which select and
    /// coerce a SQL function call's inlined body; `None` folds no call body.
    columns: Option<&'c dyn crate::sql::exec::ColTypeResolver>,
    active: Option<&'c ActiveFunction<'c>>,
}

/// PostgreSQL's planner folding (`eval_const_expressions`) of `expression`,
/// which the statement then runs: each maximal constant subexpression that
/// calls a routine, converts a value or runs an operator's routine is
/// evaluated once, here, and replaced with its value. Its notices are the
/// statement's; its error is the statement's error. Only immutable calls are
/// constants, a strict routine with a constant NULL input folds to NULL
/// without running, and a branch simplification drops is never evaluated.
pub fn fold_constants<'a>(
    expression: &'a Expr<'a>,
    arena: &'a Arena,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<&'a Expr<'a>, SqlError> {
    let folding = Folding {
        catalog,
        replace: true,
        columns: None,
        active: None,
    };
    Ok(fold(expression, arena, folding)?.0)
}

/// [`fold_constants`] of an expression of a query level whose column types
/// `columns` gives: a call of a SQL function PostgreSQL's planner inlines
/// (`inline_function`) is replaced by its body, which folds in its place.
pub fn fold_constants_in_scope<'a>(
    expression: &'a Expr<'a>,
    arena: &'a Arena,
    catalog: &dyn CatalogAccess,
    columns: &dyn crate::sql::exec::ColTypeResolver,
) -> Result<&'a Expr<'a>, SqlError> {
    let folding = Folding {
        catalog: Some(catalog),
        replace: true,
        columns: Some(columns),
        active: None,
    };
    Ok(fold(expression, arena, folding)?.0)
}

/// [`fold_constants`] of a window specification: its partitioning, ordering
/// and frame offsets, which the planner folds once for the statement.
pub(crate) fn fold_window_constants<'a>(
    spec: &'a super::ast::WindowSpec<'a>,
    arena: &'a Arena,
    catalog: &dyn CatalogAccess,
    columns: Option<&dyn crate::sql::exec::ColTypeResolver>,
) -> Result<&'a super::ast::WindowSpec<'a>, SqlError> {
    let folding = Folding {
        catalog: Some(catalog),
        replace: true,
        columns,
        active: None,
    };
    fold_window(spec, arena, folding)
}

fn fold_window<'a>(
    spec: &'a super::ast::WindowSpec<'a>,
    arena: &'a Arena,
    folding: Folding<'_>,
) -> Result<&'a super::ast::WindowSpec<'a>, SqlError> {
    use super::ast::FrameBound;
    let partition_by = fold_operands(spec.partition_by, arena, folding)?;
    let order_by = fold_ordering(spec.order_by, arena, folding)?;
    let bound = |bound: FrameBound<'a>| -> Result<FrameBound<'a>, SqlError> {
        Ok(match bound {
            FrameBound::Preceding(offset) => FrameBound::Preceding(fold(offset, arena, folding)?.0),
            FrameBound::Following(offset) => FrameBound::Following(fold(offset, arena, folding)?.0),
            other => other,
        })
    };
    let frame = spec
        .frame
        .map(|frame| -> Result<_, SqlError> {
            Ok(super::ast::WindowFrame {
                start: bound(frame.start)?,
                end: bound(frame.end)?,
                ..frame
            })
        })
        .transpose()?;
    let same_bound = |new: FrameBound<'_>, old: FrameBound<'_>| match (new, old) {
        (FrameBound::Preceding(new), FrameBound::Preceding(old))
        | (FrameBound::Following(new), FrameBound::Following(old)) => core::ptr::eq(new, old),
        _ => true,
    };
    if core::ptr::eq(partition_by, spec.partition_by)
        && core::ptr::eq(order_by, spec.order_by)
        && frame.zip(spec.frame).is_none_or(|(new, old)| {
            same_bound(new.start, old.start) && same_bound(new.end, old.end)
        })
    {
        return Ok(spec);
    }
    arena
        .alloc(super::ast::WindowSpec {
            partition_by,
            order_by,
            frame,
            ..*spec
        })
        .map(|spec| &*spec)
        .map_err(|_| super::query::arena_full_pub())
}

/// Each of `operands` folded; `operands` itself when none changes.
fn fold_operands<'a>(
    operands: &'a [&'a Expr<'a>],
    arena: &'a Arena,
    folding: Folding<'_>,
) -> Result<&'a [&'a Expr<'a>], SqlError> {
    let mut copy: Option<&'a mut [&'a Expr<'a>]> = None;
    for (index, operand) in operands.iter().enumerate() {
        let new = fold(operand, arena, folding)?.0;
        if !core::ptr::eq(new, *operand) && copy.is_none() {
            copy = Some(
                arena
                    .alloc_slice_copy(operands)
                    .map_err(|_| super::query::arena_full_pub())?,
            );
        }
        if let Some(copy) = copy.as_deref_mut() {
            copy[index] = new;
        }
    }
    Ok(copy.map_or(operands, |copy| &*copy))
}

/// Each key of `keys` folded; `keys` itself when none changes.
fn fold_ordering<'a>(
    keys: &'a [super::ast::OrderBy<'a>],
    arena: &'a Arena,
    folding: Folding<'_>,
) -> Result<&'a [super::ast::OrderBy<'a>], SqlError> {
    let mut copy: Option<&'a mut [super::ast::OrderBy<'a>]> = None;
    for (index, key) in keys.iter().enumerate() {
        let new = fold(key.expression, arena, folding)?.0;
        if !core::ptr::eq(new, key.expression) && copy.is_none() {
            copy = Some(
                arena
                    .alloc_slice_copy(keys)
                    .map_err(|_| super::query::arena_full_pub())?,
            );
        }
        if let Some(copy) = copy.as_deref_mut() {
            copy[index].expression = new;
        }
    }
    Ok(copy.map_or(keys, |copy| &*copy))
}

/// The simplification-aware core of [`check_constant_errors`] and
/// [`fold_constants`], mirroring PostgreSQL's `eval_const_expressions`: it
/// folds constant subexpressions (surfacing their errors) but simplifies
/// `A AND FALSE`→`FALSE`, `A OR TRUE`→`TRUE`, and constant `CASE` arms — so a
/// constant error inside a branch that simplification *drops* is not
/// surfaced (PostgreSQL evaluates `... WHERE FALSE AND (id > (-1 % 0))` to no
/// rows, never folding `-1 % 0`). Returns the expression, rebuilt around its
/// folded values when `folding.replace` is set, and the folded boolean value
/// when the expression provably reduces to one.
fn fold<'a>(
    expression: &'a Expr<'a>,
    arena: &'a Arena,
    folding: Folding<'_>,
) -> Result<(&'a Expr<'a>, Option<bool>), SqlError> {
    use super::ast::BinaryOp;
    let catalog = folding.catalog;
    // A custom plan's parameter is its bound value (`PARAM_FLAG_CONST`).
    if let Expr::Param(index) = expression
        && let Some(value) = custom_plan_parameter(*index)
    {
        let known = match value {
            Datum::Bool(known) => Some(known),
            _ => None,
        };
        if !folding.replace {
            return Ok((expression, known));
        }
        let Some(type_oid) = super::exec::bound_parameter_type_oid(*index) else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "custom plan parameter ${} has no type",
                index
            ));
        };
        let literal = folded_literal(expression, value, type_oid, arena)?;
        return Ok((literal, known));
    }
    let evaluation = constant_evaluation(expression, catalog)?;
    if evaluation != Some(ExpressionEvaluation::Runtime) {
        let hooks = EvalHooks {
            catalog,
            ..NO_HOOKS
        };
        // The value replaces the expression, so it is computed as the
        // statement would: with the catalog's routine definitions, whose
        // strictness a folded built-in follows.
        let evaluate = || {
            let params = custom_plan_parameters();
            if evaluation == Some(ExpressionEvaluation::Immutable) || folding.replace {
                eval_full(expression, arena, params, &NoColumns, &hooks)
            } else {
                eval(expression, arena, params, &NoColumns)
            }
        };
        let messages = eval_message_mark();
        let result = if folding.replace {
            fold_once(expression, evaluate)
        } else {
            evaluate()
        };
        let value = match result {
            Ok(value) => value,
            // A catalog-aware immutable expression has its lookup context:
            // missing objects are real planning errors, even without input rows.
            // Context-free probes and unsupported execution stay for runtime,
            // except that a folding which needs the resumable executor
            // reports so: the statement runs where routines can.
            Err(e) if folding.replace && e.requires_routine_engine() => return Err(e),
            Err(e)
                if (evaluation != Some(ExpressionEvaluation::Immutable)
                    && (e.sqlstate == sqlstate::UNDEFINED_OBJECT
                        || crate::sql::type_name_miss::is_type_name_miss(&e)
                        || e.sqlstate == sqlstate::UNDEFINED_FUNCTION))
                    || e.sqlstate == sqlstate::FEATURE_NOT_SUPPORTED =>
            {
                return Ok((expression, None));
            }
            Err(e) => return Err(e),
        };
        let known = match value {
            Datum::Bool(b) => Some(b),
            _ => None,
        };
        let mut row_value = false;
        if folding.replace && runs_on_evaluation(expression, evaluation) {
            let type_oid = expression_type_identity(expression, &NoColumns, &hooks)?;
            let type_oid = type_oid.record_field_oid();
            if type_oid != super::types::oid::UNKNOWN && type_oid != super::types::oid::RECORD {
                let literal = folded_literal(expression, value, type_oid, arena)?;
                return Ok((literal, known));
            }
            row_value = expression.is_row_constructor();
        }
        if !row_value {
            return Ok((expression, known));
        }
        // A row has no constant of its own type: its fields fold, raising
        // their notices once more.
        truncate_eval_messages(messages);
    }
    // A simplification settles a boolean expression that is not constant;
    // the statement reads the settled value, never the dropped operands.
    let settled = |known: bool| -> Result<(&'a Expr<'a>, Option<bool>), SqlError> {
        if !folding.replace {
            return Ok((expression, Some(known)));
        }
        let literal = folded_literal(
            expression,
            Datum::Bool(known),
            super::types::oid::BOOL,
            arena,
        )?;
        Ok((literal, Some(known)))
    };
    let alloc = |node: Expr<'a>| -> Result<&'a Expr<'a>, SqlError> {
        arena
            .alloc(node)
            .map(|node| &*node)
            .map_err(|_| super::query::arena_full_pub())
    };
    match expression {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::NumericLit(_)
        | Expr::Str(_)
        | Expr::BitLit(_)
        | Expr::BoundLiteral { .. }
        | Expr::Column { .. }
        | Expr::RoutineParam { .. }
        | Expr::WholeRow(_)
        | Expr::SchemaColumn { .. }
        | Expr::RecursiveState { .. }
        | Expr::Param(_)
        | Expr::OuterAggregate { .. }
        | Expr::DefaultMarker
        | Expr::Subquery(_)
        | Expr::RowSubquery { .. }
        | Expr::Exists(_)
        | Expr::HashedExists { .. }
        | Expr::ArraySubquery(_) => Ok((expression, None)),
        // Boolean connectives short-circuit like PostgreSQL's folding: a FALSE
        // (AND) / TRUE (OR) operand settles the result and drops the sibling,
        // so the sibling's constants are never evaluated.
        Expr::Binary {
            source_position,
            operator: operator @ (BinaryOp::And | BinaryOp::Or),
            left,
            right,
        } => {
            // FALSE settles AND and TRUE settles OR; otherwise the result is
            // known only when both sides fold to the other value (`TRUE AND
            // TRUE`, `FALSE OR FALSE`), so a constant OR of dead predicates
            // lets a CASE arm drop.
            let settles = *operator == BinaryOp::Or;
            let (new_left, l) = fold(left, arena, folding)?;
            if l == Some(settles) {
                return settled(settles);
            }
            let (new_right, r) = fold(right, arena, folding)?;
            if r == Some(settles) {
                return settled(settles);
            }
            if l == Some(!settles) && r == Some(!settles) {
                return settled(!settles);
            }
            if core::ptr::eq(new_left, *left) && core::ptr::eq(new_right, *right) {
                return Ok((expression, None));
            }
            Ok((
                alloc(Expr::Binary {
                    source_position: *source_position,
                    operator: *operator,
                    left: new_left,
                    right: new_right,
                })?,
                None,
            ))
        }
        // NOT propagates a folded boolean, so `NOT (x AND FALSE)` simplifies to
        // TRUE — which lets a CASE truncate exactly as PostgreSQL's plan-time
        // simplification does.
        Expr::Unary {
            source_position,
            operator: operator @ super::ast::UnaryOp::Not,
            operand,
        } => {
            let (new_operand, known) = fold(operand, arena, folding)?;
            if let Some(known) = known {
                return settled(!known);
            }
            if folding.replace
                && let Some(negated) = negate_clause(new_operand, arena, catalog, folding.columns)?
            {
                return Ok((negated, None));
            }
            if core::ptr::eq(new_operand, *operand) {
                return Ok((expression, None));
            }
            Ok((
                alloc(Expr::Unary {
                    source_position: *source_position,
                    operator: *operator,
                    operand: new_operand,
                })?,
                None,
            ))
        }
        Expr::Cast {
            source_position,
            operand: Expr::Array(items),
            type_name,
            type_mod,
            binding,
            context,
        } if ColType::from_sql_name(type_name)
            .or_else(|| {
                let catalog = catalog?;
                constructor_type_from_oid(catalog.user_type_oid(type_name)?, &|oid| {
                    catalog.domain_base_type(oid)
                })
            })
            .is_some_and(|target| matches!(target, ColType::Array(_))) =>
        {
            // The cast owns the element context, including nested ARRAY[]:
            // only the elements' own constants fold, never an ARRAY[] node,
            // whose element type the cast decides.
            fn inputs<'a>(
                items: &'a [&'a Expr<'a>],
                arena: &'a Arena,
                folding: Folding<'_>,
            ) -> Result<&'a [&'a Expr<'a>], SqlError> {
                let mut rebuilt: Option<&'a mut [&'a Expr<'a>]> = None;
                for (index, item) in items.iter().enumerate() {
                    let new = match item {
                        Expr::Array(children) => {
                            let new_children = inputs(children, arena, folding)?;
                            if core::ptr::eq(new_children, *children) {
                                *item
                            } else {
                                &*arena
                                    .alloc(Expr::Array(new_children))
                                    .map_err(|_| super::query::arena_full_pub())?
                            }
                        }
                        _ => fold(item, arena, folding)?.0,
                    };
                    if !core::ptr::eq(new, *item) && rebuilt.is_none() {
                        rebuilt = Some(
                            arena
                                .alloc_slice_copy(items)
                                .map_err(|_| super::query::arena_full_pub())?,
                        );
                    }
                    if let Some(copy) = rebuilt.as_deref_mut() {
                        copy[index] = new;
                    }
                }
                Ok(match rebuilt {
                    Some(copy) => copy,
                    None => items,
                })
            }
            let new_items = inputs(items, arena, folding)?;
            if core::ptr::eq(new_items, *items) {
                return Ok((expression, None));
            }
            Ok((
                alloc(Expr::Cast {
                    source_position: *source_position,
                    operand: alloc(Expr::Array(new_items))?,
                    type_name,
                    type_mod: *type_mod,
                    binding: *binding,
                    context: *context,
                })?,
                None,
            ))
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
            origin,
        } => {
            let new_operand = operand
                .map(|operand| fold(operand, arena, folding).map(|(new, _)| new))
                .transpose()?;
            let mut rebuilt: Option<&'a mut [(&'a Expr<'a>, &'a Expr<'a>)]> = None;
            let mut reached_otherwise = true;
            for (index, (condition, result)) in whens.iter().enumerate() {
                let (new_condition, mut known) = fold(condition, arena, folding)?;
                // In the operand form a WHEN is compared to the operand: with
                // a constant operand, PostgreSQL folds that comparison too.
                if let Some(new_operand) = new_operand {
                    known = None;
                    if new_operand.is_constant(catalog.is_some()) {
                        let comparison = alloc(Expr::Binary {
                            source_position: super::ast::SourcePosition::UNKNOWN,
                            operator: BinaryOp::Eq,
                            left: new_operand,
                            right: new_condition,
                        })?;
                        let probe = Folding {
                            replace: false,
                            ..folding
                        };
                        known = fold(comparison, arena, probe)?.1;
                    }
                }
                // A constant-FALSE WHEN drops its THEN; a constant-TRUE WHEN
                // makes the CASE that THEN and drops the rest — matching
                // PostgreSQL, so a division in a dead arm (`WHEN 'a' LIKE 'b'
                // THEN 2/0`) is never folded.
                let dropped = known == Some(false);
                let new_result = if dropped {
                    *result
                } else {
                    fold(result, arena, folding)?.0
                };
                if (!core::ptr::eq(new_condition, *condition)
                    || !core::ptr::eq(new_result, *result))
                    && rebuilt.is_none()
                {
                    rebuilt = Some(
                        arena
                            .alloc_slice_copy(whens)
                            .map_err(|_| super::query::arena_full_pub())?,
                    );
                }
                if let Some(copy) = rebuilt.as_deref_mut() {
                    copy[index] = (new_condition, new_result);
                }
                if known == Some(true) {
                    reached_otherwise = false;
                    break;
                }
            }
            let new_otherwise = match otherwise {
                // `IS DISTINCT FROM`'s `NOT (left = right)` is one node,
                // whose operands fold but whose negation stays as written.
                Some(Expr::Unary {
                    source_position,
                    operator: operator @ super::ast::UnaryOp::Not,
                    operand,
                }) if reached_otherwise
                    && matches!(origin, super::ast::CaseOrigin::DistinctFrom { .. }) =>
                {
                    let (new_operand, _) = fold(operand, arena, folding)?;
                    Some(if core::ptr::eq(new_operand, *operand) {
                        otherwise.expect("matched")
                    } else {
                        alloc(Expr::Unary {
                            source_position: *source_position,
                            operator: *operator,
                            operand: new_operand,
                        })?
                    })
                }
                Some(otherwise) if reached_otherwise => Some(fold(otherwise, arena, folding)?.0),
                _ => *otherwise,
            };
            if rebuilt.is_none()
                && new_operand
                    .zip(*operand)
                    .is_none_or(|(new, old)| core::ptr::eq(new, old))
                && new_otherwise
                    .zip(*otherwise)
                    .is_none_or(|(new, old)| core::ptr::eq(new, old))
            {
                return Ok((expression, None));
            }
            Ok((
                alloc(Expr::Case {
                    operand: new_operand,
                    whens: match rebuilt {
                        Some(copy) => copy,
                        None => whens,
                    },
                    otherwise: new_otherwise,
                    origin: *origin,
                })?,
                None,
            ))
        }
        // An aggregate or window call runs with the statement; its
        // arguments, ordering, filter and window specification fold in
        // place, as `eval_const_expressions` folds an `Aggref` or
        // `WindowFunc` and the planner its window clause. The statement's
        // `WINDOW` clause folds alike, so a window naming one still matches
        // it, and its grouped evaluation finds the rebuilt call it reads.
        Expr::Call {
            over,
            args,
            filter,
            order_by,
            ..
        } if folding.replace && (over.is_some() || expression.is_aggregate()) => {
            let new_args = fold_operands(args, arena, folding)?;
            let new_order = fold_ordering(order_by, arena, folding)?;
            let new_filter = filter
                .map(|filter| fold(filter, arena, folding).map(|(new, _)| new))
                .transpose()?;
            let new_over = over
                .map(|spec| fold_window(spec, arena, folding))
                .transpose()?;
            if core::ptr::eq(new_args, *args)
                && core::ptr::eq(new_order, *order_by)
                && new_filter
                    .zip(*filter)
                    .is_none_or(|(new, old)| core::ptr::eq(new, old))
                && new_over
                    .zip(*over)
                    .is_none_or(|(new, old)| core::ptr::eq(new, old))
            {
                return Ok((expression, None));
            }
            let mut copy = *expression;
            if let Expr::Call {
                args,
                filter,
                order_by,
                over,
                ..
            } = &mut copy
            {
                *args = new_args;
                *order_by = new_order;
                *filter = new_filter;
                *over = new_over;
            }
            Ok((alloc(copy)?, None))
        }
        Expr::Unary { .. }
        | Expr::Cast { .. }
        | Expr::BoundDefault { .. }
        | Expr::Collate { .. }
        | Expr::IsNull { .. }
        | Expr::Binary { .. }
        | Expr::InList { .. }
        | Expr::Like { .. }
        | Expr::Match { .. }
        | Expr::Call { .. }
        | Expr::InSubquery { .. }
        | Expr::QuantifiedSubquery { .. }
        | Expr::Array(_)
        | Expr::Subscript { .. }
        | Expr::Slice { .. }
        | Expr::Field { .. }
        | Expr::RecordFieldIndex { .. }
        | Expr::AnyAll { .. } => {
            // Every operand folds on its own, in written order.
            struct Failure(SqlError);
            impl From<crate::mem::arena::ArenaFull> for Failure {
                fn from(_: crate::mem::arena::ArenaFull) -> Self {
                    Self(super::query::arena_full_pub())
                }
            }
            let rebuilt =
                crate::sql::ast::rewrite_expression(expression, arena, &mut |node: &'a Expr<
                    'a,
                >|
                 -> Result<
                    Option<&'a Expr<'a>>,
                    Failure,
                > {
                    if core::ptr::eq(node, expression) {
                        return Ok(None);
                    }
                    Ok(Some(fold(node, arena, folding).map_err(Failure)?.0))
                })
                .map_err(|Failure(error)| error)?;
            // `eval_const_expressions` folds a constant cast to a domain down
            // to its `CoerceToDomain`: the base type's conversion and length
            // coercion run now, the domain's own rules with the statement.
            if let (
                Some(catalog),
                Expr::Cast {
                    operand,
                    type_name,
                    context,
                    ..
                },
            ) = (catalog, rebuilt)
                && ColType::from_sql_name(type_name).is_none()
                && operand.is_literal_constant()
            {
                let hooks = EvalHooks {
                    catalog: Some(catalog),
                    ..NO_HOOKS
                };
                let value = eval_full(operand, arena, NO_PARAMS, &NoColumns, &hooks)?;
                catalog.coerce_domain_base(
                    type_name,
                    value,
                    DomainCoercion::of_cast(*context),
                    arena,
                )?;
            }
            // `simplify_function`: a call no constant folding settled is
            // replaced by its SQL function's body when `inline_function`
            // accepts it, and the body folds in its place, under the
            // function's `during inlining` context.
            if folding.replace
                && let (Some(catalog), Some(columns)) = (catalog, folding.columns)
                && let Expr::Call {
                    kind: super::ast::CallKind::Routine,
                    over: None,
                    ..
                } = rebuilt
            {
                let active = folding.active;
                match catalog.inline_sql_function(
                    rebuilt,
                    columns,
                    &|oid| ActiveFunction::contains(active, oid),
                    arena,
                )? {
                    Inlining::Kept => {}
                    Inlining::Inlined(call) => {
                        let node = ActiveFunction {
                            oid: call.oid,
                            outer: folding.active,
                        };
                        let inner = Folding {
                            active: Some(&node),
                            ..folding
                        };
                        let frame = crate::sql::error_context::SqlFunctionFrame {
                            name: call.name,
                            body: call.body,
                            statement: core::cell::Cell::new(0),
                            inlining: crate::sql::error_context::SqlFunctionInlining::Inlining,
                        };
                        return frame
                            .run_parsed(call.copies, || fold(call.expression, arena, inner));
                    }
                }
            }
            // A comparison operator is strict: with a NULL constant operand
            // it folds to NULL, as `eval_const_expressions` simplifies it.
            if folding.replace
                && let Expr::Binary {
                    operator:
                        BinaryOp::Eq
                        | BinaryOp::NotEq
                        | BinaryOp::Lt
                        | BinaryOp::LtEq
                        | BinaryOp::Gt
                        | BinaryOp::GtEq,
                    left,
                    right,
                    ..
                } = rebuilt
                && (null_constant(left, arena)? || null_constant(right, arena)?)
            {
                let literal =
                    folded_literal(expression, Datum::Null, super::types::oid::BOOL, arena)?;
                return Ok((literal, None));
            }
            Ok((rebuilt, None))
        }
    }
}

/// `negate_clause`, as `eval_const_expressions` simplifies `NOT clause`: a
/// built-in comparison becomes its negator, `NOT` of `NOT` its operand, and
/// `AND` and `OR` exchange over their negated arms (De Morgan, which holds
/// under three-valued logic). `None` keeps the `NOT`: an operator a
/// user-defined one may stand for, a row comparison and a null test, whose
/// operand may be a row, keep their form.
fn negate_clause<'a>(
    clause: &'a Expr<'a>,
    arena: &'a Arena,
    catalog: Option<&dyn CatalogAccess>,
    columns: Option<&dyn crate::sql::exec::ColTypeResolver>,
) -> Result<Option<&'a Expr<'a>>, SqlError> {
    use super::ast::BinaryOp;
    let alloc = |node: Expr<'a>| -> Result<&'a Expr<'a>, SqlError> {
        arena
            .alloc(node)
            .map(|node| &*node)
            .map_err(|_| super::query::arena_full_pub())
    };
    let user_operator =
        |symbol: &str| catalog.is_some_and(|catalog| catalog.has_operator_candidate(symbol));
    let negate_or_wrap = |arm: &'a Expr<'a>| -> Result<&'a Expr<'a>, SqlError> {
        match negate_clause(arm, arena, catalog, columns)? {
            Some(negated) => Ok(negated),
            None => alloc(Expr::Unary {
                source_position: super::ast::SourcePosition::UNKNOWN,
                operator: super::ast::UnaryOp::Not,
                operand: arm,
            }),
        }
    };
    Ok(match clause {
        Expr::Unary {
            operator: super::ast::UnaryOp::Not,
            operand,
            ..
        } => Some(*operand),
        Expr::Binary {
            source_position,
            operator: operator @ (BinaryOp::And | BinaryOp::Or),
            left,
            right,
        } => Some(alloc(Expr::Binary {
            source_position: *source_position,
            operator: if *operator == BinaryOp::And {
                BinaryOp::Or
            } else {
                BinaryOp::And
            },
            left: negate_or_wrap(left)?,
            right: negate_or_wrap(right)?,
        })?),
        Expr::Binary {
            source_position,
            operator,
            left,
            right,
        } if !left.is_row_constructor() && !right.is_row_constructor() => {
            let (symbol, negator, negated) = match operator {
                BinaryOp::Eq => ("=", "<>", BinaryOp::NotEq),
                BinaryOp::NotEq => ("<>", "=", BinaryOp::Eq),
                BinaryOp::Lt => ("<", ">=", BinaryOp::GtEq),
                BinaryOp::GtEq => (">=", "<", BinaryOp::Lt),
                BinaryOp::LtEq => ("<=", ">", BinaryOp::Gt),
                BinaryOp::Gt => (">", "<=", BinaryOp::LtEq),
                BinaryOp::PatternLt => ("~<~", "~>=~", BinaryOp::PatternGtEq),
                BinaryOp::PatternGtEq => ("~>=~", "~<~", BinaryOp::PatternLt),
                BinaryOp::PatternLtEq => ("~<=~", "~>~", BinaryOp::PatternGt),
                BinaryOp::PatternGt => ("~>~", "~<=~", BinaryOp::PatternLtEq),
                _ => return Ok(None),
            };
            if user_operator(symbol) || user_operator(negator) {
                return Ok(None);
            }
            Some(alloc(Expr::Binary {
                source_position: *source_position,
                operator: negated,
                left,
                right,
            })?)
        }
        Expr::Like {
            source_position,
            operand,
            pattern,
            negated,
            case_insensitive,
            escape,
        } if !user_operator(if *case_insensitive { "~~*" } else { "~~" }) => {
            Some(alloc(Expr::Like {
                source_position: *source_position,
                operand,
                pattern,
                negated: !negated,
                case_insensitive: *case_insensitive,
                escape: *escape,
            })?)
        }
        Expr::Match {
            source_position,
            operand,
            pattern,
            negated,
            case_insensitive,
        } if !user_operator(if *case_insensitive { "~*" } else { "~" }) => {
            Some(alloc(Expr::Match {
                source_position: *source_position,
                operand,
                pattern,
                negated: !negated,
                case_insensitive: *case_insensitive,
            })?)
        }
        // A null test of a row differs from its negation's; a scalar's is
        // exact, when the level's column types show the operand is one.
        Expr::IsNull { operand, negated }
            if !operand.is_row_constructor()
                && columns.is_some_and(|columns| {
                    crate::sql::error_position::preserving_pending(|| {
                        crate::sql::exec::infer_type_res(operand, columns)
                    })
                    .ok()
                    .and_then(|(oid, _)| {
                        ColType::from_oid(oid)
                            .or_else(|| catalog.and_then(|catalog| catalog.domain_base_type(oid)))
                    })
                    .is_some_and(|ctype| !matches!(ctype, ColType::Composite(_) | ColType::Record))
                }) =>
        {
            Some(alloc(Expr::IsNull {
                operand,
                negated: !negated,
            })?)
        }
        Expr::InList {
            source_position,
            operand,
            list,
            negated,
        } if !operand.is_row_constructor() && !user_operator("=") && !user_operator("<>") => {
            Some(alloc(Expr::InList {
                source_position: *source_position,
                operand,
                list,
                negated: !negated,
            })?)
        }
        _ => None,
    })
}

/// Whether `expression` is a NULL constant: written, cast or folded.
fn null_constant(expression: &Expr<'_>, arena: &Arena) -> Result<bool, SqlError> {
    Ok(match expression {
        Expr::Null => true,
        Expr::Cast { operand, .. } => matches!(operand, Expr::Null),
        Expr::BoundLiteral {
            value: crate::sql::ast::BoundLiteralValue::Folded(encoded),
            ..
        } => {
            let mut values = [Datum::Null];
            super::exec::decode_projected_row_into(encoded, arena, &mut values)?;
            matches!(values[0], Datum::Null)
        }
        _ => false,
    })
}

/// Whether the constant `expression` folds to its value: it runs a routine,
/// an input or cast conversion, a catalog operator's routine or a built-in
/// operator (`1 + 1` folds to `2`, as `eval_const_expressions` folds every
/// immutable operator). Plain literals and `ARRAY[]` of literals stay as
/// written. An explicit `COLLATE` inside keeps its subtree, whose collation
/// derivation the value would lose.
fn runs_on_evaluation(expression: &Expr<'_>, evaluation: Option<ExpressionEvaluation>) -> bool {
    fn contains(expression: &Expr<'_>, found: &mut (bool, bool)) {
        match expression {
            Expr::Collate { .. } => found.1 = true,
            Expr::Call { .. } if !expression.is_row_constructor() => found.0 = true,
            // `eval_const_expressions` folds an `ARRAY[...]` of constants
            // into one array constant.
            Expr::Cast { .. } | Expr::Binary { .. } | Expr::Array(_) => found.0 = true,
            // A negated number is a constant as written (`-5`).
            Expr::Unary {
                operator: super::ast::UnaryOp::Neg,
                operand: Expr::Int(_) | Expr::Float(_) | Expr::NumericLit(_),
                ..
            } => {}
            Expr::Unary { .. } => found.0 = true,
            _ => {}
        }
        let _ = super::query::walk_children(expression, &mut |child| {
            contains(child, found);
            Ok(())
        });
    }
    if matches!(
        expression,
        Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::NumericLit(_)
            | Expr::Str(_)
            | Expr::BitLit(_)
            | Expr::BoundLiteral { .. }
            // A typed NULL runs no input function; calls read its type from
            // the cast as written.
            | Expr::Cast {
                operand: Expr::Null,
                ..
            }
    ) {
        return false;
    }
    let mut found = (evaluation == Some(ExpressionEvaluation::Immutable), false);
    contains(expression, &mut found);
    found.0 && !found.1
}

/// `value`, the folded value of `source`, as a constant of `type_oid` that
/// keeps `source` for naming and deparsing.
fn folded_literal<'a>(
    source: &'a Expr<'a>,
    value: Datum<'_>,
    type_oid: i32,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    let encoded = super::exec::encode_projected_pub(&[value], arena)?;
    arena
        .alloc(Expr::BoundLiteral {
            value: crate::sql::ast::BoundLiteralValue::Folded(encoded),
            type_oid,
            type_mod: expression_type_mod(source, &NoColumns),
            collation: None,
            source,
        })
        .map(|node| &*node)
        .map_err(|_| super::query::arena_full_pub())
}

/// The `ESCAPE` operand of a LIKE or SIMILAR TO pattern. PostgreSQL takes one
/// character, or the empty string to mean no escaping at all, and refuses
/// anything longer.
pub(crate) fn escape_char(d: Datum<'_>) -> Result<Option<char>, SqlError> {
    let d = text_view(d);
    let Datum::Text(s) = d else {
        return Err(sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "ESCAPE requires a text operand, not {}",
            type_name_of(&d)
        ));
    };
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (None, _) => Ok(None),
        (Some(c), None) => Ok(Some(c)),
        _ => Err(invalid_escape_string()),
    }
}

/// PostgreSQL's error for a LIKE or SIMILAR TO escape of several characters.
fn invalid_escape_string() -> SqlError {
    stash_diagnostic(
        None,
        Some(DiagnosticText::copy(
            "Escape string must be empty or one character.",
        )),
    );
    sql_err!(sqlstate::INVALID_ESCAPE_SEQUENCE, "invalid escape string")
}

pub struct OperatorEvaluation<'a> {
    pub value: Datum<'a>,
    pub first_argument: Datum<'a>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OperatorNulls {
    RoutineStrictness,
    ReturnNull,
}

struct BinaryExpression<'expression, 'a> {
    operator: BinaryOp,
    left: &'expression Expr<'a>,
    right: &'expression Expr<'a>,
    search_catalog: bool,
    nulls: OperatorNulls,
}

fn validate_enum_operator_types<'a>(
    operator: BinaryOp,
    left: &Expr<'a>,
    right: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
    arena: &'a Arena,
) -> Result<(), SqlError> {
    let Some(catalog) = hooks.catalog else {
        return Ok(());
    };
    let left_type = expression_type_identity(left, row, hooks)?.record_field_oid();
    let right_type = expression_type_identity(right, row, hooks)?.record_field_oid();
    // PostgreSQL's anyenum operators require an enum declaration. A domain's
    // enum representation is insufficient, even when both operands have it.
    // Built-in types (below the first user OID) include no enum domain.
    if [left_type, right_type].iter().any(|oid| {
        *oid >= crate::storage::FIRST_NORMAL_OBJECT_ID
            && matches!(catalog.domain_base_type(*oid), Some(ColType::Enum(_)))
    }) {
        let left_name = catalog.type_name(left_type, arena)?.unwrap_or("unknown");
        let right_name = catalog.type_name(right_type, arena)?.unwrap_or("unknown");
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: {} {} {}",
            left_name,
            operator.operator_name().unwrap_or("?"),
            right_name
        ));
    }
    Ok(())
}

/// `cstring` has no operators of its own: PostgreSQL only concatenates it
/// with text through `anytextcat` and with `cstring[]` through the array
/// operators, so `'a'::cstring = 'a'::cstring` and
/// `'a'::cstring || 1` fail with `42883`.
fn validate_cstring_operator_types<'a>(
    operator: &str,
    concatenation: bool,
    left: &Expr<'a>,
    right: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(), SqlError> {
    use super::types::oid;
    if !may_be_cstring(left) && !may_be_cstring(right) {
        return Ok(());
    }
    let left_type = expression_type_identity(left, row, hooks)?.routine_argument_oid();
    let right_type = expression_type_identity(right, row, hooks)?.routine_argument_oid();
    let name = operator_type_name;
    // `cstring[]` concatenates only with `cstring` elements and arrays; its
    // comparisons fail per element when they run.
    if concatenation && (left_type == oid::CSTRING_ARRAY || right_type == oid::CSTRING_ARRAY) {
        let other = if left_type == oid::CSTRING_ARRAY {
            right_type
        } else {
            left_type
        };
        if matches!(other, oid::CSTRING | oid::CSTRING_ARRAY | oid::UNKNOWN) {
            return Ok(());
        }
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: {} || {}",
            name(left_type),
            name(right_type)
        ));
    }
    if left_type != oid::CSTRING && right_type != oid::CSTRING {
        return Ok(());
    }
    let other = if left_type == oid::CSTRING {
        right_type
    } else {
        left_type
    };
    // `cstring[] || cstring` appends through `anycompatiblearray`.
    if concatenation
        && matches!(
            other,
            oid::TEXT | oid::UNKNOWN | oid::VARCHAR | oid::BPCHAR | oid::NAME | oid::CSTRING_ARRAY
        )
    {
        return Ok(());
    }
    Err(sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "operator does not exist: {} {} {}",
        name(left_type),
        operator,
        name(right_type)
    ))
}

/// Only casts, calls and array constructors produce `cstring` or
/// `cstring[]`; other operands skip the type lookup.
fn may_be_cstring(expression: &Expr<'_>) -> bool {
    match expression {
        Expr::Cast { type_name, .. } => matches!(
            ColType::from_sql_name(type_name),
            Some(
                ColType::Pseudo(super::types::PseudoType::Cstring)
                    | ColType::Array(super::types::ArrElem::Cstring)
            )
        ),
        Expr::Call { .. } | Expr::Array(_) => true,
        _ => false,
    }
}

/// A type as an operator-resolution error names it.
fn operator_type_name(type_oid: i32) -> &'static str {
    if type_oid == super::types::oid::UNKNOWN {
        "unknown"
    } else {
        ColType::from_oid(type_oid).map_or("unknown", ColType::name)
    }
}

/// A pattern match (`LIKE` is `~~`, a regular expression `~`) between
/// operands that are not strings has no operator, as in PostgreSQL.
fn pattern_operator_undefined<'a>(
    operator: &str,
    operand: &Expr<'a>,
    pattern: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<SqlError, SqlError> {
    let left = expression_type_identity(operand, row, hooks)?.routine_argument_oid();
    let right = expression_type_identity(pattern, row, hooks)?.routine_argument_oid();
    Ok(sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "operator does not exist: {} {} {}",
        operator_type_name(left),
        operator,
        operator_type_name(right)
    ))
}

/// A quantified `LIKE`/`ILIKE`/`~`/`~*` resolves its operator from the
/// declared operand and element types before reading an element, so an empty
/// array still fails for a non-string side.
fn validate_quantified_pattern<'a>(
    operator: BinaryOp,
    operand: &Expr<'a>,
    element_oid: i32,
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(), SqlError> {
    use super::types::oid;
    if !matches!(
        operator,
        BinaryOp::Like
            | BinaryOp::ILike
            | BinaryOp::RegexMatch
            | BinaryOp::RegexIMatch
            | BinaryOp::NotLike
            | BinaryOp::NotILike
            | BinaryOp::RegexNotMatch
            | BinaryOp::RegexNotIMatch
    ) {
        return Ok(());
    }
    let base = |type_oid: i32| {
        hooks
            .catalog
            .and_then(|catalog| catalog.domain_base_type(type_oid))
            .map_or(type_oid, ColType::oid)
    };
    let left = base(expression_type_identity(operand, row, hooks)?.routine_argument_oid());
    let right = base(element_oid);
    let string = |type_oid: i32| {
        matches!(
            type_oid,
            oid::TEXT | oid::VARCHAR | oid::BPCHAR | oid::NAME | oid::UNKNOWN
        )
    };
    let valid = (string(left) && string(right))
        || (matches!(operator, BinaryOp::Like | BinaryOp::NotLike)
            && matches!(left, oid::BYTEA | oid::UNKNOWN)
            && right == oid::BYTEA);
    if valid {
        return Ok(());
    }
    Err(sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "operator does not exist: {} {} {}",
        operator_type_name(left),
        operator.operator_name().unwrap_or("?"),
        operator_type_name(right)
    ))
}

/// `x IN (SELECT c ...)` and `x op ANY/ALL (SELECT c ...)` compare through
/// an operator that PostgreSQL resolves from the declared types before any
/// row is read, and `cstring` has none, so either side being `cstring` fails
/// with `42883` even over an empty subquery. A row operand pairs its fields
/// with the subquery's columns.
fn validate_cstring_subquery_comparison<'a>(
    operator: &str,
    operand: &Expr<'a>,
    column_types: &[i32],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(), SqlError> {
    use super::types::oid;
    let single = [operand];
    let fields: &[&Expr<'a>] = match operand {
        Expr::Call {
            kind: super::ast::CallKind::SqlSyntax,
            name,
            args,
            ..
        } if column_types.len() > 1 && name.eq_ignore_ascii_case("row") => args,
        _ => &single,
    };
    for (field, &column_type) in fields.iter().copied().zip(column_types) {
        if column_type != oid::CSTRING && !may_be_cstring(field) {
            continue;
        }
        let field_type = expression_type_identity(field, row, hooks)?.routine_argument_oid();
        if field_type == oid::CSTRING || column_type == oid::CSTRING {
            return Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "operator does not exist: {} {} {}",
                operator_type_name(field_type),
                operator,
                operator_type_name(column_type)
            ));
        }
    }
    Ok(())
}

fn eval_binary_expression<'a>(
    expression: BinaryExpression<'_, 'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let comparison_collation = if operators::Comparison::from_binary(expression.operator).is_some()
    {
        Some(resolve_comparison_collation(
            expression.left,
            expression.right,
            row,
            hooks.catalog,
        ))
    } else {
        None
    };
    let left = materialize_named_composite(
        eval_full(expression.left, arena, params, row, hooks)?,
        hooks,
        arena,
    )?;
    let right = materialize_named_composite(
        eval_full(expression.right, arena, params, row, hooks)?,
        hooks,
        arena,
    )?;
    // PostgreSQL's strict comparison functions are not called with a NULL
    // input, so an indeterminate collation is reported only for two values.
    let comparison_collation = match comparison_collation {
        Some(Err(error))
            if error.sqlstate == sqlstate::INDETERMINATE_COLLATION
                && (left.is_null() || right.is_null()) =>
        {
            Some(crate::sql::ast::Collation::None)
        }
        Some(resolved) => Some(resolved?),
        None => None,
    };
    if expression.left.is_row_constructor()
        && expression.right.is_row_constructor()
        && comparison_collation.is_some()
        && let (Datum::Record(a), Datum::Record(b)) = (&left, &right)
    {
        // An untyped literal field takes the type of the field it is
        // compared with, as PostgreSQL resolves it, and reports invalid input.
        if let (
            Expr::Call {
                args: left_args, ..
            },
            Expr::Call {
                args: right_args, ..
            },
        ) = (expression.left, expression.right)
            && left_args.len() == a.len()
            && right_args.len() == b.len()
            && (0..a.len()).any(|field| {
                is_unknown_literal(left_args[field]) != is_unknown_literal(right_args[field])
            })
        {
            let fields = |values: &[RecordField<'a>]| {
                arena
                    .alloc_slice_with(values.len(), |field| values[field])
                    .map_err(|_| arena_full())
            };
            let (a, b) = (fields(a)?, fields(b)?);
            for field in 0..a.len() {
                let (left_unknown, right_unknown) = (
                    is_unknown_literal(left_args[field]),
                    is_unknown_literal(right_args[field]),
                );
                if left_unknown && !right_unknown && !b[field].value.is_null() {
                    a[field].value = operators::coerce_unknown(a[field].value, &b[field].value)
                        .map_err(|error| {
                            crate::sql::error_position::at_expression(error, left_args[field])
                        })?;
                } else if right_unknown && !left_unknown && !a[field].value.is_null() {
                    b[field].value = operators::coerce_unknown(b[field].value, &a[field].value)
                        .map_err(|error| {
                            crate::sql::error_position::at_expression(error, right_args[field])
                        })?;
                }
            }
            return operators::row_constructor_compare(expression.operator, a, b, hooks.catalog);
        }
        return operators::row_constructor_compare(expression.operator, a, b, hooks.catalog);
    }
    let (left_operand, right_operand) = (expression.left, expression.right);
    let evaluate = || {
        eval_binary_values(
            expression,
            left,
            right,
            comparison_collation,
            arena,
            row,
            hooks,
        )
    };
    // An untyped literal operand converts to the other operand's type, whose
    // input function runs on the literal.
    let value = match (left_operand, right_operand) {
        (Expr::Str(literal), other) | (other, Expr::Str(literal))
            if !matches!(other, Expr::Str(_)) =>
        {
            with_input_subject(literal, evaluate)?
        }
        _ => evaluate()?,
    };
    Ok(value.value)
}

/// PostgreSQL checks `EXECUTE` on the function behind every built-in
/// operator it evaluates (`1 + 1` calls `int4pl`, `a = 1` calls `int4eq`).
fn require_builtin_operator_execute<'a>(
    name: &str,
    left: Option<&Expr<'a>>,
    right: &Expr<'a>,
    row: &dyn ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(), SqlError> {
    let Some(catalog) = hooks.catalog else {
        return Ok(());
    };
    if !catalog.builtin_routine_privileges_present() {
        return Ok(());
    }
    let null_constant = left.is_some_and(is_null_constant) || is_null_constant(right);
    let left = left
        .map(|left| operator_input_type(left, row, hooks, catalog))
        .transpose()?;
    let right = operator_input_type(right, row, hooks, catalog)?;
    if null_constant
        && super::catalog::builtin_operator_procedure(name, left, Some(right))
            .and_then(|procedure| catalog.builtin_routine_strict(procedure))
            == Some(true)
    {
        // PostgreSQL's planner folds a strict function with a constant NULL
        // input to NULL without calling, or checking, the function.
        return Ok(());
    }
    require_builtin_operator_types_execute(catalog, name, left, right)
}

/// The fields of a `ROW(...)` or `(a, b)` constructor.
pub(crate) fn row_constructor_fields<'a>(expression: &Expr<'a>) -> Option<&'a [&'a Expr<'a>]> {
    match expression {
        Expr::Call {
            kind: super::ast::CallKind::SqlSyntax,
            name,
            args,
            ..
        } if name.eq_ignore_ascii_case("row") => Some(*args),
        _ => None,
    }
}

/// A NULL literal, possibly cast or collated.
fn is_null_constant(expression: &Expr<'_>) -> bool {
    match expression {
        Expr::Null => true,
        Expr::Cast { operand, .. } | Expr::Collate { operand, .. } => is_null_constant(operand),
        _ => false,
    }
}

/// Checks `EXECUTE` on each built-in function `expression` itself calls
/// (operators, casts, membership tests, pattern matches, simple `CASE` and
/// `IS DISTINCT FROM` comparisons, and built-in routine calls), not its
/// children. Evaluation runs it per node; [`require_expression_builtin_execute`]
/// runs it over a whole expression before execution, as PostgreSQL's executor
/// checks every function when it initializes a plan.
pub(crate) fn require_node_builtin_execute<'a>(
    expression: &Expr<'a>,
    row: &dyn ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(), SqlError> {
    let Some(catalog) = hooks.catalog else {
        return Ok(());
    };
    if !catalog.builtin_routine_privileges_present() {
        return Ok(());
    }
    match expression {
        Expr::Binary {
            operator,
            left,
            right,
            ..
        } => {
            if let (Some(left_fields), Some(right_fields)) =
                (row_constructor_fields(left), row_constructor_fields(right))
            {
                // PostgreSQL expands `ROW(a, b) = ROW(c, d)` and `<>` into
                // per-field comparisons; an ordering comparison calls the
                // fields' btree support functions, which it does not check.
                if let Some(name @ ("=" | "<>")) = operator.operator_name()
                    && left_fields.len() == right_fields.len()
                {
                    for (left, right) in left_fields.iter().zip(right_fields.iter()) {
                        require_builtin_operator_execute(name, Some(left), right, row, hooks)?;
                    }
                }
            } else if let Some(name) = operator.operator_name() {
                require_builtin_operator_execute(name, Some(left), right, row, hooks)?;
            }
        }
        Expr::Unary {
            operator, operand, ..
        } => {
            let name = match operator {
                UnaryOp::Neg => "-",
                UnaryOp::BitNot => "~",
                UnaryOp::TextSearchNot => "!!",
                UnaryOp::SquareRoot => "|/",
                UnaryOp::CubeRoot => "||/",
                UnaryOp::AbsoluteValue => "@",
                UnaryOp::Not => return Ok(()),
            };
            require_builtin_operator_execute(name, None, operand, row, hooks)?;
        }
        // `x IN (...)` is `x = ANY (...)`; `x NOT IN (...)` is `x <> ALL (...)`.
        Expr::InList {
            operand,
            list,
            negated,
            ..
        } => {
            for item in *list {
                require_builtin_operator_execute(
                    if *negated { "<>" } else { "=" },
                    Some(operand),
                    item,
                    row,
                    hooks,
                )?;
            }
        }
        Expr::Like {
            operand,
            pattern,
            negated,
            case_insensitive,
            ..
        } => require_builtin_operator_execute(
            match (negated, case_insensitive) {
                (false, false) => "~~",
                (true, false) => "!~~",
                (false, true) => "~~*",
                (true, true) => "!~~*",
            },
            Some(operand),
            pattern,
            row,
            hooks,
        )?,
        Expr::Match {
            operand,
            pattern,
            negated,
            case_insensitive,
            ..
        } => require_builtin_operator_execute(
            match (negated, case_insensitive) {
                (false, false) => "~",
                (true, false) => "!~",
                (false, true) => "~*",
                (true, true) => "!~*",
            },
            Some(operand),
            pattern,
            row,
            hooks,
        )?,
        Expr::Case { operand, whens, .. } => {
            if let Some(operand) = operand {
                for (condition, _) in *whens {
                    require_builtin_operator_execute("=", Some(operand), condition, row, hooks)?;
                }
            }
            if let Some((left, right, _)) = expression.distinct_from_operands() {
                require_builtin_operator_execute("=", Some(left), right, row, hooks)?;
            }
        }
        Expr::AnyAll {
            operand,
            operator,
            array,
            ..
        } => {
            if let Some(name) = operator.operator_name() {
                require_builtin_quantified_execute(name, operand, array, row, hooks)?;
            }
        }
        Expr::InSubquery {
            operand, select, ..
        } => require_builtin_subquery_operator_execute("=", operand, select, row, hooks)?,
        Expr::QuantifiedSubquery {
            operand,
            operator,
            select,
            ..
        } => {
            if let Some(name) = operator.operator_name() {
                require_builtin_subquery_operator_execute(name, operand, select, row, hooks)?;
            }
        }
        Expr::Cast {
            operand,
            type_name,
            type_mod,
            ..
        } => {
            let base = |oid: i32| catalog.domain_base_type(oid).map_or(oid, ColType::oid);
            let target = ColType::from_sql_name(type_name)
                .map(ColType::oid)
                .or_else(|| catalog.user_type_oid(type_name));
            // An empty `ARRAY[]` takes the target type itself; no cast
            // function runs.
            if let Some(target) = target
                && !matches!(operand, Expr::Array([]))
            {
                let source = expression_type_identity(operand, row, hooks)?.routine_argument_oid();
                require_builtin_cast_execute(catalog, base(source), base(target), *type_mod)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Checks [`require_node_builtin_execute`] for `expression` and, before it
/// runs, for its children and built-in routine calls. Subquery bodies are
/// checked when they run. Only a privilege failure is reported here: an
/// expression whose types or routine cannot be resolved before execution
/// reports that error when it is evaluated, in PostgreSQL's order.
pub(crate) fn require_expression_builtin_execute<'a>(
    expression: &Expr<'a>,
    row: &dyn ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(), SqlError> {
    match require_expression_builtin_execute_tree(expression, row, hooks) {
        Err(error) if error.sqlstate == sqlstate::INSUFFICIENT_PRIVILEGE => Err(error),
        _ => Ok(()),
    }
}

fn require_expression_builtin_execute_tree<'a>(
    expression: &Expr<'a>,
    row: &dyn ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(), SqlError> {
    let Some(catalog) = hooks.catalog else {
        return Ok(());
    };
    if !catalog.routine_privileges_present() {
        return Ok(());
    }
    // PostgreSQL's planner folds constant boolean logic and drops `CASE`
    // arms with constant conditions before the executor checks anything.
    match expression {
        Expr::Binary {
            operator: BinaryOp::And,
            left,
            right,
            ..
        } if matches!(left, Expr::Bool(false)) || matches!(right, Expr::Bool(false)) => {
            return Ok(());
        }
        Expr::Binary {
            operator: BinaryOp::Or,
            left,
            right,
            ..
        } if matches!(left, Expr::Bool(true)) || matches!(right, Expr::Bool(true)) => {
            return Ok(());
        }
        Expr::Case {
            operand: None,
            whens,
            otherwise,
            origin: super::ast::CaseOrigin::Written,
        } => {
            for (condition, result) in *whens {
                if matches!(condition, Expr::Bool(false)) {
                    continue;
                }
                require_expression_builtin_execute_tree(condition, row, hooks)?;
                require_expression_builtin_execute_tree(result, row, hooks)?;
                if matches!(condition, Expr::Bool(true)) {
                    return Ok(());
                }
            }
            return otherwise.map_or(Ok(()), |otherwise| {
                require_expression_builtin_execute_tree(otherwise, row, hooks)
            });
        }
        _ => {}
    }
    super::query::walk_children(expression, &mut |child| {
        require_expression_builtin_execute_tree(child, row, hooks)
    })?;
    require_node_builtin_execute(expression, row, hooks)?;
    match expression {
        Expr::Subquery(select) | Expr::ArraySubquery(select) => {
            catalog.require_subquery_routine_execute(select, row, false)?
        }
        Expr::RowSubquery { select, .. }
        | Expr::InSubquery { select, .. }
        | Expr::QuantifiedSubquery { select, .. } => {
            catalog.require_subquery_routine_execute(select, row, false)?
        }
        Expr::Exists(select) => catalog.require_subquery_routine_execute(select, row, true)?,
        _ => {}
    }
    if let Expr::Call {
        over: Some(window), ..
    } = expression
    {
        // A window's partitioning and peer detection call each key type's
        // `=` function.
        let keys = window
            .partition_by
            .iter()
            .copied()
            .chain(window.order_by.iter().map(|order| order.expression));
        for key in keys {
            require_builtin_operator_execute("=", Some(key), key, row, hooks)?;
        }
    }
    if let Expr::Call {
        kind,
        name,
        bound_oid,
        args,
        argument_names,
        variadic,
        star: false,
        ..
    } = expression
    {
        if *kind == super::ast::CallKind::SqlSyntax {
            if *name == "nullif" && args.len() == 2 {
                require_builtin_operator_execute("=", Some(args[0]), args[1], row, hooks)?;
            } else if let Some((schema, operator)) = super::ast::catalog_operator_call(name)
                && schema.is_none_or(|schema| schema.eq_ignore_ascii_case("pg_catalog"))
            {
                match args {
                    [operand] => {
                        require_builtin_operator_execute(operator, None, operand, row, hooks)?
                    }
                    [left, right] => {
                        require_builtin_operator_execute(operator, Some(left), right, row, hooks)?
                    }
                    _ => {}
                }
            }
            return Ok(());
        }
        if args.len() > crate::storage::MAX_ROUTINE_ARGUMENTS {
            return Ok(());
        }
        let mut types = [super::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
        for (output, argument) in types.iter_mut().zip(*args) {
            *output = expression_type_identity(argument, row, hooks)?.routine_argument_oid();
        }
        match catalog.resolve_routine_call(
            name,
            *kind,
            *bound_oid,
            argument_names,
            *variadic,
            &types[..args.len()],
        )? {
            Some(RoutineCallTarget::Builtin { oid, .. }) => {
                catalog.require_builtin_routine_execute(oid)?
            }
            Some(RoutineCallTarget::Stored { oid, .. }) => {
                catalog.require_stored_routine_execute(oid)?
            }
            Some(RoutineCallTarget::Operator { .. }) | None => {}
        }
    }
    Ok(())
}

/// The base type an operator input resolves against; domains use their base.
fn operator_input_type<'a>(
    expression: &Expr<'a>,
    row: &dyn ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
    catalog: &dyn CatalogAccess,
) -> Result<i32, SqlError> {
    let oid = expression_type_identity(expression, row, hooks)?.routine_argument_oid();
    Ok(catalog.domain_base_type(oid).map_or(oid, ColType::oid))
}

/// `operand op ANY/ALL (array)` calls `op` between the operand and the array's
/// element type; an unknown array literal takes the operand's type.
fn require_builtin_quantified_execute<'a>(
    name: &str,
    operand: &Expr<'a>,
    array: &Expr<'a>,
    row: &dyn ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(), SqlError> {
    let Some(catalog) = hooks.catalog else {
        return Ok(());
    };
    if !catalog.builtin_routine_privileges_present() {
        return Ok(());
    }
    let left = operator_input_type(operand, row, hooks, catalog)?;
    let right = match ColType::from_oid(operator_input_type(array, row, hooks, catalog)?) {
        Some(ColType::Array(element)) => element.to_coltype().oid(),
        _ => left,
    };
    require_builtin_operator_types_execute(catalog, name, Some(left), right)
}

/// `operand op ANY/ALL (subquery)` and `IN (subquery)` call `op` between the
/// operand and the subquery's output column type.
fn require_builtin_subquery_operator_execute<'a>(
    name: &str,
    operand: &Expr<'a>,
    select: &'a super::ast::Select<'a>,
    row: &dyn ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<(), SqlError> {
    let Some(catalog) = hooks.catalog else {
        return Ok(());
    };
    if !catalog.builtin_routine_privileges_present() {
        return Ok(());
    }
    // A row operand compares column by column with the subquery's output.
    if let Some(fields) = row_constructor_fields(operand) {
        let base = Expr::RowSubquery {
            select,
            arity: u8::try_from(fields.len()).unwrap_or(u8::MAX),
        };
        for (index, field) in fields.iter().enumerate() {
            let column = Expr::RecordFieldIndex {
                base: &base,
                index: u16::try_from(index).unwrap_or(u16::MAX),
            };
            let left = operator_input_type(field, row, hooks, catalog)?;
            let Some(right) = catalog.subquery_type(&column, row)? else {
                continue;
            };
            let right = catalog.domain_base_type(right).map_or(right, ColType::oid);
            require_builtin_operator_types_execute(catalog, name, Some(left), right)?;
        }
        return Ok(());
    }
    let left = operator_input_type(operand, row, hooks, catalog)?;
    let Some(right) = catalog.subquery_type(&Expr::Subquery(select), row)? else {
        return Ok(());
    };
    let right = catalog.domain_base_type(right).map_or(right, ColType::oid);
    require_builtin_operator_types_execute(catalog, name, Some(left), right)
}

/// The operator form of [`require_builtin_operator_execute`] once both input
/// types are known, for grouping and set-operation equality.
pub(crate) fn require_builtin_operator_types_execute(
    catalog: &dyn CatalogAccess,
    name: &str,
    left: Option<i32>,
    right: i32,
) -> Result<(), SqlError> {
    if !catalog.builtin_routine_privileges_present() {
        return Ok(());
    }
    match super::catalog::builtin_operator_procedure(name, left, Some(right)) {
        Some(procedure) => catalog.require_builtin_routine_execute(procedure),
        None => Ok(()),
    }
}

/// A conversion PostgreSQL performs by calling a cast or length-coercion
/// function (`2.5::integer` calls `int4(numeric)`) requires `EXECUTE` on it.
/// Type input from an unknown literal and binary-coercible casts call none.
fn require_builtin_cast_execute(
    catalog: &dyn CatalogAccess,
    source: i32,
    target: i32,
    type_mod: i32,
) -> Result<(), SqlError> {
    if !catalog.builtin_routine_privileges_present() || source == super::types::oid::UNKNOWN {
        return Ok(());
    }
    let mut result = Ok(());
    let mut check = |procedure| {
        if result.is_ok() {
            result = catalog.require_builtin_routine_execute(procedure);
        }
    };
    if source != target {
        super::catalog::builtin_function_cast_procedure(source, target).map(&mut check);
    }
    if type_mod >= 0 {
        super::catalog::builtin_function_cast_procedure(target, target).map(&mut check);
    }
    result
}

/// The type name a record comparison error reports for a field type.
fn record_field_type_name(
    type_oid: i32,
    catalog: Option<&dyn CatalogAccess>,
    arena: &Arena,
) -> Result<crate::util::StackStr<260>, SqlError> {
    if let Some(catalog) = catalog
        && let Some(name) = catalog.type_name(type_oid, arena)?
    {
        return Ok(crate::util::StackStr::from_str(name));
    }
    operators::builtin_record_field_type_name(type_oid)
}

fn eval_binary_values<'a>(
    expression: BinaryExpression<'_, 'a>,
    mut l: Datum<'a>,
    mut r: Datum<'a>,
    comparison_collation: Option<super::ast::Collation>,
    arena: &'a Arena,
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<OperatorEvaluation<'a>, SqlError> {
    let BinaryExpression {
        operator,
        left,
        right,
        search_catalog,
        nulls,
    } = expression;
    let comparison = operators::Comparison::from_binary(operator);
    if search_catalog
        && let Some(catalog) = hooks.catalog
        && let Some(name) = operator.operator_name()
        && catalog.has_operator_candidate(name)
    {
        let left_oid = expression_type_identity(left, row, hooks)?.routine_argument_oid();
        let right_oid = expression_type_identity(right, row, hooks)?.routine_argument_oid();
        let input_collation = routine_input_collation(&[left, right], row, hooks.catalog)?;
        let argument_collations = [
            coercion_input_collation(left, row, hooks.catalog)?,
            coercion_input_collation(right, row, hooks.catalog)?,
        ];
        if let Some(value) = crate::sql::query::with_call_arguments(
            left.folds_to_constant() && right.folds_to_constant(),
            || {
                catalog.call_operator(
                    name,
                    [l, r],
                    [left_oid, right_oid],
                    input_collation,
                    argument_collations,
                    nulls,
                    arena,
                )
            },
        )? {
            return Ok(value);
        }
    }
    if let Some(name) = operator.operator_name() {
        require_builtin_operator_execute(name, Some(left), right, row, hooks)?;
    }
    // The builtin `@@@` is `@@` for the `tsvector` and `tsquery` pairs it has.
    let operator = match operator {
        BinaryOp::TextSearchMatchAlias => BinaryOp::TextSearchMatch,
        operator => operator,
    };
    validate_cstring_operator_types(
        operator.operator_name().unwrap_or("?"),
        operator == BinaryOp::Concat,
        left,
        right,
        row,
        hooks,
    )?;
    // Only an enum member (or a NULL, of any type) can have an enum or a
    // domain over one as its declared type, so other values skip the
    // per-row type lookup.
    let may_be_enum = |value: &Datum<'_>| matches!(value, Datum::Enum { .. } | Datum::Null);
    if comparison_collation.is_some() && (may_be_enum(&l) || may_be_enum(&r)) {
        validate_enum_operator_types(operator, left, right, row, hooks, arena)?;
    }
    if nulls == OperatorNulls::ReturnNull {
        let base_type = |expression| -> Result<i32, SqlError> {
            let oid = expression_type_identity(expression, row, hooks)?.routine_argument_oid();
            Ok(hooks
                .catalog
                .and_then(|catalog| catalog.domain_base_type(oid))
                .map_or(oid, ColType::oid))
        };
        let left_oid = base_type(left)?;
        let right_oid = base_type(right)?;
        let (expected_left, expected_right) =
            super::catalog::builtin_nullif_input_oids(left_oid, right_oid)?;
        if left_oid != expected_left {
            let target = ColType::from_oid(expected_left).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "operator input type identity is unavailable"
                )
            })?;
            l = match target {
                ColType::Enum(Some(creation)) => coerce_enum_value(creation, l, hooks, arena)?,
                _ => cast_to(l, target, arena)?,
            };
        }
        if right_oid != expected_right {
            let target = ColType::from_oid(expected_right).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "operator input type identity is unavailable"
                )
            })?;
            r = match target {
                ColType::Enum(Some(creation)) => coerce_enum_value(creation, r, hooks, arena)?,
                _ => cast_to(r, target, arena)?,
            };
        }
    }
    if operator == BinaryOp::TextSearchMatch {
        // `text @@ tsquery` parses the text with the session's configuration.
        let vector = |value: Datum<'a>| -> Result<Datum<'a>, SqlError> {
            Ok(match value {
                Datum::Text(document) => Datum::TsVector(crate::sql::full_text::restore_vector(
                    funcs::full_text::current_config_vector(document, arena, hooks)?,
                )),
                other => other,
            })
        };
        match (l, r) {
            (Datum::Text(_), Datum::TsQuery(_)) => l = vector(l)?,
            (Datum::TsQuery(_), Datum::Text(_)) => r = vector(r)?,
            _ => {}
        }
    }
    if operator == BinaryOp::Concat {
        // A named composite appended to or prepended onto an array of its
        // type enters the array in its durable form.
        let durable = |value: Datum<'a>, array: &Datum<'a>| -> Result<Datum<'a>, SqlError> {
            match (array, value) {
                (
                    Datum::Array {
                        element: super::types::ArrElem::Composite(Some(slot)),
                        ..
                    },
                    Datum::Composite { .. },
                ) => hooks
                    .catalog
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "named composite catalog access is unavailable"
                        )
                    })?
                    .composite_array_element(value, *slot, arena),
                _ => Ok(value),
            }
        };
        l = durable(l, &r)?;
        r = durable(r, &l)?;
    }
    if operator == BinaryOp::Concat
        && let Some(value) = array_null_concat(l, r, left, right, row, arena)?
    {
        return Ok(OperatorEvaluation {
            value,
            first_argument: l,
        });
    }
    if (l.is_null() || r.is_null())
        && let Some(name) = operator.operator_name()
    {
        let left_oid = expression_type_identity(left, row, hooks)?.routine_argument_oid();
        let right_oid = expression_type_identity(right, row, hooks)?.routine_argument_oid();
        // NULL datums erase their declared type. Resolve the geometric
        // overload before applying strictness, so typed text is not accepted
        // as geometry and valid nullable columns cannot dispatch as text.
        if funcs::geometry::operator_result(name, &[left_oid, right_oid]).is_some() {
            return Ok(OperatorEvaluation {
                value: Datum::Null,
                first_argument: l,
            });
        }
    }
    let left_unknown = is_unknown_literal(left);
    let right_unknown = is_unknown_literal(right);
    if left_unknown && static_type(right, row) == Some(ColType::Name) {
        l = cast_to(l, ColType::Name, arena)?;
    }
    if right_unknown && static_type(left, row) == Some(ColType::Name) {
        r = cast_to(r, ColType::Name, arena)?;
    }
    let (l, r) = coerce_enum_literal(l, r, left_unknown, right_unknown, hooks, arena)?;
    let (l, r) = if comparison_collation.is_some() {
        operators::coerce_comparison_text(l, r, left_unknown, right_unknown, arena)?
    } else {
        (l, r)
    };
    if let (Some(comparison), Some(collation)) = (comparison, comparison_collation)
        && matches!(
            (&l, &r),
            (
                Datum::Text(_) | Datum::Bpchar(_),
                Datum::Text(_) | Datum::Bpchar(_)
            )
        )
    {
        let value = compare_text_collated(
            comparison,
            l,
            r,
            left_unknown,
            right_unknown,
            collation,
            hooks.catalog,
        )?;
        return Ok(OperatorEvaluation {
            value,
            first_argument: l,
        });
    }
    if matches!(
        operator,
        BinaryOp::Contains | BinaryOp::ContainedBy | BinaryOp::Overlaps
    ) && matches!((&l, &r), (Datum::Array { .. }, Datum::Array { .. }))
        && operators::needs_catalog_order(&l, &r)
    {
        return Ok(OperatorEvaluation {
            value: operators::array_set_op(operator, l, r, hooks.catalog)?,
            first_argument: l,
        });
    }
    if let Some(comparison) = comparison
        && operators::needs_catalog_order(&l, &r)
    {
        let collation = comparison_collation.unwrap_or(Collation::Default);
        let ordering = compare_datums_with_catalog(collation, hooks.catalog, &l, &r)?;
        return Ok(OperatorEvaluation {
            value: Datum::Bool(comparison.holds(ordering)),
            first_argument: l,
        });
    }
    if comparison.is_some()
        && let (
            Datum::Record(a) | Datum::Composite { fields: a, .. },
            Datum::Record(b) | Datum::Composite { fields: b, .. },
        ) = (&l, &r)
    {
        let type_name = |type_oid| record_field_type_name(type_oid, hooks.catalog, arena);
        return Ok(OperatorEvaluation {
            value: operators::record_compare(operator, a, b, &type_name)?,
            first_argument: l,
        });
    }
    Ok(OperatorEvaluation {
        value: binary(operator, l, r, left_unknown, right_unknown, arena).map_err(|error| {
            unknown_operand_input_failure(error, [(left, left_unknown), (right, right_unknown)])
        })?,
        first_argument: l,
    })
}

/// Positions the failed input of an unknown-type literal operand at the
/// literal, as PostgreSQL's analysis coerces it to the operator's input type.
fn unknown_operand_input_failure(error: SqlError, operands: [(&Expr<'_>, bool); 2]) -> SqlError {
    for (operand, unknown) in operands {
        if let (true, Expr::Str(text)) = (unknown, operand)
            && error
                .message
                .as_str()
                .strip_suffix('"')
                .and_then(|message| message.strip_suffix(*text))
                .is_some_and(|message| message.ends_with(": \""))
        {
            return crate::sql::error_position::at_subject(error, text);
        }
    }
    error
}

fn materialize_acl_value<'a>(
    value: Datum<'a>,
    hooks: &EvalHooks<'_, 'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    fn contains_acl(value: &Datum<'_>) -> bool {
        match value {
            Datum::AclItem(_) => true,
            Datum::Array { element, .. } => *element == ArrElem::AclItem,
            Datum::Record(fields) | Datum::Composite { fields, .. } => {
                fields.iter().any(|field| contains_acl(&field.value))
            }
            _ => false,
        }
    }

    if !contains_acl(&value) {
        return Ok(value);
    }
    let Some(catalog) = hooks.catalog else {
        return Ok(value);
    };
    match value {
        Datum::AclItem(item) => {
            crate::sql::acl::materialize(item, catalog, arena).map(Datum::AclItem)
        }
        Datum::Array {
            element: ArrElem::AclItem,
            raw,
        } => {
            let count = super::array::len(raw);
            let items = arena
                .alloc_slice_with(count, |_| Datum::Null)
                .map_err(|_| arena_full())?;
            for (target, value) in items
                .iter_mut()
                .zip(super::array::elements(raw, ArrElem::AclItem))
            {
                *target = match value {
                    Datum::AclItem(item) => {
                        Datum::AclItem(crate::sql::acl::materialize(item, catalog, arena)?)
                    }
                    Datum::Text(text) => {
                        Datum::AclItem(crate::sql::acl::from_text(text, catalog, arena)?)
                    }
                    Datum::Null => Datum::Null,
                    _ => unreachable!("aclitem array carries its declared element type"),
                };
            }
            Ok(Datum::Array {
                element: ArrElem::AclItem,
                raw: super::array::build_shaped(
                    items,
                    super::array::shape(raw).expect("validated array shape"),
                    arena,
                )?,
            })
        }
        Datum::Record(fields) => {
            let materialized = arena
                .alloc_slice_with(fields.len(), |_| RecordField {
                    name: "",
                    type_oid: 0,
                    type_mod: -1,
                    value: Datum::Null,
                })
                .map_err(|_| arena_full())?;
            for (target, field) in materialized.iter_mut().zip(fields) {
                *target = RecordField {
                    value: materialize_acl_value(field.value, hooks, arena)?,
                    ..*field
                };
            }
            Ok(Datum::Record(materialized))
        }
        Datum::Composite { slot, fields } => {
            let materialized = arena
                .alloc_slice_with(fields.len(), |_| RecordField {
                    name: "",
                    type_oid: 0,
                    type_mod: -1,
                    value: Datum::Null,
                })
                .map_err(|_| arena_full())?;
            for (target, field) in materialized.iter_mut().zip(fields) {
                *target = RecordField {
                    value: materialize_acl_value(field.value, hooks, arena)?,
                    ..*field
                };
            }
            Ok(Datum::Composite {
                slot,
                fields: materialized,
            })
        }
        _ => Ok(value),
    }
}

/// Only trees proved unable to suspend may omit their own input journal.
/// An enclosing stored call still records their values in its active journal.
pub(crate) fn routine_input_handoff(
    expression: &Expr<'_>,
    catalog: Option<&dyn CatalogAccess>,
) -> bool {
    input_handoff(expression, catalog, false, false, &|_| false)
}

/// [`routine_input_handoff`] for a statement whose subqueries a retained
/// reader keeps: they call no user-defined function and run apart from the
/// row, so only their operands and comparison operators count. Group keys
/// and aggregate results the reader has already computed can be skipped.
pub(crate) fn routine_input_handoff_kept_subqueries(
    expression: &Expr<'_>,
    catalog: Option<&dyn CatalogAccess>,
    precomputed: &dyn Fn(&Expr<'_>) -> bool,
) -> bool {
    input_handoff(expression, catalog, true, false, precomputed)
}

/// A pulled sort evaluates sequence functions through its statement hooks.
/// Stored calls and sequence arguments can still require a handoff.
pub(crate) fn sort_input_handoff(
    expression: &Expr<'_>,
    catalog: &dyn CatalogAccess,
    sequences: bool,
) -> bool {
    input_handoff(expression, Some(catalog), true, sequences, &|_| false)
}

fn input_handoff(
    expression: &Expr<'_>,
    catalog: Option<&dyn CatalogAccess>,
    kept_subqueries: bool,
    sequences: bool,
    precomputed: &dyn Fn(&Expr<'_>) -> bool,
) -> bool {
    if precomputed(expression) {
        return false;
    }
    match expression {
        Expr::Call {
            kind,
            name,
            bound_oid,
            args,
            ..
        } => {
            let builtin_operator = *kind == super::ast::CallKind::SqlSyntax
                && bound_oid.is_none()
                && super::ast::catalog_operator_call(name).is_some_and(|(schema, symbol)| {
                    schema == Some("pg_catalog")
                        && catalog.is_none_or(|catalog| !catalog.has_operator_candidate(symbol))
                });
            // A builtin aggregate folds in the executor and runs no routine
            // body; its arguments may still call one.
            let builtin_aggregate = expression.is_aggregate_use()
                && bound_oid.is_none()
                && catalog.is_none_or(|catalog| !catalog.has_routine_candidate(name, args.len()));
            let builtin_sequence = sequences
                && *kind == super::ast::CallKind::Routine
                && match bound_oid {
                    Some(oid) => {
                        super::catalog::builtin_callable_by_oid(*oid).is_some_and(|signature| {
                            signature.schema == "pg_catalog" && is_sequence_function(signature.name)
                        })
                    }
                    None => {
                        is_sequence_function(name.strip_prefix("pg_catalog.").unwrap_or(name))
                            && catalog.is_none_or(|catalog| {
                                !catalog.has_routine_candidate(name, args.len())
                            })
                    }
                };
            if !builtin_operator
                && !builtin_aggregate
                && !builtin_sequence
                && (bound_oid.is_some()
                    || catalog
                        .is_some_and(|catalog| catalog.has_routine_candidate(name, args.len()))
                    || !super::catalog::intrinsic_routine_has_name(name)
                    || super::engine_intrinsic_result_type(
                        name.strip_prefix("pg_catalog.").unwrap_or(name),
                        args.len(),
                    )
                    .is_some())
            {
                return true;
            }
        }
        Expr::QuantifiedSubquery { operator, .. }
            if kept_subqueries
                && operator.operator_name().is_some_and(|name| {
                    catalog.is_some_and(|catalog| catalog.has_operator_candidate(name))
                }) =>
        {
            return true;
        }
        Expr::Subquery(_)
        | Expr::RowSubquery { .. }
        | Expr::ArraySubquery(_)
        | Expr::Exists(_)
        | Expr::InSubquery { .. }
        | Expr::QuantifiedSubquery { .. }
            if kept_subqueries => {}
        // Casts, operators and subqueries can invoke stored code even without
        // a Call node. Keep their journal until their executable target is bound.
        Expr::Cast {
            binding: CastBinding::Resolve,
            ..
        }
        | Expr::Subquery(_)
        | Expr::RowSubquery { .. }
        | Expr::ArraySubquery(_)
        | Expr::Exists(_)
        | Expr::InSubquery { .. }
        | Expr::QuantifiedSubquery { .. } => return true,
        Expr::Unary { operator, .. } if operator.arithmetic_function().is_some() => return true,
        Expr::Binary { operator, .. }
            if operator.operator_name().is_some_and(|name| {
                catalog.is_some_and(|catalog| catalog.has_operator_candidate(name))
            }) =>
        {
            return true;
        }
        _ => {}
    }
    let mut handoff = false;
    super::query::walk_children(expression, &mut |child| {
        handoff |= input_handoff(child, catalog, kept_subqueries, sequences, precomputed);
        Ok(())
    })
    .expect("input handoff inspection does not evaluate expressions");
    handoff
}

fn is_sequence_function(name: &str) -> bool {
    matches!(name, "nextval" | "setval" | "currval" | "lastval")
}

pub fn eval_full<'a>(
    expression: &Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    eval_full_unpositioned(expression, arena, params, row, hooks).map_err(|error| {
        let error = complete_function_mismatch(error, expression, row, hooks);
        let error = literal_operand_error(error, expression, arena, row);
        crate::sql::error_position::expression_error(error, expression)
    })
}

/// Positions a data error at an operator's untyped literal operand when the
/// literal itself fails input as the other operand's type, as PostgreSQL
/// converts it while analysing the operator (`1 + 'x'`). An error the
/// operator raises from valid inputs (`1 / '0'`) keeps no position.
fn literal_operand_error<'a>(
    error: SqlError,
    expression: &Expr<'a>,
    arena: &'a Arena,
    row: &impl ColumnLookup<'a>,
) -> SqlError {
    if !error.sqlstate.as_str().starts_with("22") {
        return error;
    }
    // A type probe's own errors leave `error`'s annotations in place.
    let probed_type = |expression: &Expr<'a>| {
        crate::sql::error_position::preserving_pending(|| static_type(expression, row))
    };
    let (literal, target) = match expression {
        Expr::Binary { left, right, .. } => match (*left, *right) {
            (Expr::Str(literal), other) | (other, Expr::Str(literal))
                if !matches!(other, Expr::Str(_)) =>
            {
                (*literal, probed_type(other))
            }
            _ => return error,
        },
        // An unknown operand of `= ANY (array)` takes the element type.
        Expr::AnyAll {
            operand: Expr::Str(literal),
            array,
            ..
        } => (
            *literal,
            match probed_type(array) {
                Some(ColType::Array(element)) => Some(element.to_coltype()),
                _ => None,
            },
        ),
        _ => return error,
    };
    let Some(target) = target else {
        return error;
    };
    if matches!(target, ColType::Text | ColType::Pseudo(_) | ColType::Record) {
        return error;
    }
    let mark = arena.mark();
    let fails_alike = crate::sql::error_position::preserving_pending(|| {
        cast_to(Datum::Text(literal), target, arena)
            .is_err_and(|input| input.sqlstate == error.sqlstate && input.message == error.message)
    });
    // The probe's value is discarded with its scratch.
    unsafe { arena.rewind_to(mark) };
    if fails_alike {
        crate::sql::error_position::at_subject(error, literal)
    } else {
        error
    }
}

/// An operator as an error names it: with the schema it was qualified with
/// (`OPERATOR(public.+)`), as PostgreSQL's `NameListToString` writes it.
pub(crate) fn written_operator(schema: Option<&str>, symbol: &str) -> crate::util::StackStr<260> {
    match schema {
        Some(schema) => crate::stack_format!(260, "{}.{}", schema, symbol),
        None => crate::stack_format!(260, "{}", symbol),
    }
}

/// Completes the signature of a [`function_argument_mismatch`] raised by a
/// call with several arguments, naming every argument's type as PostgreSQL's
/// `function f(type, ...) does not exist` does.
fn complete_function_mismatch<'a>(
    error: SqlError,
    expression: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> SqlError {
    // Typing the operands probes them; their own errors are discarded and
    // must leave `error`'s position and hint in place.
    let type_of = |argument: &Expr<'a>| match argument {
        Expr::Str(_) | Expr::Null => "unknown",
        argument => crate::sql::error_position::preserving_pending(|| {
            match expression_type_identity(argument, row, hooks) {
                Ok(ExpressionTypeIdentity::Known(oid)) => ColType::from_oid(oid).map(ColType::name),
                _ => None,
            }
            .or_else(|| static_type(argument, row).map(ColType::name))
        })
        .unwrap_or("unknown"),
    };
    // An operand check names one type, or the lookup only the symbol; PostgreSQL
    // names the operator with every operand type.
    let operator = match expression {
        Expr::Binary {
            operator,
            left,
            right,
            ..
        } => operator
            .operator_name()
            .map(|symbol| (symbol, Some(*left), *right)),
        Expr::Unary {
            operator, operand, ..
        } => match operator {
            UnaryOp::Neg => Some("-"),
            UnaryOp::BitNot => Some("~"),
            UnaryOp::SquareRoot => Some("|/"),
            UnaryOp::CubeRoot => Some("||/"),
            UnaryOp::AbsoluteValue => Some("@"),
            UnaryOp::TextSearchNot => Some("!!"),
            UnaryOp::Not => None,
        }
        .map(|symbol| (symbol, None, *operand)),
        Expr::Call { name, args, .. } => match (super::ast::catalog_operator_call(name), args) {
            (Some((_, symbol)), [left, right]) => Some((symbol, Some(*left), *right)),
            (Some((_, symbol)), [operand]) => Some((symbol, None, *operand)),
            _ => None,
        },
        _ => None,
    };
    let schema = match expression {
        Expr::Call { name, .. } => {
            super::ast::catalog_operator_call(name).and_then(|(schema, _)| schema)
        }
        _ => None,
    };
    if let Some((symbol, left, right)) = operator {
        let named = error
            .message
            .as_str()
            .strip_prefix("operator does not exist: ")
            .filter(|_| error.sqlstate == sqlstate::UNDEFINED_FUNCTION);
        let left_type = left.map(type_of);
        let right_type = type_of(right);
        // A signature named without the operator's written schema.
        let unqualified = match left_type {
            Some(left_type) => crate::stack_format!(260, "{left_type} {symbol} {right_type}"),
            None => crate::stack_format!(260, "{symbol} {right_type}"),
        };
        if let Some(named) = named
            && (named == symbol
                || Some(named) == left_type
                || named == right_type
                || (schema.is_some() && named == unqualified.as_str()))
        {
            let written = written_operator(schema, symbol);
            return match left_type {
                Some(left_type) => sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator does not exist: {} {} {}",
                    left_type,
                    written.as_str(),
                    right_type
                ),
                None => sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator does not exist: {} {}",
                    written.as_str(),
                    right_type
                ),
            };
        }
        return error;
    }
    let Expr::Call { name, args, .. } = expression else {
        return error;
    };
    if error.sqlstate != sqlstate::UNDEFINED_FUNCTION || args.len() == 1 {
        return error;
    }
    let message = error.message.as_str();
    let single_type = message
        .strip_prefix("function ")
        .and_then(|rest| rest.strip_prefix(*name))
        .and_then(|rest| rest.strip_prefix('('))
        .and_then(|rest| rest.strip_suffix(") does not exist"));
    if single_type.is_none_or(|types| types.contains(", ")) {
        return error;
    }
    crate::sql::error_position::full_message_error(sqlstate::UNDEFINED_FUNCTION, |text| {
        let _ = write!(text, "function {name}(");
        for (index, argument) in args.iter().enumerate() {
            if index != 0 {
                let _ = text.write_str(", ");
            }
            let _ = text.write_str(type_of(argument));
        }
        let _ = text.write_str(") does not exist");
        Ok(())
    })
}

/// A function argument of a type no overload of `name` accepts: PostgreSQL's
/// `function name(type) does not exist`, completed with every argument's
/// type when the call has several.
pub(crate) fn function_argument_mismatch(name: &str, value: &Datum) -> SqlError {
    sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "function {}({}) does not exist",
        name,
        type_name_of(value)
    )
}

/// PostgreSQL's 42883 for an operator no overload of which takes `operand`;
/// the operator's expression completes the message with its symbol and
/// every operand's type.
pub(crate) fn operand_type_mismatch(operand: &Datum) -> SqlError {
    sql_err!(
        sqlstate::UNDEFINED_FUNCTION,
        "operator does not exist: {}",
        type_name_of(operand)
    )
}

/// PostgreSQL's 42804 for a SQL construct's argument of the wrong type.
pub(crate) fn argument_type_mismatch(construct: &str, expected: &str, value: &Datum) -> SqlError {
    sql_err!(
        sqlstate::DATATYPE_MISMATCH,
        "argument of {} must be type {}, not type {}",
        construct,
        expected,
        type_name_of(value)
    )
}

/// One subscript of an array reference: a bound is absent when omitted and
/// `None` inside when its value is NULL.
#[derive(Clone, Copy)]
struct ReadSubscript {
    lower: Option<Option<i64>>,
    upper: Option<Option<i64>>,
    slice: bool,
}

/// Evaluates a subscript list on an array-typed value the way PostgreSQL
/// does: the whole list addresses one element, or, when any subscript is a
/// slice, one slice in which a plain `[i]` means `[1:i]`. Returns `None` for
/// a base that is not statically an array, which subscripts one at a time.
fn array_subscripts<'a>(
    expression: &Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Option<Datum<'a>>, SqlError> {
    const MAX_DIMENSIONS: usize = 6;
    let mut chain = [None::<&Expr<'a>>; MAX_DIMENSIONS + 1];
    let mut count = 0;
    let mut base = expression;
    while let Expr::Subscript { base: inner, .. } | Expr::Slice { base: inner, .. } = base {
        if count == chain.len() {
            return Ok(None);
        }
        chain[count] = Some(base);
        count += 1;
        base = inner;
    }
    if !matches!(static_type(base, row), Some(ColType::Array(_))) {
        return Ok(None);
    }
    let value = eval_full(base, arena, params, row, hooks)?;
    let bound = |bound: &Expr<'a>| -> Result<Option<i64>, SqlError> {
        match eval_full(bound, arena, params, row, hooks)? {
            Datum::Int2(value) => Ok(Some(i64::from(value))),
            Datum::Int4(value) => Ok(Some(i64::from(value))),
            Datum::Int8(value) => Ok(Some(value)),
            Datum::Null => Ok(None),
            _ => Err(sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "array subscript must have type integer"
            )),
        }
    };
    // The chain runs outermost first; subscripts apply innermost first.
    let mut subscripts = [ReadSubscript {
        lower: None,
        upper: None,
        slice: false,
    }; MAX_DIMENSIONS + 1];
    for (slot, node) in subscripts
        .iter_mut()
        .zip(chain[..count].iter().rev().flatten())
    {
        *slot = match node {
            Expr::Subscript { index, .. } => ReadSubscript {
                lower: None,
                upper: Some(bound(index)?),
                slice: false,
            },
            Expr::Slice { lower, upper, .. } => ReadSubscript {
                lower: lower.map(bound).transpose()?,
                upper: upper.map(bound).transpose()?,
                slice: true,
            },
            _ => unreachable!("the chain holds subscripts"),
        };
    }
    let subscripts = &subscripts[..count];
    let Datum::Array { element, raw } = value else {
        return Ok(Some(Datum::Null));
    };
    let any_null = subscripts
        .iter()
        .any(|subscript| subscript.lower == Some(None) || subscript.upper == Some(None));
    if any_null {
        return Ok(Some(Datum::Null));
    }
    let shape = super::array::shape(raw).expect("array datum invariant");
    let dimensions = shape.dimension_count();
    let empty = || Datum::Array {
        element,
        raw: super::array::EMPTY,
    };
    if !subscripts.iter().any(|subscript| subscript.slice) {
        if dimensions == 0 || dimensions != subscripts.len() {
            return Ok(Some(Datum::Null));
        }
        let mut offset = 0usize;
        for (dimension, subscript) in subscripts.iter().enumerate() {
            let position = subscript
                .upper
                .flatten()
                .expect("element subscripts are set");
            let lower = i64::from(shape.lower_bound(dimension).expect("in range"));
            let upper = i64::from(shape.upper_bound(dimension).expect("in range"));
            if position < lower || position > upper {
                return Ok(Some(Datum::Null));
            }
            offset = offset * shape.dimension(dimension).expect("in range")
                + (position - lower) as usize;
        }
        return Ok(super::array::get(raw, element, offset));
    }
    if dimensions == 0 || subscripts.len() > dimensions {
        return Ok(Some(empty()));
    }
    let mut lower = [0i64; MAX_DIMENSIONS];
    let mut upper = [0i64; MAX_DIMENSIONS];
    for dimension in 0..dimensions {
        let current_lower = i64::from(shape.lower_bound(dimension).expect("in range"));
        let current_upper = i64::from(shape.upper_bound(dimension).expect("in range"));
        let (given_lower, given_upper) = match subscripts.get(dimension) {
            Some(ReadSubscript {
                upper,
                slice: false,
                ..
            }) => (Some(1), upper.flatten()),
            Some(ReadSubscript { lower, upper, .. }) => (lower.flatten(), upper.flatten()),
            None => (None, None),
        };
        lower[dimension] = given_lower.unwrap_or(current_lower).max(current_lower);
        upper[dimension] = given_upper.unwrap_or(current_upper).min(current_upper);
        if lower[dimension] > upper[dimension] {
            return Ok(Some(empty()));
        }
    }
    let mut lengths = [0usize; MAX_DIMENSIONS];
    let ones = [1i32; MAX_DIMENSIONS];
    for dimension in 0..dimensions {
        lengths[dimension] = (upper[dimension] - lower[dimension] + 1) as usize;
    }
    let result = super::array::Shape::new(&lengths[..dimensions], &ones[..dimensions])?;
    let items = super::array::alloc_items(arena, result.element_count())?;
    let mut position = [0i64; MAX_DIMENSIONS];
    position[..dimensions].copy_from_slice(&lower[..dimensions]);
    for item in items.iter_mut() {
        let mut offset = 0usize;
        for (dimension, at) in position.iter().enumerate().take(dimensions) {
            let current_lower = i64::from(shape.lower_bound(dimension).expect("in range"));
            offset = offset * shape.dimension(dimension).expect("in range")
                + (at - current_lower) as usize;
        }
        *item = super::array::get(raw, element, offset).expect("slice within bounds");
        for dimension in (0..dimensions).rev() {
            if position[dimension] < upper[dimension] {
                position[dimension] += 1;
                break;
            }
            position[dimension] = lower[dimension];
        }
    }
    Ok(Some(Datum::Array {
        element,
        raw: super::array::build_shaped(items, result, arena)?,
    }))
}

/// PostgreSQL's 42804 for a jsonb subscript of a type it cannot coerce.
fn jsonb_subscript_mismatch(value: &Datum) -> SqlError {
    crate::sql::error_position::with_hint(
        sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "subscript type {} is not supported",
            type_name_of(value)
        ),
        "jsonb subscript must be coercible to either integer or text.",
    )
}

/// PostgreSQL's 42804 for subscripting a value whose type has no subscripts.
pub(crate) fn not_subscriptable(value: &Datum) -> SqlError {
    sql_err!(
        sqlstate::DATATYPE_MISMATCH,
        "cannot subscript type {} because it does not support subscripting",
        type_name_of(value)
    )
}

fn eval_full_unpositioned<'a>(
    expression: &Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let evaluate = || {
        // Grouped/window results belong to the original plan node. Consume
        // them before a scalar continuation can rebind or execute that call.
        if let Expr::Call { over, .. } = expression {
            let selected = over
                .as_ref()
                .and(hooks.windows)
                .and_then(|(nodes, values)| {
                    nodes.iter().zip(values).find_map(|(node, value)| {
                        core::ptr::eq(*node, expression as *const _).then_some(*value)
                    })
                })
                .or_else(|| {
                    hooks.aggs.and_then(|(nodes, values)| {
                        nodes.iter().zip(values).find_map(|(node, value)| {
                            core::ptr::eq(*node, expression as *const _).then_some(*value)
                        })
                    })
                });
            if let Some(value) = selected {
                return materialize_enum_values(
                    materialize_acl_value(value, hooks, arena)?,
                    hooks.catalog,
                    arena,
                );
            }
        }
        let position = super::query::input_progress::enter_expression(expression)?;
        let bound;
        let expression = if let (
            Some(oid),
            Expr::Call {
                kind,
                name,
                args,
                argument_names,
                variadic,
                star,
                distinct,
                order_by,
                over,
                filter,
                bound_strict,
                source_position,
                ..
            },
        ) = (position.target, *expression)
        {
            bound = Expr::Call {
                kind,
                name,
                bound_oid: Some(oid),
                bound_strict,
                source_position,
                args,
                argument_names,
                variadic,
                star,
                distinct,
                order_by,
                over,
                filter,
            };
            &bound
        } else {
            expression
        };
        // A volatile built-in no journal replays: its identity, by name and
        // arity, for the statement keeping its value across attempts.
        let unowned_call = if !super::query::input_progress::owns_value()
            && super::query::with_active_routine_invocations(|context| context.is_some())
            && let Expr::Call {
                name,
                bound_oid,
                args,
                ..
            } = expression
            && (bound_oid.is_some()
                || !hooks
                    .catalog
                    .is_some_and(|catalog| catalog.has_routine_candidate(name, args.len())))
            && super::catalog::builtin_routine_properties(name, *bound_oid, &[])
                .is_some_and(|(volatile, _)| volatile)
        {
            let mut base = crate::storage::SqlName::EMPTY;
            let parsed = super::identifiers::for_each_qualified_identifier(
                name,
                super::identifiers::IdentifierGrammar::Sql,
                true,
                |identifier| {
                    base = identifier.sql_name()?;
                    Ok(())
                },
            )
            .is_ok();
            let journaled = parsed
                && (matches!(
                    base.as_str(),
                    "nextval"
                        | "currval"
                        | "lastval"
                        | "setval"
                        | "pg_advisory_lock"
                        | "pg_advisory_lock_shared"
                        | "pg_try_advisory_lock"
                        | "pg_try_advisory_lock_shared"
                        | "pg_advisory_xact_lock"
                        | "pg_advisory_xact_lock_shared"
                        | "pg_try_advisory_xact_lock"
                        | "pg_try_advisory_xact_lock_shared"
                        | "pg_advisory_unlock_all"
                ) || super::engine_intrinsic_result_type(base.as_str(), args.len()).is_some());
            (!journaled).then(|| volatile_call_identity(base.as_str(), args.len()))
        } else {
            None
        };
        let run = || {
            let _query_inputs = matches!(
                expression,
                Expr::Subquery(_)
                    | Expr::RowSubquery { .. }
                    | Expr::ArraySubquery(_)
                    | Expr::Exists(_)
                    | Expr::InSubquery { .. }
                    | Expr::QuantifiedSubquery { .. }
            )
            .then(super::query::input_progress::enter_subquery_body);
            let value = materialize_acl_value(
                eval_full_inner(expression, arena, params, row, hooks)?,
                hooks,
                arena,
            )?;
            materialize_enum_values(value, hooks.catalog, arena)
        };
        let bound_set_row = matches!(expression, Expr::Call { name, args, .. }
            if hooks.srf_index.is_some()
                && super::query::is_builtin_set_routine(name)
                && args.iter().all(|argument| matches!(argument, Expr::Param(_))));
        let compute = || {
            if matches!(expression, Expr::Call { .. })
                && !bound_set_row
                && routine_input_handoff(expression, hooks.catalog)
            {
                super::query::input_progress::call(arena, || {
                    let _inputs = super::query::input_progress::enter();
                    run()
                })
            } else {
                run()
            }
        };
        match unowned_call {
            Some(call) => super::query::volatile_value(call, arena, compute),
            None => compute(),
        }
    };
    super::query::input_progress::value(
        super::query::input_progress::expression_site(expression),
        arena,
        evaluate,
    )
}

/// A volatile built-in call's identity among a statement's kept values: its
/// name and argument count (FNV-1a).
fn volatile_call_identity(name: &str, arity: usize) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in name.bytes().chain((arity as u64).to_le_bytes()) {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

pub(crate) fn bound_literal_value<'a>(
    value: crate::sql::ast::BoundLiteralValue<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    match value {
        crate::sql::ast::BoundLiteralValue::CheckedArrayInput(encoded) => {
            super::type_inputs::value(encoded, arena)
        }
        crate::sql::ast::BoundLiteralValue::CachedDefault(encoded)
        | crate::sql::ast::BoundLiteralValue::Folded(encoded) => {
            let mut values = [Datum::Null];
            let width = super::exec::decode_projected_row_into(encoded, arena, &mut values)?;
            debug_assert_eq!(width, 1, "cached default contains one encoded value");
            Ok(values[0])
        }
    }
}

/// `expression`, an `IN`, `ANY` or `ALL` subquery, over its run `list`.
fn eval_subquery_list<'a>(
    expression: &Expr<'a>,
    list: SubqueryList<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    match *expression {
        Expr::InSubquery {
            operand, negated, ..
        } => {
            validate_cstring_subquery_comparison("=", operand, list.column_types, row, hooks)?;
            let witness = list.witness;
            let collations = effective_quantified_collations(
                operand,
                list.collations,
                row,
                hooks.catalog,
                arena,
            )?;
            // Coerce the operand to the subquery's column type first: PostgreSQL
            // type-checks `x IN (...)` regardless of the set's contents, so a
            // string literal that cannot become the column type errors even
            // against an empty or all-NULL set.
            let v = single_column_row_constructor(
                operand,
                eval_full(operand, arena, params, row, hooks)?,
            );
            let v = coerce_unknown(v, &witness)?;
            // Resolve `=` against a single-column subquery's declared output
            // type even when it is empty or yields only NULLs, as PostgreSQL
            // does while analysing the query.
            // A record compares with `record_eq`, whose field types are
            // checked against each member below; a named composite's type
            // witness carries no fields.
            let record =
                |value: &Datum<'_>| matches!(value, Datum::Record(_) | Datum::Composite { .. });
            if !v.is_null() && !witness.is_null() && !record(&v) && !record(&witness) {
                quantified_comparison(
                    BinaryOp::Eq,
                    v,
                    witness,
                    operand.is_row_constructor(),
                    collations,
                    hooks.catalog,
                    arena,
                )
                .map_err(|error| crate::sql::error_position::operator_at_node(error, expression))?;
            }
            // A bit string is comparable only to another bit string; reject a
            // bit-vs-other membership test up front (PostgreSQL type-checks the
            // operand against the column type even over an empty set).
            if matches!(v, Datum::Bit { .. }) && !matches!(witness, Datum::Bit { .. } | Datum::Null)
            {
                return Err(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "operator does not exist: bit = {}",
                    type_name_of(&witness)
                ));
            }
            // `x IN (subquery)` is `x = ANY (subquery)`. Over an empty set the
            // result is a constant FALSE (TRUE for NOT IN) regardless of x —
            // even a NULL x — so the empty case precedes the null short-circuit.
            if list.values.is_empty()
                && list.probe.is_none_or(|probe| {
                    // SAFETY: probe contexts are statement-arena allocations
                    // and the hook containing this pointer cannot outlive that
                    // arena.
                    unsafe { probe.as_ref() }.is_empty()
                })
            {
                return Ok(Datum::Bool(negated));
            }
            if v.is_null() {
                return Ok(Datum::Null);
            }
            let mut saw_null = list.saw_null;
            for member in list.values {
                if member.is_null() {
                    continue;
                }
                let l = coerce_unknown(v, member)?;
                let r = coerce_unknown(*member, &l)?;
                match quantified_comparison(
                    BinaryOp::Eq,
                    l,
                    r,
                    operand.is_row_constructor(),
                    collations,
                    hooks.catalog,
                    arena,
                )? {
                    Datum::Bool(true) => return Ok(Datum::Bool(!negated)),
                    Datum::Bool(false) => {}
                    Datum::Null => saw_null = true,
                    _ => unreachable!("equality returns boolean or NULL"),
                }
            }
            if let Some(probe) = list.probe {
                // SAFETY: see the lifetime invariant on `SubqueryList::probe`.
                let (matched, unknown) = unsafe { probe.as_ref() }.probe(
                    v,
                    QuantifiedColumns {
                        row_constructor: operand.is_row_constructor(),
                        collations,
                    },
                    hooks.catalog,
                    arena,
                )?;
                if matched {
                    return Ok(Datum::Bool(!negated));
                }
                saw_null |= unknown;
            }
            Ok(if saw_null {
                Datum::Null
            } else {
                Datum::Bool(negated)
            })
        }
        Expr::QuantifiedSubquery {
            operand,
            operator,
            all,
            ..
        } => {
            let operator_name = operator.operator_name().ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "quantified comparison has no operator name"
                )
            })?;
            validate_cstring_subquery_comparison(
                operator_name,
                operand,
                list.column_types,
                row,
                hooks,
            )?;
            if let [column_type] = list.column_types {
                validate_quantified_pattern(operator, operand, *column_type, row, hooks).map_err(
                    |error| crate::sql::error_position::operator_at_node(error, expression),
                )?;
            }
            let value = if list.values.is_empty() && list.probe.is_none() {
                // An empty scan has no row on which to run the test expression.
                // Resolve its comparison from the declared operand type.
                quantified_operand_witness(operand, arena, row, hooks)?
            } else {
                materialize_named_composite(
                    single_column_row_constructor(
                        operand,
                        eval_full(operand, arena, params, row, hooks)?,
                    ),
                    hooks,
                    arena,
                )?
            };
            // A comparison converts an unknown operand to the column's type;
            // a pattern operator resolves on the types as they are.
            let value = if matches!(
                operator,
                BinaryOp::Eq
                    | BinaryOp::NotEq
                    | BinaryOp::Lt
                    | BinaryOp::LtEq
                    | BinaryOp::Gt
                    | BinaryOp::GtEq
            ) {
                coerce_unknown(value, &list.witness)?
            } else {
                value
            };
            let collations = effective_quantified_collations(
                operand,
                list.collations,
                row,
                hooks.catalog,
                arena,
            )?;
            // Resolve the operator against the subquery's declared output
            // type even when it is empty or yields only NULLs.
            let _ = quantified_comparison(
                operator,
                value,
                list.witness,
                operand.is_row_constructor(),
                collations,
                hooks.catalog,
                arena,
            )
            .map_err(|error| crate::sql::error_position::operator_at_node(error, expression))?;
            let mut saw_unknown = false;
            for member in list.values {
                let left = coerce_unknown(value, member)?;
                let right = coerce_unknown(*member, &left)?;
                match quantified_comparison(
                    operator,
                    left,
                    right,
                    operand.is_row_constructor(),
                    collations,
                    hooks.catalog,
                    arena,
                )? {
                    Datum::Bool(true) if !all => return Ok(Datum::Bool(true)),
                    Datum::Bool(false) if all => return Ok(Datum::Bool(false)),
                    Datum::Null => saw_unknown = true,
                    Datum::Bool(_) => {}
                    _other => {
                        return Err(sql_err!(
                            sqlstate::WRONG_OBJECT_TYPE,
                            "op ANY/ALL (array) requires operator to yield boolean"
                        ));
                    }
                }
            }
            if let Some(probe) = list.probe {
                // SAFETY: see the lifetime invariant on `SubqueryList::probe`.
                let result = unsafe { probe.as_ref() }.quantify(
                    value,
                    operator,
                    all,
                    QuantifiedColumns {
                        row_constructor: operand.is_row_constructor(),
                        collations,
                    },
                    hooks.catalog,
                    arena,
                )?;
                match result {
                    Datum::Bool(true) if !all => return Ok(result),
                    Datum::Bool(false) if all => return Ok(result),
                    Datum::Null => saw_unknown = true,
                    Datum::Bool(_) => {}
                    _ => unreachable!("subquery quantifier returns boolean or NULL"),
                }
            }
            Ok(if saw_unknown {
                Datum::Null
            } else {
                Datum::Bool(all)
            })
        }
        _ => unreachable!("only IN, ANY and ALL subqueries have a list"),
    }
}

fn quantified_operand_witness<'a>(
    operand: &Expr<'a>,
    arena: &'a Arena,
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let field = |expression: &Expr<'a>| {
        Ok::<_, SqlError>(super::types::RecordField {
            name: "",
            type_oid: expression_type_identity(expression, row, hooks)?.record_field_oid(),
            type_mod: expression_type_mod(expression, row),
            value: match expression {
                Expr::Str(text) => Datum::Text(text),
                _ => Datum::Null,
            },
        })
    };
    match row_constructor_fields(operand) {
        Some([single]) => typed_field_value(&field(single)?, hooks.catalog, arena),
        Some(columns) => {
            let mut fields = crate::mem::arena::ArenaList::new(arena);
            for column in columns {
                fields.push(field(column)?).map_err(|_| arena_full())?;
            }
            Ok(Datum::Record(fields.as_slice()))
        }
        None => typed_field_value(&field(operand)?, hooks.catalog, arena),
    }
}

/// Evaluates the `IN`, `ANY` or `ALL` subquery `expression` over the lists
/// `executor` hands over, as PostgreSQL's subplan scans its rows: it stops
/// at the first list that decides the result, and otherwise ends at
/// `exhausted` (NULL when a comparison was unknown). Over no rows the
/// result is the empty set's, with its type checks.
#[allow(clippy::too_many_arguments)]
fn eval_list_subquery<'a>(
    expression: &Expr<'a>,
    exhausted: bool,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
    run: impl FnOnce(&mut ListVisitor<'_, 'a>) -> Result<Option<SubqueryList<'a>>, SqlError>,
) -> Result<Option<Datum<'a>>, SqlError> {
    let node = (expression as *const Expr).cast();
    let mut decided = None;
    let mut unknown = false;
    let mut visited = false;
    let sublink = crate::sql::query::enter_sublink_of(expression);
    let description = run(&mut |list| {
        visited = true;
        match eval_subquery_list(
            expression,
            SubqueryList { node, ..list },
            arena,
            params,
            row,
            hooks,
        )? {
            Datum::Bool(result) if result == exhausted => Ok(true),
            Datum::Null => {
                unknown = true;
                Ok(true)
            }
            result => {
                decided = Some(result);
                Ok(false)
            }
        }
    });
    drop(sublink);
    let Some(description) = description? else {
        return Ok(None);
    };
    if let Some(result) = decided {
        return Ok(Some(result));
    }
    if !visited {
        return eval_subquery_list(
            expression,
            SubqueryList {
                node,
                ..description
            },
            arena,
            params,
            row,
            hooks,
        )
        .map(Some);
    }
    Ok(Some(if unknown {
        Datum::Null
    } else {
        Datum::Bool(exhausted)
    }))
}

fn eval_full_inner<'a>(
    expression: &Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    // A rewritten copy of a sublink (a condition placed on a join or scan)
    // reads the slot of the one it copies.
    if let Some(deferred) = hooks
        .subs
        .and_then(|subs| DeferredSubquery::find(subs.deferred, expression))
        && hooks.subs.is_some_and(|subs| {
            !subs
                .scalars
                .iter()
                .any(|(node, _, _)| core::ptr::eq(*node, expression))
        })
    {
        let scalars;
        // A subquery run for this row reaches the statement's slots for the
        // uncorrelated subqueries nested in it.
        let mut scope = None;
        let outer = StatementSubqueryScope::wrap(
            row,
            hooks.subs.map(|subs| subs.statement).unwrap_or_default(),
            &mut scope,
        );
        // A correlated list subquery, run for each row, compares its rows
        // as they come.
        if let (
            DeferredRunner::Executor(executor),
            None,
            Expr::InSubquery {
                negated: exhausted, ..
            }
            | Expr::QuantifiedSubquery { all: exhausted, .. },
        ) = (deferred.executor, deferred.cache, expression)
        {
            return eval_list_subquery(
                expression,
                *exhausted,
                arena,
                params,
                row,
                hooks,
                |visit| {
                    executor
                        .evaluate_list(expression, arena, params, outer, hooks.sequences, visit)
                        .map(Some)
                },
            )
            .map(|result| result.expect("a correlated list always returns its description"));
        }
        if let (
            DeferredRunner::Executor(executor),
            Some(cache),
            Expr::QuantifiedSubquery { all, operator, .. },
        ) = (deferred.executor, deferred.cache, expression)
            && (*all || *operator != BinaryOp::Eq)
            && cache.get().saved.is_none()
            && let Some(result) =
                eval_list_subquery(expression, *all, arena, params, row, hooks, |visit| {
                    executor.evaluate_scanned_list(
                        expression,
                        arena,
                        params,
                        outer,
                        hooks.sequences,
                        ScannedList {
                            owner: deferred.owner,
                            cache,
                            origin: deferred.origin,
                        },
                        visit,
                    )
                })?
        {
            return Ok(result);
        }
        let sublink = crate::sql::query::enter_sublink_of(expression);
        let evaluated = deferred.evaluate(expression, arena, params, outer, hooks);
        drop(sublink);
        let values = match evaluated? {
            SubqueryResult::Scalar { value, witness } => {
                scalars = [(expression as *const Expr, value, witness)];
                SubqueryValues {
                    scalars: &scalars,
                    lists: &[],
                    deferred: &[],
                    statement: StatementScope::default(),
                    bindings: &[],
                    correlated: None,
                }
            }
            // The operand reads the query's other subqueries, so it is
            // evaluated against the query's own hooks.
            SubqueryResult::List(list) => {
                return eval_subquery_list(
                    expression,
                    SubqueryList {
                        node: (expression as *const Expr).cast(),
                        ..list
                    },
                    arena,
                    params,
                    row,
                    hooks,
                );
            }
        };
        return eval_full_inner(
            expression,
            arena,
            params,
            row,
            &EvalHooks {
                subs: Some(&values),
                ..*hooks
            },
        );
    }
    if let Some(executor) = hooks.subquery_executor
        && matches!(
            expression,
            Expr::Subquery(_)
                | Expr::RowSubquery { .. }
                | Expr::ArraySubquery(_)
                | Expr::Exists(_)
                | Expr::InSubquery { .. }
                | Expr::QuantifiedSubquery { .. }
        )
        && hooks.subs.is_none_or(|subs| {
            !subs
                .scalars
                .iter()
                .any(|(node, _, _)| core::ptr::eq(*node, expression))
                && !subs
                    .lists
                    .iter()
                    .any(|list| core::ptr::eq(list.node, (expression as *const Expr).cast()))
        })
    {
        let mut scope = None;
        let outer = StatementSubqueryScope::wrap(
            row,
            hooks.subs.map(|subs| subs.statement).unwrap_or_default(),
            &mut scope,
        );
        if let Expr::InSubquery { negated, .. } | Expr::QuantifiedSubquery { all: negated, .. } =
            expression
        {
            return eval_list_subquery(expression, *negated, arena, params, row, hooks, |visit| {
                executor
                    .evaluate_list(expression, arena, params, outer, hooks.sequences, visit)
                    .map(Some)
            })
            .map(|result| result.expect("a list executor always returns its description"));
        }
        let sublink = crate::sql::query::enter_sublink_of(expression);
        let result = executor.evaluate(expression, arena, params, outer, hooks.sequences);
        drop(sublink);
        let result = result?;
        let mut scalars = [(expression as *const Expr, Datum::Null, Datum::Null)];
        let mut lists = [SubqueryList {
            node: core::ptr::null(),
            values: &[],
            probe: None,
            saw_null: false,
            witness: Datum::Null,
            column_types: &[],
            collations: &[],
        }];
        let values = match result {
            SubqueryResult::Scalar { value, witness } => {
                scalars[0].1 = value;
                scalars[0].2 = witness;
                SubqueryValues {
                    scalars: &scalars,
                    lists: &[],
                    deferred: &[],
                    statement: StatementScope::default(),
                    bindings: &[],
                    correlated: None,
                }
            }
            SubqueryResult::List(list) => {
                lists[0] = SubqueryList {
                    node: (expression as *const Expr).cast(),
                    ..list
                };
                SubqueryValues {
                    scalars: &[],
                    lists: &lists,
                    deferred: &[],
                    statement: StatementScope::default(),
                    bindings: &[],
                    correlated: None,
                }
            }
        };
        return eval_full_inner(
            expression,
            arena,
            params,
            row,
            &EvalHooks {
                subs: Some(&values),
                ..*hooks
            },
        );
    }
    if let Some(set) = hooks.project_sets.and_then(|sets| {
        sets.iter()
            .find(|set| set.node.is_some_and(|node| core::ptr::eq(node, expression)))
    }) && let Some(index) = set.fixed_index.or(hooks.srf_index)
    {
        return Ok(set.values.get(index - 1).copied().unwrap_or(Datum::Null));
    }
    // GROUPING(arg, ...): each argument contributes one bit (1 if that column
    // is NOT part of the current grouping set), most significant first.
    if let Expr::Call { name, args, .. } = expression
        && name.eq_ignore_ascii_case("grouping")
    {
        if args.len() >= i32::BITS as usize {
            return Err(sql_err!(
                sqlstate::TOO_MANY_ARGUMENTS,
                "GROUPING must have fewer than 32 arguments"
            ));
        }
        let Some((exprs, _, mask)) = hooks.group else {
            return Err(sql_err!(
                sqlstate::GROUPING_ERROR,
                "GROUPING must be used with grouping sets or GROUP BY"
            ));
        };
        let mut result = 0i32;
        for arg in args.iter() {
            let idx = exprs
                .iter()
                .position(|g| **g == **arg || same_resolved_column(row, g, arg))
                .ok_or_else(|| {
                sql_err!(sqlstate::GROUPING_ERROR, "arguments to GROUPING must be grouping expressions of the associated query level")
            })?;
            let grouped = mask.contains(idx);
            result = (result << 1) | i32::from(!grouped);
        }
        return Ok(Datum::Int4(result));
    }
    // Group-key substitution: any expression equal to a GROUP BY key
    // evaluates to the group's value. Column references match by resolved
    // identity too, so `t.a` finds the key spelled `a`.
    if let Some((exprs, values, _mask)) = hooks.group {
        for (g, v) in exprs.iter().zip(values) {
            if **g == *expression || same_resolved_column(row, g, expression) {
                return Ok(*v);
            }
        }
    }
    match *expression {
        Expr::BoundLiteral { value, .. } => bound_literal_value(value, arena),
        Expr::BoundDefault { expression, .. } => eval_full(expression, arena, params, row, hooks),
        Expr::Null => Ok(Datum::Null),
        // A whole-row value: NULL for an outer-join null row, else a non-null
        // Preserve the table field layout for composite evaluation and output.
        Expr::WholeRow(table) => match row.whole_row_fields(table, arena)? {
            // A function scan's whole row is its single scalar column.
            Some(fields) if row.whole_row_is_scalar(table) => {
                Ok(fields.first().map(|f| f.value).unwrap_or(Datum::Null))
            }
            Some(fields) => Ok(whole_row_value(row, hooks.catalog, table, fields)),
            None => Ok(Datum::Null), // outer-join null row
        },
        Expr::Bool(b) => Ok(Datum::Bool(b)),
        Expr::Int(v) => Ok(if let Ok(small) = i32::try_from(v) {
            Datum::Int4(small)
        } else {
            Datum::Int8(v)
        }),
        Expr::Float(v) => Ok(Datum::Float8(v)),
        Expr::NumericLit(s) => Ok(Datum::Numeric(Numeric::parse(s, arena)?)),
        Expr::Str(s) => Ok(Datum::Text(s)),
        Expr::BitLit(s) => Ok(Datum::Bit {
            bits: cast::parse_bits_text(s, arena)?,
            varying: false,
        }),
        Expr::Column { qualifier, name } => match row.lookup(qualifier, name) {
            Ok(Datum::Null) if let Some(qualifier) = qualifier => {
                row.check_unassigned_row_field(qualifier, name, hooks.catalog, arena)?;
                Ok(Datum::Null)
            }
            Ok(v) => materialize_named_composite(v, hooks, arena),
            // A bare name that is not a column but names a FROM item is a
            // whole-row reference (`SELECT t FROM t`, `row_to_json(r)`).
            Err(e) if qualifier.is_none() && e.sqlstate == sqlstate::UNDEFINED_COLUMN => {
                match row.whole_row_fields(name, arena) {
                    Ok(Some(fields)) if row.whole_row_is_scalar(name) => {
                        Ok(fields.first().map(|f| f.value).unwrap_or(Datum::Null))
                    }
                    Ok(Some(fields)) => Ok(whole_row_value(row, hooks.catalog, name, fields)),
                    Ok(None) => Ok(Datum::Null),
                    Err(_) => Err(crate::sql::error_position::column_reference(
                        e, qualifier, name,
                    )),
                }
            }
            Err(e) => Err(crate::sql::error_position::column_reference(
                e, qualifier, name,
            )),
        },
        Expr::RoutineParam {
            qualifier,
            name,
            index,
            source,
        } => match match source.collision() {
            crate::sql::ast::ParameterCollision::Parameter => Err(parameter_wins()),
            _ => row.lookup(qualifier, name),
        } {
            Ok(_) if source.collision() == crate::sql::ast::ParameterCollision::Ambiguous => {
                Err(ambiguous_procedural_reference(qualifier, name))
            }
            Ok(value) => materialize_named_composite(value, hooks, arena),
            Err(error)
                if error.sqlstate == sqlstate::UNDEFINED_COLUMN
                    || error.sqlstate == sqlstate::UNDEFINED_TABLE =>
            {
                let value = params.get(index as usize - 1).copied().ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_PARAMETER,
                        "there is no parameter ${}",
                        index
                    )
                })?;
                if source != crate::sql::ast::ParameterSource::SqlRoutineField {
                    return Ok(value);
                }
                match materialize_named_composite(value, hooks, arena)? {
                    Datum::Null => Ok(Datum::Null),
                    Datum::Record(fields) | Datum::Composite { fields, .. } => fields
                        .iter()
                        .find(|field| field.name.eq_ignore_ascii_case(name))
                        .map(|field| field.value)
                        .ok_or(error),
                    _ => Err(error),
                }
            }
            Err(error) => Err(error),
        },
        Expr::SchemaColumn {
            schema,
            table,
            name,
        } => {
            // PostgreSQL positions a three-part reference at its start.
            let positioned =
                |error| crate::sql::error_position::column_reference(error, Some(schema), name);
            if row.is_empty_scope() {
                return Err(positioned(empty_scope_column_error(Some(table), name)));
            }
            // A three-part reference resolves through a composed
            // `schema.table` qualifier: only an unaliased FROM entry whose
            // base table really lives in that schema answers to it, exactly
            // as PostgreSQL binds these — and it disambiguates two
            // same-named tables from different schemas.
            let composed = arena
                .alloc_str(crate::stack_format!(130, "{}.{}", schema, table).as_str())
                .map_err(|_| arena_full())?;
            let value = row.lookup(Some(composed), name).map_err(positioned)?;
            materialize_named_composite(value, hooks, arena)
        }
        Expr::RecursiveState {
            qualifier, index, ..
        } => row.recursive_state(qualifier, index as usize),
        Expr::OuterAggregate { call, .. } => {
            let value = row.outer_aggregate(call).ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "outer-level aggregate is evaluated outside its query's groups"
                )
            })?;
            materialize_enum_values(
                materialize_acl_value(value, hooks, arena)?,
                hooks.catalog,
                arena,
            )
        }
        Expr::Param(n) => params.get(n as usize - 1).copied().ok_or_else(|| {
            sql_err!(
                sqlstate::UNDEFINED_PARAMETER,
                "there is no parameter ${}",
                n
            )
        }),
        Expr::Unary {
            operator, operand, ..
        } => {
            require_node_builtin_execute(expression, row, hooks)?;
            // The prefix arithmetic operators compute exactly what their
            // functions do, so they run the same code rather than a second copy.
            if let Some(function) = operator.arithmetic_function() {
                return call(
                    function,
                    &[operand],
                    CallSyntax::ordinary(),
                    arena,
                    params,
                    row,
                    hooks,
                );
            }
            let v = eval_full(operand, arena, params, row, hooks)?;
            unary(operator, v, arena).map_err(|error| {
                if operator == UnaryOp::Not && error.sqlstate == sqlstate::DATATYPE_MISMATCH {
                    crate::sql::error_position::at_expression(error, operand)
                } else {
                    error
                }
            })
        }
        Expr::Binary {
            operator: BinaryOp::And,
            left,
            right,
            ..
        } => {
            // PostgreSQL simplifies `x AND FALSE` to FALSE and short-circuits a
            // scan qual in a cost order that is not fixed, so a FALSE operand
            // determines the result even when the *other* operand would error at
            // runtime. Match that: a definite FALSE on either side yields FALSE
            // and absorbs the sibling's runtime error. A constant erroring
            // operand still errors — `check_constant_errors` surfaces it before
            // we get here, so anything that reaches this point is per-row.
            eval_logic_short_circuit(BinaryOp::And, left, right, arena, params, row, hooks)
        }
        Expr::Binary {
            operator: BinaryOp::Or,
            left,
            right,
            ..
        } => {
            // Dual of AND: a definite TRUE on either side yields TRUE and
            // absorbs the sibling's runtime error (PostgreSQL's `x OR TRUE`).
            eval_logic_short_circuit(BinaryOp::Or, left, right, arena, params, row, hooks)
        }
        Expr::Binary {
            operator,
            left,
            right,
            ..
        } => eval_binary_expression(
            BinaryExpression {
                operator,
                left,
                right,
                search_catalog: true,
                nulls: OperatorNulls::RoutineStrictness,
            },
            arena,
            params,
            row,
            hooks,
        ),
        Expr::Cast {
            operand,
            type_name,
            type_mod,
            binding,
            context,
            ..
        } => {
            let coercion = DomainCoercion::of_cast(context);
            let array_target = ColType::from_sql_name(type_name).or_else(|| {
                let catalog = hooks.catalog?;
                constructor_type_from_oid(catalog.user_type_oid(type_name)?, &|oid| {
                    catalog.domain_base_type(oid)
                })
            });
            let constructor_element = match (operand, array_target) {
                (Expr::Array(_), Some(ColType::Array(element))) => Some(element),
                _ => None,
            };
            let mut v = if let (Expr::Array(items), Some(element)) = (operand, constructor_element)
            {
                eval_array_constructor(
                    items,
                    Some(element),
                    type_mod,
                    binding,
                    context,
                    arena,
                    params,
                    row,
                    hooks,
                )?
            } else {
                eval_full(operand, arena, params, row, hooks)?
            };
            let source_identity = || match constructor_element {
                Some(element) => Ok(ExpressionTypeIdentity::Known(element.array_oid())),
                None => expression_type_identity(operand, row, hooks),
            };
            if let Some(nonarray) = super::types::unchanged_polymorphic_cast(type_name) {
                if nonarray {
                    reject_polymorphic_array(source_identity()?.routine_argument_oid(), type_name)?;
                }
                return Ok(v);
            }
            let target_type = ColType::from_sql_name(type_name);
            if let Some(ColType::Pseudo(kind)) = target_type {
                let source_oid = source_identity()?.routine_argument_oid();
                // An input-function refusal of an untyped literal points at
                // the literal.
                return pseudo_type_cast(kind, v, source_oid, arena).map_err(|error| {
                    if source_oid == super::types::oid::UNKNOWN
                        && error.sqlstate == sqlstate::FEATURE_NOT_SUPPORTED
                    {
                        crate::sql::error_position::at_expression(error, operand)
                    } else {
                        error
                    }
                });
            }
            // `cstring` converts only to the string types, element by element
            // for arrays; an array constructor converts each `cstring` item.
            let accepts_cstring = |target: Option<ColType>| {
                matches!(
                    target,
                    Some(
                        ColType::Text
                            | ColType::Varchar
                            | ColType::Bpchar
                            | ColType::Name
                            | ColType::Pseudo(super::types::PseudoType::Cstring)
                    )
                )
            };
            if let (Expr::Array(items), Some(element)) = (operand, constructor_element)
                && !accepts_cstring(Some(element.to_coltype()))
            {
                for item in *items {
                    if matches!(item, Expr::Cast { .. } | Expr::Call { .. })
                        && expression_type_identity(item, row, hooks)?.routine_argument_oid()
                            == super::types::oid::CSTRING
                    {
                        return Err(sql_err!(
                            sqlstate::CANNOT_COERCE,
                            "cannot cast type cstring to {}",
                            element.to_coltype().name()
                        ));
                    }
                }
            }
            if let Some(ColType::Array(element)) = target_type
                && !accepts_cstring(Some(element.to_coltype()))
                && source_identity()?.routine_argument_oid() == super::types::oid::CSTRING_ARRAY
            {
                return Err(sql_err!(
                    sqlstate::CANNOT_COERCE,
                    "cannot cast type cstring[] to {}",
                    ColType::Array(element).name()
                ));
            }
            if source_identity()?.routine_argument_oid() == super::types::oid::CSTRING
                && !accepts_cstring(target_type)
            {
                let error = match target_type {
                    Some(target) => sql_err!(
                        sqlstate::CANNOT_COERCE,
                        "cannot cast type cstring to {}",
                        target.name()
                    ),
                    None => sql_err!(
                        sqlstate::CANNOT_COERCE,
                        "cannot cast type cstring to {}",
                        type_name
                    ),
                };
                return Err(error);
            }
            if ColType::from_sql_name(type_name) == Some(ColType::PgNodeTree)
                && !v.is_null()
                && source_identity()?.routine_argument_oid() != super::types::oid::PG_NODE_TREE
            {
                return Err(sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "cannot accept a value of type pg_node_tree"
                ));
            }
            if binding == CastBinding::Resolve
                && let Some(catalog) = hooks.catalog
            {
                let source_oid = source_identity()?.routine_argument_oid();
                let target_oid = ColType::from_sql_name(type_name)
                    .map(ColType::oid)
                    .or_else(|| catalog.user_type_oid(type_name));
                if constructor_element.is_some()
                    && type_mod == -1
                    && target_oid == Some(source_oid)
                    && matches!(
                        target_oid.and_then(crate::storage::NamedTypeKind::from_oid),
                        Some((_, _, true))
                    )
                {
                    return Ok(v);
                }
                if let Some(target_oid) = target_oid
                    && source_oid != target_oid
                    && let Some(value) = catalog.cast_defined(
                        source_oid,
                        target_oid,
                        type_mod,
                        v,
                        defined_cast_context(context),
                        coercion_input_collation(operand, row, hooks.catalog)?,
                        arena,
                        hooks.sequences,
                    )?
                {
                    if type_mod != -1
                        && let Some(target) = ColType::from_sql_name(type_name)
                    {
                        return super::exec::apply_coercion_typmod(
                            value, target, type_mod, coercion, arena,
                        );
                    }
                    return Ok(value);
                }
            }
            require_node_builtin_execute(expression, row, hooks)?;
            if let Some(target @ (ColType::Int2 | ColType::Int2Vector | ColType::OidVector)) =
                ColType::from_sql_name(type_name)
            {
                let source_oid = source_identity()?.routine_argument_oid();
                validate_catalog_reference_cast(source_oid, target)?;
            }
            let catalog_text = matches!(v, Datum::CompositeText { .. })
                || matches!(
                    v,
                    Datum::Array { element, .. }
                        if matches!(element.to_coltype(), ColType::Composite(_))
                );
            if matches!(
                ColType::from_sql_name(type_name),
                Some(ColType::Text | ColType::Varchar | ColType::Bpchar | ColType::Name)
            ) && catalog_text
            {
                let catalog = hooks.catalog.ok_or_else(|| {
                    sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "named composite catalog access is unavailable"
                    )
                })?;
                v = materialize_composite_text_output(v, catalog, arena)?;
            }
            if let Some(target) = ColType::from_sql_name(type_name)
                && target.is_reg_object()
            {
                return regobject_cast(v, target, hooks.catalog, arena);
            }
            if let Some(ColType::Array(element)) = ColType::from_sql_name(type_name)
                && element.is_catalog_reference()
            {
                return reg_array_cast(v, element, hooks.catalog, arena);
            }
            // `::regtype` resolves a type name to the type and renders its
            // canonical SQL name (`'varchar(5)'::regtype` is `character
            // varying`); an OID renders the type it names, an unknown OID
            // renders as the number and OID 0 as `-`, as PostgreSQL has it.
            if type_name.eq_ignore_ascii_case("regtype") {
                return regtype_cast(v, hooks.catalog, arena);
            }
            // integer -> bit(n): the low n bits, right-aligned. This is
            // PostgreSQL's int-to-bit conversion, distinct from bit-string
            // length coercion (which left-aligns), so it is handled here where
            // the source type is known.
            if let Some(ct @ ColType::Bit { varying }) = ColType::from_sql_name(type_name)
                && matches!(v, Datum::Int4(_) | Datum::Oid(_) | Datum::Int8(_))
            {
                let n = match crate::sql::types::TypeMod::decode(ct, type_mod) {
                    crate::sql::types::TypeMod::BitLength(n) => n,
                    _ => 1,
                };
                let value = match v {
                    Datum::Int2(x) => x as u16 as u64,
                    Datum::Int4(x) => x as u32 as u64,
                    Datum::Oid(x) => u64::from(x),
                    Datum::Int8(x) => x as u64,
                    _ => unreachable!(),
                };
                return Ok(Datum::Bit {
                    bits: int_to_bits(value, n, arena)?,
                    varying,
                });
            }
            // Base-type lookup deliberately has no catalog dependency. Route
            // any other type spelling through the one catalog-aware cast hook:
            // domains, enums, and their automatically-created array types all
            // resolve and validate there.
            if ColType::from_sql_name(type_name).is_none() {
                if let Some(cat) = hooks.catalog
                    && let Some(value) =
                        cat.cast_user_type(type_name, v, coercion, arena, hooks.sequences)?
                {
                    return Ok(value);
                }
                return Err(crate::sql::type_name_miss::TypeNameMiss::of_written(
                    type_name,
                    |schema| {
                        hooks
                            .catalog
                            .is_none_or(|catalog| catalog.type_schema_exists(schema))
                    },
                )
                .error());
            }
            let v = match operand {
                Expr::Str(subject) => with_input_subject(subject, || cast(v, type_name, arena))?,
                _ => cast(v, type_name, arena)?,
            };
            let v = if let Some(target) = ColType::from_sql_name(type_name)
                && matches!(target, ColType::AclItem | ColType::Array(ArrElem::AclItem))
                && !v.is_null()
            {
                let catalog = hooks.catalog.ok_or_else(|| {
                    sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "aclitem role catalog access is unavailable"
                    )
                })?;
                match v {
                    Datum::Text(value) => {
                        Datum::AclItem(crate::sql::acl::from_text(value, catalog, arena)?)
                    }
                    Datum::AclItem(_) => v,
                    Datum::Array {
                        element: ArrElem::AclItem,
                        raw,
                    } => {
                        let count = super::array::len(raw);
                        let items = arena
                            .alloc_slice_with(count, |_| Datum::Null)
                            .map_err(|_| arena_full())?;
                        for (item, value) in items
                            .iter_mut()
                            .zip(super::array::elements(raw, ArrElem::AclItem))
                        {
                            *item = match value {
                                Datum::Text(value) => Datum::AclItem(crate::sql::acl::from_text(
                                    value, catalog, arena,
                                )?),
                                item @ Datum::AclItem(_) => item,
                                Datum::Null => Datum::Null,
                                _ => {
                                    unreachable!("aclitem array decoder preserves its element type")
                                }
                            };
                        }
                        Datum::Array {
                            element: ArrElem::AclItem,
                            raw: super::array::build_shaped(
                                items,
                                super::array::shape(raw).expect("validated array shape"),
                                arena,
                            )?,
                        }
                    }
                    _ => unreachable!("aclitem cast returns its declared type"),
                }
            } else {
                v
            };
            // `::numeric(p,s)` / `::varchar(n)`: an explicit cast truncates
            // an over-length string, an implicit one rejects it as a column
            // assignment does.
            if type_mod != -1
                && let Some(ct) = ColType::from_sql_name(type_name)
            {
                return super::exec::apply_coercion_typmod(v, ct, type_mod, coercion, arena);
            }
            Ok(v)
        }
        Expr::Collate { operand, .. } => eval_full(operand, arena, params, row, hooks),
        Expr::IsNull { operand, negated } => {
            let v = eval_full(operand, arena, params, row, hooks)?;
            // A row `IS NULL` is true only when *every* field is null, and
            // `IS NOT NULL` only when every field is non-null — so a mixed row
            // is false for both (PostgreSQL's row null-test, not a plain
            // negation).
            let fields = match v {
                Datum::Record(fields) | Datum::Composite { fields, .. } => Some(fields),
                Datum::CompositeText {
                    slot,
                    physical_fields,
                    text,
                } => {
                    let catalog = hooks.catalog.ok_or_else(|| {
                        sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "named composite catalog access is unavailable"
                        )
                    })?;
                    match catalog.materialize_composite(slot, physical_fields, text, arena)? {
                        Datum::Composite { fields, .. } => Some(fields),
                        _ => unreachable!("catalog materializes named composites"),
                    }
                }
                _ => None,
            };
            if let Some(fields) = fields {
                let result = if negated {
                    fields.iter().all(|f| !f.value.is_null())
                } else {
                    fields.iter().all(|f| f.value.is_null())
                };
                return Ok(Datum::Bool(result));
            }
            Ok(Datum::Bool(v.is_null() != negated))
        }
        Expr::Call {
            kind,
            name,
            bound_oid,
            bound_strict,
            args,
            argument_names,
            variadic,
            star,
            distinct,
            ..
        } => {
            let mut selected_builtin = None;
            let qualified_candidate =
                !star && !is_sql_syntax_call(expression) && hooks.catalog.is_some();
            if bound_oid.is_some() || qualified_candidate {
                let catalog = hooks.catalog.ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "captured routine catalog is unavailable"
                    )
                })?;
                if args.len() > crate::storage::MAX_ROUTINE_ARGUMENTS {
                    return Err(sql_err!(
                        sqlstate::TOO_MANY_ARGUMENTS,
                        "routine call has too many arguments"
                    ));
                }
                let mut types = [super::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
                for (output, argument) in types.iter_mut().zip(args) {
                    *output =
                        expression_type_identity(argument, row, hooks)?.routine_argument_oid();
                }
                let types = &types[..args.len()];
                if let Some(mut target) = catalog.resolve_routine_call(
                    name,
                    kind,
                    bound_oid,
                    argument_names,
                    variadic,
                    types,
                )? {
                    if let RoutineCallTarget::Stored {
                        bound_strict: selected,
                        ..
                    } = &mut target
                    {
                        *selected = bound_strict;
                    }
                    if let RoutineCallTarget::Builtin { oid, schema } = target {
                        selected_builtin = Some((oid, schema));
                    } else {
                        return catalog.call_routine(
                            target,
                            args,
                            types,
                            &|argument| routine_argument_collation(argument, row, hooks.catalog),
                            &mut |argument| eval_full(argument, arena, params, row, hooks),
                            arena,
                        );
                    }
                }
                if let Some(oid) = bound_oid
                    && selected_builtin.is_none()
                {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "captured function with OID {} does not exist",
                        oid
                    ));
                }
            }

            if kind == super::ast::CallKind::SqlSyntax
                && let Some((Some(schema), symbol)) = crate::sql::ast::catalog_operator_call(name)
                && schema.eq_ignore_ascii_case("pg_catalog")
                // A prefix operator is called as its unqualified spelling is.
                && args.len() != 1
            {
                if args.len() != 2 || star || !argument_names.is_empty() || variadic {
                    return Err(sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "builtin operator expression has an invalid argument contract"
                    ));
                }
                let operator = BinaryOp::from_operator_name(symbol).ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "operator does not exist: {}",
                        symbol
                    )
                })?;
                return eval_binary_expression(
                    BinaryExpression {
                        operator,
                        left: args[0],
                        right: args[1],
                        search_catalog: false,
                        nulls: OperatorNulls::RoutineStrictness,
                    },
                    arena,
                    params,
                    row,
                    hooks,
                );
            }
            if distinct {
                return Err(sql_err!(
                    sqlstate::UNDEFINED_FUNCTION,
                    "DISTINCT is only supported inside aggregate functions"
                ));
            }
            call(
                name,
                args,
                CallSyntax {
                    argument_names,
                    variadic,
                    star,
                    builtin: selected_builtin,
                    kind,
                },
                arena,
                params,
                row,
                hooks,
            )
        }
        Expr::InList {
            operand,
            list,
            negated,
            ..
        } => {
            require_node_builtin_execute(expression, row, hooks)?;
            let v = eval_full(operand, arena, params, row, hooks)?;
            if v.is_null() {
                return Ok(Datum::Null);
            }
            // SQL semantics: x IN (..) with no match but a NULL member is
            // NULL, not false.
            let mut saw_null = false;
            for item in list {
                let member = eval_full(item, arena, params, row, hooks)?;
                if member.is_null() {
                    saw_null = true;
                    continue;
                }
                let member = unknown_member(operand, v, item, member, arena, row, hooks)?;
                let (left, right) = coerce_enum_literal(
                    v,
                    member,
                    is_unknown_literal(operand),
                    is_unknown_literal(item),
                    hooks,
                    arena,
                )?;
                let l = coerce_unknown(left, &right)?;
                let r = coerce_unknown(right, &l)?;
                match (&l, &r) {
                    (Datum::Text(_) | Datum::Bpchar(_), Datum::Text(_) | Datum::Bpchar(_)) => {
                        let collation =
                            resolve_comparison_collation(operand, item, row, hooks.catalog)?;
                        if compare_datums_with_catalog(collation, hooks.catalog, &l, &r)?.is_eq() {
                            return Ok(Datum::Bool(!negated));
                        }
                    }
                    // `(a, b) IN ((c, d), ...)` compares each row constructor
                    // field by field; any other member compares as a value.
                    (Datum::Record(a), Datum::Record(b))
                        if operand.is_row_constructor() && item.is_row_constructor() =>
                    {
                        match operators::row_constructor_compare(BinaryOp::Eq, a, b, hooks.catalog)?
                        {
                            Datum::Bool(true) => return Ok(Datum::Bool(!negated)),
                            Datum::Bool(_) => {}
                            _ => saw_null = true,
                        }
                    }
                    _ => match membership_eq(&l, &r, hooks.catalog)? {
                        Some(true) => return Ok(Datum::Bool(!negated)),
                        Some(false) => {}
                        None => saw_null = true,
                    },
                }
            }
            Ok(if saw_null {
                Datum::Null
            } else {
                Datum::Bool(negated)
            })
        }
        Expr::Like {
            operand,
            pattern,
            negated,
            case_insensitive,
            escape,
            ..
        } => {
            require_node_builtin_execute(expression, row, hooks)?;
            validate_cstring_operator_types(
                match (negated, case_insensitive) {
                    (false, false) => "~~",
                    (true, false) => "!~~",
                    (false, true) => "~~*",
                    (true, true) => "!~~*",
                },
                false,
                operand,
                pattern,
                row,
                hooks,
            )?;
            let v = eval_full(operand, arena, params, row, hooks)?;
            let p = eval_full(pattern, arena, params, row, hooks)?;
            let binary = matches!(v, Datum::Bytea(_));
            let escape = match escape {
                Some(e) => {
                    let value = eval_full(e, arena, params, row, hooks)?;
                    if value.is_null() {
                        return Ok(Datum::Null);
                    }
                    if binary {
                        let bytes = match value {
                            Datum::Bytea(bytes) => bytes,
                            Datum::Text(text) | Datum::Bpchar(text) => text.as_bytes(),
                            other => {
                                return Err(sql_err!(
                                    sqlstate::DATATYPE_MISMATCH,
                                    "ESCAPE requires a bytea operand, not {}",
                                    type_name_of(&other)
                                ));
                            }
                        };
                        match bytes {
                            [] => Some(None),
                            [byte] => Some(Some(char::from(*byte))),
                            _ => return Err(invalid_escape_string()),
                        }
                    } else {
                        Some(escape_char(value)?)
                    }
                }
                None => None,
            };
            match (v, p) {
                (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
                (Datum::Bytea(text), Datum::Bytea(pattern)) if !case_insensitive => {
                    let matched = pattern::like_match_bytes(
                        text,
                        pattern,
                        escape.unwrap_or(Some('\\')).map(|value| value as u8),
                    )?;
                    Ok(Datum::Bool(matched != negated))
                }
                (Datum::Text(s) | Datum::Bpchar(s), Datum::Text(pat) | Datum::Bpchar(pat)) => {
                    let matched =
                        like_match(s, pat, case_insensitive, escape.unwrap_or(Some('\\')))?;
                    Ok(Datum::Bool(matched != negated))
                }
                _ => Err(pattern_operator_undefined(
                    match (negated, case_insensitive) {
                        (false, false) => "~~",
                        (true, false) => "!~~",
                        (false, true) => "~~*",
                        (true, true) => "!~~*",
                    },
                    operand,
                    pattern,
                    row,
                    hooks,
                )?),
            }
        }
        Expr::Match {
            operand,
            pattern,
            negated,
            case_insensitive,
            ..
        } => {
            require_node_builtin_execute(expression, row, hooks)?;
            let v = eval_full(operand, arena, params, row, hooks)?;
            let p = eval_full(pattern, arena, params, row, hooks)?;
            match (v, p) {
                (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
                (Datum::Text(s) | Datum::Bpchar(s), Datum::Text(pat) | Datum::Bpchar(pat)) => {
                    let matched = super::regex::regex_search(pat, s, case_insensitive)?;
                    Ok(Datum::Bool(matched != negated))
                }
                _ => Err(pattern_operator_undefined(
                    match (negated, case_insensitive) {
                        (false, false) => "~",
                        (true, false) => "!~",
                        (false, true) => "~*",
                        (true, true) => "!~*",
                    },
                    operand,
                    pattern,
                    row,
                    hooks,
                )?),
            }
        }
        Expr::Case {
            operand,
            whens,
            otherwise,
            ..
        } => {
            // Resolve all branch declarations without running skipped effects.
            let unified = if hooks.catalog.is_some() {
                let type_oid = expression_type_identity(expression, row, hooks)?.record_field_oid();
                constructor_type_from_oid(type_oid, &|oid| {
                    hooks
                        .catalog
                        .and_then(|catalog| catalog.domain_base_type(oid))
                })
            } else {
                case_result_type(whens, &otherwise, row)
            };
            require_node_builtin_execute(expression, row, hooks)?;
            let scrutinee = match operand {
                Some(operator) => Some(eval_full(operator, arena, params, row, hooks)?),
                None => None,
            };
            let chosen = 'chosen: {
                for (cond, result) in whens {
                    let hit = match &scrutinee {
                        Some(s) => {
                            let c = eval_full(cond, arena, params, row, hooks)?;
                            if s.is_null() || c.is_null() {
                                false
                            } else {
                                let l = coerce_unknown(*s, &c)?;
                                let r = coerce_unknown(c, &l)?;
                                let collation = resolve_comparison_collation(
                                    operand.expect("simple CASE has an operand"),
                                    cond,
                                    row,
                                    hooks.catalog,
                                )?;
                                compare_datums_with_catalog(collation, hooks.catalog, &l, &r)?
                                    .is_eq()
                            }
                        }
                        None => matches!(
                            boolean_argument(
                                eval_full(cond, arena, params, row, hooks)?,
                                "CASE/WHEN"
                            )
                            .map_err(|error| {
                                crate::sql::error_position::at_expression(error, cond)
                            })?,
                            Datum::Bool(true)
                        ),
                    };
                    if hit {
                        break 'chosen eval_full(result, arena, params, row, hooks)?;
                    }
                }
                match otherwise {
                    Some(e) => eval_full(e, arena, params, row, hooks)?,
                    None => Datum::Null,
                }
            };
            match unified {
                Some(t) if !chosen.is_null() => cast_to(chosen, t, arena),
                _ => Ok(chosen),
            }
        }
        Expr::DefaultMarker => Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "DEFAULT is not allowed in this context"
        )),
        Expr::Subquery(_) | Expr::RowSubquery { .. } | Expr::ArraySubquery(_) => {
            if let Some(subs) = hooks.subs {
                for (node, v, _) in subs.scalars {
                    if core::ptr::eq(*node, expression as *const _) {
                        return Ok(*v);
                    }
                }
            }
            Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "subqueries are not allowed in this context (or are correlated)"
            ))
        }
        Expr::InSubquery { .. } | Expr::QuantifiedSubquery { .. } => {
            require_node_builtin_execute(expression, row, hooks)?;
            let Some(subs) = hooks.subs else {
                return Err(sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "subqueries are not allowed in this context"
                ));
            };
            let list = subs
                .lists
                .iter()
                .find(|list| core::ptr::eq(list.node, (expression as *const Expr).cast()))
                .copied()
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "subqueries are not allowed in this context (or are correlated)"
                    )
                })?;
            eval_subquery_list(expression, list, arena, params, row, hooks)
        }
        // The hashed set holds no row with a NULL compared value, and a
        // NULL operand matches none: what `IN` leaves unknown is no match.
        Expr::HashedExists { any, .. } => Ok(match eval_full(any, arena, params, row, hooks)? {
            Datum::Null => Datum::Bool(false),
            value => value,
        }),
        Expr::Exists(_) => {
            // EXISTS results are pre-evaluated (uncorrelated) or evaluated per
            // outer row (correlated) and stored as a boolean scalar keyed by
            // node identity, alongside scalar subqueries.
            if let Some(subs) = hooks.subs {
                for (node, v, _) in subs.scalars {
                    if core::ptr::eq(*node, expression as *const _) {
                        return Ok(*v);
                    }
                }
            }
            Err(sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "EXISTS is not allowed in this context"
            ))
        }
        Expr::Array(items) => eval_array_constructor(
            items,
            None,
            -1,
            CastBinding::Resolve,
            super::ast::CastContext::Implicit,
            arena,
            params,
            row,
            hooks,
        ),
        Expr::Subscript { base, index } => {
            if let Some(value) = array_subscripts(expression, arena, params, row, hooks)? {
                return Ok(value);
            }
            let b = eval_full(base, arena, params, row, hooks)?;
            let i = eval_full(index, arena, params, row, hooks)?;
            if i.is_null() {
                return Ok(Datum::Null);
            }
            let integer_index = |value: &Datum<'a>| match value {
                Datum::Int2(x) => Ok(i64::from(*x)),
                Datum::Int4(x) => Ok(i64::from(*x)),
                Datum::Int8(x) => Ok(*x),
                _ => Err(sql_err!(
                    sqlstate::DATATYPE_MISMATCH,
                    "array subscript must have type integer"
                )),
            };
            match b {
                Datum::Array { element, raw } => {
                    let index = integer_index(&i)?;
                    let shape = super::array::shape(raw).expect("array datum invariant");
                    if shape.dimension_count() == 0 {
                        return Ok(Datum::Null);
                    }
                    let lower = i64::from(shape.lower_bound(0).unwrap());
                    let upper = i64::from(shape.upper_bound(0).unwrap());
                    if index < lower || index > upper {
                        return Ok(Datum::Null);
                    }
                    let block = shape.element_count() / shape.dimension(0).unwrap();
                    let start = usize::try_from(index - lower).unwrap() * block;
                    if shape.dimension_count() == 1 {
                        return Ok(super::array::get(raw, element, start).unwrap());
                    }
                    let items = arena
                        .alloc_slice_with(block, |offset| {
                            super::array::get(raw, element, start + offset).unwrap()
                        })
                        .map_err(|_| arena_full())?;
                    Ok(Datum::Array {
                        element,
                        raw: super::array::build_shaped(items, shape.without_first()?, arena)?,
                    })
                }
                Datum::Int2Vector { raw, lower_bound } => {
                    let index = integer_index(&i)?;
                    let Some(slot) = index
                        .checked_sub(i64::from(lower_bound))
                        .and_then(|offset| usize::try_from(offset).ok())
                    else {
                        return Ok(Datum::Null);
                    };
                    Ok(raw
                        .as_chunks::<2>()
                        .0
                        .get(slot)
                        .map(|value| Datum::Int2(i16::from_le_bytes(*value)))
                        .unwrap_or(Datum::Null))
                }
                Datum::OidVector { raw, lower_bound } => {
                    let index = integer_index(&i)?;
                    let Some(slot) = index
                        .checked_sub(i64::from(lower_bound))
                        .and_then(|offset| usize::try_from(offset).ok())
                    else {
                        return Ok(Datum::Null);
                    };
                    Ok(raw
                        .as_chunks::<4>()
                        .0
                        .get(slot)
                        .map(|value| Datum::Oid(u32::from_le_bytes(*value)))
                        .unwrap_or(Datum::Null))
                }
                Datum::Text(value)
                    if matches!(
                        base,
                        Expr::Column { qualifier, name }
                            if row.col_type(*qualifier, name) == Some(ColType::Name)
                    ) =>
                {
                    let index = integer_index(&i)?;
                    // PostgreSQL's fixed-width `name` type exposes its
                    // underlying character array with zero-based subscripts.
                    // SQL text remains non-subscriptable.
                    if index < 0 {
                        return Ok(Datum::Null);
                    }
                    match value.as_bytes().get(index as usize) {
                        Some(byte) if byte.is_ascii() => {
                            let character = arena.alloc_slice_copy(&[*byte]).map_err(|_| {
                                sql_err!(sqlstate::OUT_OF_MEMORY, "statement arena exhausted")
                            })?;
                            Ok(Datum::Text(unsafe {
                                core::str::from_utf8_unchecked(character)
                            }))
                        }
                        Some(_) => Ok(Datum::Null),
                        None => Ok(Datum::Null),
                    }
                }
                Datum::Json { text, jsonb: true } => {
                    let tree = super::json::parse(text, arena)?;
                    let child = match tree {
                        super::json::Json::Object(_) => {
                            let key = match i {
                                Datum::Text(key) | Datum::Bpchar(key) => key,
                                Datum::Int2(value) => {
                                    arena.alloc_str_display(value).map_err(|_| arena_full())?
                                }
                                Datum::Int4(value) => {
                                    arena.alloc_str_display(value).map_err(|_| arena_full())?
                                }
                                Datum::Int8(value) => {
                                    arena.alloc_str_display(value).map_err(|_| arena_full())?
                                }
                                other => {
                                    return Err(crate::sql::error_position::at_expression(
                                        jsonb_subscript_mismatch(&other),
                                        index,
                                    ));
                                }
                            };
                            tree.get_field(key)
                        }
                        super::json::Json::Array(_) => {
                            let index = match i {
                                Datum::Int2(value) => i64::from(value),
                                Datum::Int4(value) => i64::from(value),
                                Datum::Int8(value) => value,
                                Datum::Text(value) | Datum::Bpchar(value) => {
                                    let Ok(index) = value.parse::<i64>() else {
                                        return Ok(Datum::Null);
                                    };
                                    index
                                }
                                other => {
                                    return Err(crate::sql::error_position::at_expression(
                                        jsonb_subscript_mismatch(&other),
                                        index,
                                    ));
                                }
                            };
                            tree.get_index(index)
                        }
                        _ => None,
                    };
                    match child {
                        Some(value) => Ok(Datum::Json {
                            text: json_to_text(&value, arena)?,
                            jsonb: true,
                        }),
                        None => Ok(Datum::Null),
                    }
                }
                Datum::Json { jsonb: false, .. } => Err(sql_err!(
                    sqlstate::DATATYPE_MISMATCH,
                    "cannot subscript type json because it does not support subscripting"
                )),
                Datum::Geometry { kind, text } => {
                    let index = integer_index(&i)?;
                    funcs::geometry::subscript(kind, text, index, arena)
                }
                Datum::Null => Ok(Datum::Null),
                _ => Err(not_subscriptable(&b)),
            }
        }
        Expr::Slice { base, lower, upper } => {
            if let Some(value) = array_subscripts(expression, arena, params, row, hooks)? {
                return Ok(value);
            }
            let b = eval_full(base, arena, params, row, hooks)?;
            let (element, raw) = match b {
                Datum::Array { element, raw } => (element, raw),
                Datum::Null => return Ok(Datum::Null),
                _ => return Err(not_subscriptable(&b)),
            };
            // Resolve the leading-dimension bounds; chained slices address the
            // remaining dimensions.
            let bound = |e: &Expr<'a>| -> Result<Option<i64>, SqlError> {
                match eval_full(e, arena, params, row, hooks)? {
                    Datum::Int2(x) => Ok(Some(x as i64)),
                    Datum::Int4(x) => Ok(Some(x as i64)),
                    Datum::Int8(x) => Ok(Some(x)),
                    Datum::Null => Ok(None),
                    _other => Err(sql_err!(
                        sqlstate::DATATYPE_MISMATCH,
                        "array subscript must have type integer"
                    )),
                }
            };
            let shape = super::array::shape(raw).expect("array datum invariant");
            if shape.dimension_count() == 0 {
                return Ok(Datum::Array { element, raw });
            }
            let first_lower = i64::from(shape.lower_bound(0).unwrap());
            let first_upper = i64::from(shape.upper_bound(0).unwrap());
            let lo = match lower {
                Some(e) => match bound(e)? {
                    Some(v) => v,
                    None => return Ok(Datum::Null),
                },
                None => first_lower,
            };
            let hi = match upper {
                Some(e) => match bound(e)? {
                    Some(v) => v,
                    None => return Ok(Datum::Null),
                },
                None => first_upper,
            };
            let lo = lo.max(first_lower);
            let hi = hi.min(first_upper);
            let block = shape.element_count() / shape.dimension(0).unwrap();
            let items: &[Datum] = if lo > hi {
                &[]
            } else {
                arena
                    .alloc_slice_with((hi - lo + 1) as usize * block, |i| {
                        let start = (lo - first_lower) as usize * block;
                        super::array::get(raw, element, start + i).unwrap()
                    })
                    .map_err(|_| arena_full())?
            };
            Ok(Datum::Array {
                element,
                raw: if items.is_empty() {
                    super::array::build(items, arena)?
                } else {
                    super::array::build_shaped(
                        items,
                        shape.sliced_first((hi - lo + 1) as usize)?,
                        arena,
                    )?
                },
            })
        }
        Expr::Field { base, field } => {
            // A `.*` that survived to a value position was not a top-level
            // select item — PostgreSQL refuses it there.
            if *field == *"*" {
                return Err(crate::sql::error_position::expression_error(
                    sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "row expansion via \"*\" is not supported here"
                    ),
                    expression,
                ));
            }
            if let Expr::Call {
                kind: super::ast::CallKind::SqlSyntax,
                name,
                ..
            } = base
                && name.eq_ignore_ascii_case("row")
            {
                crate::sql::exec::record_field_metadata(
                    base,
                    field,
                    &RuntimeColumnTypes {
                        row,
                        catalog: hooks.catalog,
                    },
                )?;
            }
            let b = eval_full(base, arena, params, row, hooks)?;
            // A record arriving indirectly — CASE, a scalar subquery, an
            // aggregate — is anonymous to PostgreSQL: no field name resolves
            // in it. A chain of field accesses is judged by its root: rooted
            // in a column or whole row (whose record types are known) it
            // resolves; rooted in an anonymous constructor it does not, even
            // through a field that exists.
            fn chain_root<'e, 'x>(e: &'e Expr<'x>) -> &'e Expr<'x> {
                match e {
                    Expr::Field { base, .. } => chain_root(base),
                    other => other,
                }
            }
            let anonymous_source = match base {
                Expr::Call { kind, name, .. } => {
                    !((*kind == super::ast::CallKind::SqlSyntax
                        && name.eq_ignore_ascii_case("row"))
                        || name.eq_ignore_ascii_case("json_each")
                        || name.eq_ignore_ascii_case("jsonb_each")
                        || name.eq_ignore_ascii_case("json_each_text")
                        || name.eq_ignore_ascii_case("jsonb_each_text"))
                }
                Expr::Case { .. } | Expr::Subquery(_) => true,
                Expr::Field { .. } => matches!(
                    chain_root(base),
                    Expr::Call { .. } | Expr::Case { .. } | Expr::Subquery(_)
                ),
                _ => false,
            };
            match b {
                Datum::Record(fields)
                    if anonymous_source
                        && !fields
                            .iter()
                            .any(|value| value.name.eq_ignore_ascii_case(field)) =>
                {
                    Err(crate::sql::exec::could_not_identify(field))
                }
                Datum::Null => Ok(Datum::Null),
                // A record: select the field by name (records carry lowercase
                // field names — `f1,f2,…` for ROW(), column names for a row).
                Datum::Record(fields) | Datum::Composite { fields, .. } => {
                    match fields.iter().find(|f| f.name.eq_ignore_ascii_case(field)) {
                        Some(f) => Ok(f.value),
                        None => Err(match base {
                            Expr::WholeRow(table)
                            | Expr::Column {
                                qualifier: None,
                                name: table,
                            } => sql_err!(
                                sqlstate::UNDEFINED_COLUMN,
                                "column {}.{} does not exist",
                                table,
                                field
                            ),
                            _ => crate::sql::exec::could_not_identify(field),
                        }),
                    }
                }
                Datum::CompositeText {
                    slot,
                    physical_fields,
                    text,
                } => {
                    let catalog = hooks.catalog.ok_or_else(|| {
                        sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "named composite catalog access is unavailable"
                        )
                    })?;
                    let Datum::Composite { fields, .. } =
                        catalog.materialize_composite(slot, physical_fields, text, arena)?
                    else {
                        unreachable!("catalog materializes named composites")
                    };
                    fields
                        .iter()
                        .find(|f| f.name.eq_ignore_ascii_case(field))
                        .map(|f| f.value)
                        .ok_or_else(|| crate::sql::exec::could_not_identify(field))
                }
                _ => Err(crate::sql::exec::not_composite(field, type_name_of(&b))),
            }
        }
        Expr::RecordFieldIndex { base, index } => match eval_full(base, arena, params, row, hooks)?
        {
            Datum::Null => Ok(Datum::Null),
            Datum::Record(fields) | Datum::Composite { fields, .. } => fields
                .get(index as usize)
                .map(|field| field.value)
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "multi-column assignment record has too few fields"
                    )
                }),
            Datum::CompositeText {
                slot,
                physical_fields,
                text,
            } => {
                let catalog = hooks.catalog.ok_or_else(|| {
                    sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "named composite catalog access is unavailable"
                    )
                })?;
                let Datum::Composite { fields, .. } =
                    catalog.materialize_composite(slot, physical_fields, text, arena)?
                else {
                    unreachable!("catalog materializes named composites")
                };
                fields
                    .get(index as usize)
                    .map(|field| field.value)
                    .ok_or_else(|| {
                        sql_err!(
                            sqlstate::INTERNAL_ERROR,
                            "multi-column assignment record has too few fields"
                        )
                    })
            }
            _ => Err(sql_err!(
                sqlstate::DATATYPE_MISMATCH,
                "multi-column assignment source is not a record"
            )),
        },
        Expr::AnyAll {
            operand,
            operator,
            array,
            all,
            ..
        } => {
            require_node_builtin_execute(expression, row, hooks)?;
            let collation = resolve_comparison_collation(operand, array, row, hooks.catalog)?;
            let lhs = eval_full(operand, arena, params, row, hooks)?;
            let mut array = eval_full(array, arena, params, row, hooks)?;
            array = match array {
                Datum::Int2Vector { .. } => {
                    cast_to(array, ColType::Array(super::types::ArrElem::Int2), arena)?
                }
                Datum::OidVector { .. } => {
                    cast_to(array, ColType::Array(super::types::ArrElem::Oid), arena)?
                }
                value => value,
            };
            let (element, raw) = match array {
                Datum::Array { element, raw } => (element, raw),
                Datum::Null => return Ok(Datum::Null),
                // An unknown literal on the array side (`= ANY('{1,2}')`) is cast
                // to an array of the left operand's element type, as PostgreSQL
                // resolves it.
                Datum::Text(s) => {
                    let element = super::types::ArrElem::from_datum(&lhs)
                        .unwrap_or(super::types::ArrElem::Text);
                    let raw = super::array::parse_literal(s, element, arena)?;
                    (element, raw)
                }
                _ => {
                    return Err(sql_err!(
                        sqlstate::WRONG_OBJECT_TYPE,
                        "op ANY/ALL (array) requires array on right side"
                    ));
                }
            };
            validate_quantified_pattern(operator, operand, element.element_oid(), row, hooks)?;
            // An unknown literal operand takes the element type, as PostgreSQL
            // resolves `'1' = ANY (integer[])`.
            let lhs = match lhs {
                Datum::Text(_)
                    if is_unknown_literal(operand)
                        && !matches!(
                            element,
                            super::types::ArrElem::Text
                                | super::types::ArrElem::Varchar
                                | super::types::ArrElem::Bpchar
                                | super::types::ArrElem::Name
                                | super::types::ArrElem::Enum(_)
                        )
                        && operators::Comparison::from_binary(operator).is_some() =>
                {
                    use super::types::GeometryKind;
                    // Points, paths and polygons have no comparison operators.
                    if let super::types::ArrElem::Geometry(
                        GeometryKind::Point | GeometryKind::Path | GeometryKind::Polygon,
                    ) = element
                    {
                        return Err(sql_err!(
                            sqlstate::UNDEFINED_FUNCTION,
                            "operator does not exist: unknown {} {}",
                            operator.operator_name().unwrap_or("?"),
                            operator_type_name(element.element_oid())
                        ));
                    }
                    cast_to(lhs, element.to_coltype(), arena)?
                }
                lhs => lhs,
            };
            let mut saw_null = false;
            for el in super::array::structured_elements(raw, element, arena) {
                // Named-composite elements are stored as text; compare their
                // fields.
                let el = match (el?, hooks.catalog) {
                    (
                        Datum::CompositeText {
                            slot,
                            physical_fields,
                            text,
                        },
                        Some(catalog),
                    ) => catalog.materialize_composite(slot, physical_fields, text, arena)?,
                    (el, _) => el,
                };
                let (left, right) =
                    coerce_enum_literal(lhs, el, is_unknown_literal(operand), false, hooks, arena)?;
                match quantified_scalar(operator, left, right, collation, hooks.catalog, arena)? {
                    Datum::Bool(true) if !all => return Ok(Datum::Bool(true)),
                    Datum::Bool(false) if all => return Ok(Datum::Bool(false)),
                    Datum::Null => saw_null = true,
                    _ => {}
                }
            }
            if saw_null {
                Ok(Datum::Null)
            } else {
                // ANY with no match is false; ALL with no counterexample is true.
                Ok(Datum::Bool(all))
            }
        }
    }
}

fn effective_quantified_collations<'a>(
    operand: &Expr<'a>,
    right: &[Collation],
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<&'a [Collation], SqlError> {
    let output = arena
        .alloc_slice_with(right.len(), |_| Collation::None)
        .map_err(|_| arena_full())?;
    let row_args = match operand {
        Expr::Call {
            kind: super::ast::CallKind::SqlSyntax,
            name,
            args,
            ..
        } if name.eq_ignore_ascii_case("row") => Some(*args),
        _ => None,
    };
    let whole_fields = match operand {
        Expr::WholeRow(table) => row.whole_row_fields(table, arena)?,
        _ => None,
    };
    for (index, right) in right.iter().copied().enumerate() {
        let left = if let Some(args) = row_args {
            args.get(index)
                .map(|expression| expression_collation(expression, row, catalog))
                .transpose()?
                .flatten()
        } else if let Expr::WholeRow(table) = operand {
            whole_fields
                .and_then(|fields| fields.get(index))
                .map(|field| DerivedCollation {
                    value: row.collation(Some(table), field.name),
                    explicit: false,
                    explicit_at: crate::sql::ast::SourcePosition::UNKNOWN,
                    indeterminate: false,
                })
        } else if index == 0 {
            expression_collation(operand, row, catalog)?
        } else {
            None
        };
        let right = (right != Collation::None).then_some(DerivedCollation {
            value: right,
            explicit: false,
            explicit_at: crate::sql::ast::SourcePosition::UNKNOWN,
            indeterminate: false,
        });
        output[index] = required_comparison_collation(merge_derived_collations(left, right)?)?;
    }
    Ok(output)
}

fn typed_field_value<'a>(
    field: &super::types::RecordField<'a>,
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if !field.value.is_null() {
        return Ok(field.value);
    }
    if field.type_oid == super::types::oid::UNKNOWN {
        return Ok(Datum::Null);
    }
    if let Some(ctype) = ColType::from_oid(field.type_oid)
        .or_else(|| catalog.and_then(|catalog| catalog.domain_base_type(field.type_oid)))
    {
        return super::query::type_witness(ctype);
    }
    if let Some(catalog) = catalog
        && let Some(fields) = catalog.null_composite_fields(field.type_oid, arena)?
    {
        return Ok(Datum::Record(fields));
    }
    Err(sql_err!(
        sqlstate::FEATURE_NOT_SUPPORTED,
        "record field type OID {} is not supported",
        field.type_oid
    ))
}

fn quantified_scalar<'a>(
    operator: BinaryOp,
    left: Datum<'a>,
    right: Datum<'a>,
    collation: Collation,
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let (left, right) = operators::coerce_comparison_text(left, right, false, false, arena)?;
    if let Some(comparison) = operators::Comparison::from_binary(operator)
        && operators::needs_catalog_order(&left, &right)
    {
        let ordering = compare_datums_with_catalog(collation, catalog, &left, &right)?;
        return Ok(Datum::Bool(comparison.holds(ordering)));
    }
    if let Some(comparison) = operators::Comparison::from_binary(operator)
        && matches!(
            (&left, &right),
            (
                Datum::Text(_) | Datum::Bpchar(_),
                Datum::Text(_) | Datum::Bpchar(_)
            )
        )
    {
        compare_text_collated(comparison, left, right, false, false, collation, catalog)
    } else {
        binary(operator, left, right, false, false, arena)
    }
}

/// `ROW(x) IN (SELECT y ...)` compares `x` with the single column `y`.
fn single_column_row_constructor<'a>(operand: &Expr<'a>, value: Datum<'a>) -> Datum<'a> {
    match value {
        Datum::Record([field]) if operand.is_row_constructor() => field.value,
        value => value,
    }
}

pub(crate) fn quantified_comparison<'a>(
    operator: BinaryOp,
    left: Datum<'a>,
    right: Datum<'a>,
    row_constructor: bool,
    collations: &[Collation],
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let materialize = |value| match value {
        Datum::CompositeText {
            slot,
            physical_fields,
            text,
        } => catalog
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "named composite catalog access is unavailable"
                )
            })?
            .materialize_composite(slot, physical_fields, text, arena),
        value => Ok(value),
    };
    let left = materialize(left)?;
    let right = materialize(right)?;
    match (left, right) {
        // A row constructor meets a multi-column subquery field by field; a
        // record-valued column compares as one record value.
        (
            Datum::Record(left) | Datum::Composite { fields: left, .. },
            Datum::Record(right) | Datum::Composite { fields: right, .. },
        ) if row_constructor => {
            if left.len() != right.len() {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "unequal number of entries in row expressions"
                ));
            }
            if collations.len() != left.len() {
                return Err(sql_err!(
                    sqlstate::SYNTAX_ERROR,
                    "unequal number of entries in row expressions"
                ));
            }
            for (index, (left, right)) in left.iter().zip(right).enumerate() {
                let _ = quantified_scalar(
                    operator,
                    typed_field_value(left, catalog, arena)?,
                    typed_field_value(right, catalog, arena)?,
                    collations[index],
                    catalog,
                    arena,
                )?;
            }
            if matches!(operator, BinaryOp::Eq | BinaryOp::NotEq) {
                let mut saw_null = false;
                for (index, (left, right)) in left.iter().zip(right).enumerate() {
                    match quantified_scalar(
                        BinaryOp::Eq,
                        left.value,
                        right.value,
                        collations[index],
                        catalog,
                        arena,
                    )? {
                        Datum::Bool(false) => return Ok(Datum::Bool(operator == BinaryOp::NotEq)),
                        Datum::Null => saw_null = true,
                        Datum::Bool(true) => {}
                        _ => unreachable!("equality returns boolean or NULL"),
                    }
                }
                return Ok(if saw_null {
                    Datum::Null
                } else {
                    Datum::Bool(operator == BinaryOp::Eq)
                });
            }
            for (index, (left, right)) in left.iter().zip(right).enumerate() {
                match quantified_scalar(
                    BinaryOp::Eq,
                    left.value,
                    right.value,
                    collations[index],
                    catalog,
                    arena,
                )? {
                    Datum::Bool(true) => continue,
                    Datum::Null => return Ok(Datum::Null),
                    Datum::Bool(false) => {
                        return quantified_scalar(
                            operator,
                            left.value,
                            right.value,
                            collations[index],
                            catalog,
                            arena,
                        );
                    }
                    _ => unreachable!("equality returns boolean or NULL"),
                }
            }
            Ok(Datum::Bool(matches!(
                operator,
                BinaryOp::LtEq | BinaryOp::GtEq
            )))
        }
        (left, right) => quantified_scalar(
            operator,
            left,
            right,
            collations.first().copied().unwrap_or(Collation::None),
            catalog,
            arena,
        ),
    }
}

pub(crate) fn resolve_comparison_collation<'a>(
    left: &Expr<'a>,
    right: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<crate::sql::ast::Collation, SqlError> {
    let bound = row.comparison_collations();
    if let Some((bound, shape)) = bound
        && let Some(collation) = bound.get(left, right, shape)
    {
        return Ok(collation);
    }
    let derived_left = expression_collation(left, row, catalog)?;
    let derived_right = expression_collation(right, row, catalog)?;
    let collation =
        required_comparison_collation(merge_derived_collations(derived_left, derived_right)?)?;
    if let Some((bound, shape)) = bound {
        bound.bind(left, right, shape, collation);
    }
    Ok(collation)
}

/// The visible FROM items, items and merged columns of the scope a
/// comparison's collation was bound in: names resolve alike only in the same
/// shape.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ScopeShape {
    pub(crate) visible: usize,
    pub(crate) items: usize,
    pub(crate) merged: usize,
}

#[derive(Clone, Copy)]
struct BoundComparison {
    left: *const (),
    right: *const (),
    shape: ScopeShape,
    collation: crate::sql::ast::Collation,
}

/// Comparison collations bound once per query scope. PostgreSQL assigns a
/// comparison's collation when it analyses the statement; here operand nodes
/// are shared, so each scope binds the collation of a comparison (keyed by its
/// operand nodes, which outlive the scope) the first time a row of it
/// evaluates the comparison, and every later row reads it. Only a resolved
/// collation is bound: an error or an indeterminate collation is derived again
/// for each row, where it is reported.
pub struct ComparisonCollations {
    entries: [core::cell::Cell<Option<BoundComparison>>; COMPARISON_COLLATION_ENTRIES],
}

const COMPARISON_COLLATION_ENTRIES: usize = 32;

impl ComparisonCollations {
    pub(crate) const fn new() -> Self {
        Self {
            entries: [const { core::cell::Cell::new(None) }; COMPARISON_COLLATION_ENTRIES],
        }
    }

    fn entry(
        &self,
        left: *const (),
        right: *const (),
    ) -> &core::cell::Cell<Option<BoundComparison>> {
        let hash = (left as usize >> 3) ^ (right as usize >> 3).rotate_left(17);
        &self.entries[hash % COMPARISON_COLLATION_ENTRIES]
    }

    fn get(
        &self,
        left: &Expr<'_>,
        right: &Expr<'_>,
        shape: ScopeShape,
    ) -> Option<crate::sql::ast::Collation> {
        let (left, right) = (
            core::ptr::from_ref(left).cast::<()>(),
            core::ptr::from_ref(right).cast::<()>(),
        );
        self.entry(left, right)
            .get()
            .filter(|bound| bound.left == left && bound.right == right && bound.shape == shape)
            .map(|bound| bound.collation)
    }

    fn bind(
        &self,
        left: &Expr<'_>,
        right: &Expr<'_>,
        shape: ScopeShape,
        collation: crate::sql::ast::Collation,
    ) {
        let (left, right) = (
            core::ptr::from_ref(left).cast::<()>(),
            core::ptr::from_ref(right).cast::<()>(),
        );
        self.entry(left, right).set(Some(BoundComparison {
            left,
            right,
            shape,
            collation,
        }));
    }
}

fn required_comparison_collation(
    collation: Option<DerivedCollation>,
) -> Result<crate::sql::ast::Collation, SqlError> {
    match collation {
        Some(collation) if collation.indeterminate => Err(indeterminate_string_comparison()),
        Some(collation) => Ok(collation.value),
        None => Ok(crate::sql::ast::Collation::None),
    }
}

/// A string comparison whose inputs' implicit collations conflict.
pub(crate) fn indeterminate_string_comparison() -> SqlError {
    let error = sql_err!(
        sqlstate::INDETERMINATE_COLLATION,
        "could not determine which collation to use for string comparison"
    );
    stash_diagnostic(
        None,
        Some(crate::sql::eval::DiagnosticText::copy(
            "Use the COLLATE clause to set the collation explicitly.",
        )),
    );
    error
}

/// PostgreSQL's collation-combination rule, shared by every expression that
/// produces a collatable result.
pub(crate) fn merge_derived_collations(
    left: Option<DerivedCollation>,
    right: Option<DerivedCollation>,
) -> Result<Option<DerivedCollation>, SqlError> {
    match (left, right) {
        (Some(left), Some(right))
            if left.explicit && right.explicit && left.value != right.value =>
        {
            // Reported at the later of the two `COLLATE` clauses.
            Err(crate::sql::error_position::at_source_position(
                sql_err!(
                    sqlstate::COLLATION_MISMATCH,
                    "collation mismatch between explicit collations \"{}\" and \"{}\"",
                    left.value.name(),
                    right.value.name()
                ),
                right.explicit_at,
            ))
        }
        (Some(left), Some(_right)) if left.explicit => Ok(Some(left)),
        (Some(_left), Some(right)) if right.explicit => Ok(Some(right)),
        (Some(left), Some(_right)) if left.indeterminate => Ok(Some(left)),
        (Some(_left), Some(right)) if right.indeterminate => Ok(Some(right)),
        (Some(left), Some(right))
            if left.value != crate::sql::ast::Collation::Default
                && right.value != crate::sql::ast::Collation::Default
                && left.value != right.value =>
        {
            Ok(Some(DerivedCollation {
                value: crate::sql::ast::Collation::None,
                explicit: false,
                explicit_at: crate::sql::ast::SourcePosition::UNKNOWN,
                indeterminate: true,
            }))
        }
        (Some(left), Some(right)) => {
            Ok(Some(if left.value == crate::sql::ast::Collation::Default {
                right
            } else {
                left
            }))
        }
        (Some(collation), _) | (_, Some(collation)) => Ok(Some(collation)),
        (None, None) => Ok(None),
    }
}

/// PostgreSQL's `exprCollation` and `exprInputCollation` of `expression`'s
/// own node: the collation its result carries, and the one its direct
/// operands merge to. `Collation::None` where there is none.
pub(crate) fn node_collations<'a>(
    expression: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<(Collation, Collation), SqlError> {
    let output = expression_collation(expression, row, catalog)?
        .map_or(Collation::None, DerivedCollation::input_collation);
    let mut input = None;
    crate::sql::query::walk_children(expression, &mut |operand| {
        input = merge_derived_collations(input, expression_collation(operand, row, catalog)?)?;
        Ok(())
    })?;
    Ok((
        output,
        input.map_or(Collation::None, DerivedCollation::input_collation),
    ))
}

/// A collation choice retains explicit, implicit, and unresolved derivation.
#[derive(Clone, Copy)]
pub struct DerivedCollation {
    value: crate::sql::ast::Collation,
    explicit: bool,
    /// Where an explicit collation's `COLLATE` was written.
    explicit_at: crate::sql::ast::SourcePosition,
    indeterminate: bool,
}

impl DerivedCollation {
    fn implicit(value: Collation, collatable: bool) -> Option<Self> {
        (value != Collation::None || collatable).then_some(Self {
            value,
            explicit: false,
            explicit_at: crate::sql::ast::SourcePosition::UNKNOWN,
            indeterminate: value == Collation::None && collatable,
        })
    }
    pub(crate) fn input_collation(self) -> Collation {
        if self.indeterminate {
            Collation::None
        } else {
            self.value
        }
    }

    pub(crate) fn for_input_type(source: Option<Self>, target: ColType) -> Option<Self> {
        if target.is_collatable() {
            Some(source.unwrap_or(Self {
                value: Collation::Default,
                explicit: false,
                explicit_at: crate::sql::ast::SourcePosition::UNKNOWN,
                indeterminate: false,
            }))
        } else {
            None
        }
    }
}

/// `get_collation_oid`'s error for a name that names no collation, which
/// shows the name as written, schema included.
pub(crate) fn collation_not_found(schema: Option<&str>, name: &str) -> SqlError {
    match schema {
        Some(schema) => sql_err!(
            sqlstate::UNDEFINED_OBJECT,
            "collation \"{}.{}\" for encoding \"UTF8\" does not exist",
            schema,
            name
        ),
        None => sql_err!(
            sqlstate::UNDEFINED_OBJECT,
            "collation \"{}\" for encoding \"UTF8\" does not exist",
            name
        ),
    }
}

/// `collations are not supported by type T` for `operand`, which has none; a
/// domain is named as written, not by its base type.
fn collation_unsupported<'a>(
    operand: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
) -> SqlError {
    let declared = match operand {
        Expr::Column { qualifier, name } => row.column_user_type(*qualifier, name),
        _ => None,
    };
    let domain = match declared {
        Some(user) => Some(StackStr::<260>::from_str(user.name.as_str())),
        None => super::exec::infer_type_res(operand, &RuntimeColumnTypes { row, catalog })
            .ok()
            .and_then(|(oid, _)| catalog?.type_name_fixed(oid).ok().flatten()),
    };
    sql_err!(
        sqlstate::DATATYPE_MISMATCH,
        "collations are not supported by type {}",
        domain.as_ref().map_or_else(
            || static_type(operand, row)
                .expect("known noncollatable type")
                .name(),
            |name| name.as_str()
        )
    )
}

/// `pg_collation_for`'s collation of `operand`: none for an indeterminate
/// derivation, an error for a type without collation.
pub(crate) fn collation_of_argument<'a>(
    operand: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<Collation, SqlError> {
    if static_type(operand, row).is_some_and(|ctype| !ctype.is_collatable()) {
        return Err(collation_unsupported(operand, row, catalog));
    }
    resolved_expression_collation(operand, row, catalog)
}

fn expression_collation<'a>(
    expression: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<Option<DerivedCollation>, SqlError> {
    match expression {
        Expr::Collate {
            source_position,
            operand,
            collation,
        } => {
            let located =
                |error| crate::sql::error_position::at_source_position(error, *source_position);
            let collatable = static_type(operand, row).is_none_or(ColType::is_collatable);
            if !collatable {
                return Err(located(collation_unsupported(operand, row, catalog)));
            }
            let value = match *collation {
                crate::sql::ast::ParsedCollation::Builtin(value) => value,
                crate::sql::ast::ParsedCollation::Named(name) => match catalog {
                    Some(catalog) => catalog
                        .resolve_collation(name.schema, name.name)
                        .ok_or_else(|| located(catalog.collation_miss(name.schema, name.name)))?,
                    None => return Err(located(collation_not_found(name.schema, name.name))),
                },
            };
            Ok(Some(DerivedCollation {
                value,
                explicit: true,
                explicit_at: *source_position,
                indeterminate: false,
            }))
        }
        Expr::BoundLiteral { collation, .. } => Ok(collation.map(|value| DerivedCollation {
            value,
            explicit: false,
            explicit_at: crate::sql::ast::SourcePosition::UNKNOWN,
            indeterminate: false,
        })),
        Expr::BoundDefault { expression, .. } => expression_collation(expression, row, catalog),
        Expr::Param(index) => Ok(super::exec::routine_parameter_collation(*index).and_then(
            |value| {
                DerivedCollation::implicit(
                    value,
                    static_type(expression, row).is_some_and(ColType::is_collatable),
                )
            },
        )),
        Expr::RoutineParam {
            qualifier,
            name,
            index,
            source,
        } => match match source.collision() {
            super::ast::ParameterCollision::Parameter => Err(parameter_wins()),
            _ => row.resolve_column_type(*qualifier, name),
        } {
            Ok(_) if source.collision() == super::ast::ParameterCollision::Ambiguous => {
                Err(ambiguous_procedural_reference(*qualifier, name))
            }
            Ok(ctype) => Ok(DerivedCollation::implicit(
                row.collation(*qualifier, name),
                ctype.is_collatable(),
            )),
            Err(error)
                if error.sqlstate == sqlstate::UNDEFINED_COLUMN
                    || error.sqlstate == sqlstate::UNDEFINED_TABLE =>
            {
                Ok(match source {
                    super::ast::ParameterSource::SqlRoutine => {
                        super::exec::routine_parameter_collation(*index).and_then(|value| {
                            DerivedCollation::implicit(
                                value,
                                static_type(expression, row).is_some_and(ColType::is_collatable),
                            )
                        })
                    }
                    // A composite field keeps its type's default collation.
                    super::ast::ParameterSource::SqlRoutineField => {
                        let collatable =
                            static_type(expression, row).is_some_and(ColType::is_collatable);
                        DerivedCollation::implicit(
                            if collatable {
                                Collation::Default
                            } else {
                                Collation::None
                            },
                            collatable,
                        )
                    }
                    super::ast::ParameterSource::PlpgsqlCursor(_) => None,
                })
            }
            Err(error) => Err(error),
        },
        Expr::Cast {
            operand, type_name, ..
        } => match ColType::from_sql_name(type_name) {
            Some(ctype) if ctype.is_collatable() => expression_collation(operand, row, catalog),
            Some(_) => Ok(None),
            // A cast to a domain gives its collation to a value of another
            // type: its own when it is not the default one, else the
            // operand's, or the default one for a value with none. A value
            // already of the domain's type keeps its own.
            None => {
                let resolver = |catalog| RuntimeColumnTypes {
                    row,
                    catalog: Some(catalog),
                };
                let target = catalog.and_then(|catalog| {
                    super::exec::ColTypeResolver::named_type_oid(&resolver(catalog), type_name)
                });
                let operand_type = match operand {
                    Expr::Column { qualifier, name } => super::exec::ColTypeResolver::column_meta(
                        &RuntimeColumnTypes { row, catalog },
                        *qualifier,
                        name,
                    )
                    .map(|meta| meta.type_oid),
                    _ => super::exec::infer_type_res(operand, &RuntimeColumnTypes { row, catalog })
                        .ok()
                        .map(|(oid, _)| oid),
                };
                if target.is_some() && target == operand_type {
                    return expression_collation(operand, row, catalog);
                }
                let domain = catalog
                    .zip(target)
                    .and_then(|(catalog, oid)| catalog.domain_collation(oid));
                match domain {
                    Some(Collation::None) | None => expression_collation(operand, row, catalog),
                    // A value with no collation of its own takes the
                    // domain's, the default one included.
                    Some(Collation::Default) => Ok(expression_collation(operand, row, catalog)?
                        .or_else(|| DerivedCollation::implicit(Collation::Default, true))),
                    Some(collation) => {
                        let inner = expression_collation(operand, row, catalog)?;
                        if inner.is_some_and(|inner| inner.explicit) {
                            return Ok(inner);
                        }
                        Ok(DerivedCollation::implicit(collation, true))
                    }
                }
            }
        },
        Expr::Column { qualifier, name } => {
            if row.column_type_oid(*qualifier, name).is_some() {
                let metadata = super::exec::ColTypeResolver::column_meta(
                    &RuntimeColumnTypes { row, catalog },
                    *qualifier,
                    name,
                )
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "record field's declared type is unavailable"
                    )
                })?;
                return Ok(DerivedCollation::implicit(
                    metadata.collation,
                    metadata.ctype.is_collatable(),
                ));
            }
            let value = row.collation(*qualifier, name);
            Ok(DerivedCollation::implicit(
                value,
                row.col_type(*qualifier, name)
                    .is_some_and(ColType::is_collatable),
            ))
        }
        Expr::SchemaColumn {
            schema,
            table,
            name,
        } => {
            let qualifier = crate::stack_format!(130, "{}.{}", schema, table);
            let value = row.collation(Some(qualifier.as_str()), name);
            Ok(DerivedCollation::implicit(
                value,
                row.col_type(Some(qualifier.as_str()), name)
                    .is_some_and(ColType::is_collatable),
            ))
        }
        Expr::Field { base, field } => match &**base {
            Expr::Call {
                kind: super::ast::CallKind::SqlSyntax,
                name,
                args,
                ..
            } if name.eq_ignore_ascii_case("row") => {
                let Some(mut position) = crate::sql::exec::RECORD_FIELD_NAMES
                    .iter()
                    .position(|name| name.eq_ignore_ascii_case(field))
                else {
                    return Ok(None);
                };
                for argument in *args {
                    let expansion = match argument {
                        Expr::WholeRow(_) => Some(*argument),
                        Expr::Field { base, field: "*" } => Some(*base),
                        _ => None,
                    };
                    if let Some(base) = expansion {
                        let mut index = 0;
                        let mut selected = None;
                        let width = crate::sql::exec::record_shape_metadata(
                            base,
                            &RuntimeColumnTypes { row, catalog },
                            |_, metadata| {
                                if index == position {
                                    selected = Some(metadata);
                                }
                                index += 1;
                            },
                        )?
                        .ok_or_else(|| crate::sql::exec::could_not_identify("*"))?;
                        if let Some(metadata) = selected {
                            return Ok(DerivedCollation::implicit(
                                metadata.collation,
                                metadata.ctype.is_collatable(),
                            ));
                        }
                        position -= width;
                    } else if position == 0 {
                        return expression_collation(argument, row, catalog);
                    } else {
                        position -= 1;
                    }
                }
                Ok(None)
            }
            Expr::WholeRow(table) => {
                let value = row.collation(Some(table), field);
                Ok(DerivedCollation::implicit(
                    value,
                    static_type(expression, row).is_some_and(ColType::is_collatable),
                ))
            }
            _ => {
                let value = crate::sql::exec::record_field_metadata(
                    base,
                    field,
                    &RuntimeColumnTypes { row, catalog },
                )
                .map_or(crate::sql::ast::Collation::None, |meta| meta.collation);
                Ok(DerivedCollation::implicit(
                    value,
                    static_type(expression, row).is_some_and(ColType::is_collatable),
                ))
            }
        },
        Expr::Binary {
            operator: BinaryOp::Concat,
            left,
            right,
            ..
        } => merge_derived_collations(
            expression_collation(left, row, catalog)?,
            expression_collation(right, row, catalog)?,
        ),
        Expr::Case {
            whens, otherwise, ..
        } => {
            let mut derived = None;
            for (_, result) in *whens {
                derived =
                    merge_derived_collations(derived, expression_collation(result, row, catalog)?)?;
            }
            if let Some(result) = otherwise {
                derived =
                    merge_derived_collations(derived, expression_collation(result, row, catalog)?)?;
            }
            Ok(derived)
        }
        Expr::Call { name, args, .. } if name.eq_ignore_ascii_case("nullif") => {
            match args.first() {
                Some(argument) => expression_collation(argument, row, catalog),
                None => Ok(None),
            }
        }
        Expr::Array(args) => {
            let mut derived = None;
            for argument in *args {
                derived = merge_derived_collations(
                    derived,
                    expression_collation(argument, row, catalog)?,
                )?;
            }
            Ok(derived)
        }
        Expr::Call { name, args, .. }
            if name.eq_ignore_ascii_case("coalesce")
                || name.eq_ignore_ascii_case("greatest")
                || name.eq_ignore_ascii_case("least")
                || collation_preserving_call(name) =>
        {
            let mut derived = None;
            for argument in *args {
                if matches!(argument, Expr::BoundDefault { .. }) {
                    continue;
                }
                derived = merge_derived_collations(
                    derived,
                    expression_collation(argument, row, catalog)?,
                )?;
            }
            Ok(derived)
        }
        Expr::Call { args, .. } if catalog.is_some() => {
            let hooks = EvalHooks {
                catalog,
                ..NO_HOOKS
            };
            let result = expression_type_identity(expression, row, &hooks)?.routine_argument_oid();
            let ctype = constructor_type_from_oid(result, &|oid| {
                catalog.and_then(|catalog| catalog.domain_base_type(oid))
            });
            if !ctype.is_some_and(ColType::is_collatable) {
                return Ok(None);
            }
            let mut derived = None;
            for argument in *args {
                if matches!(argument, Expr::BoundDefault { .. }) {
                    continue;
                }
                derived = merge_derived_collations(
                    derived,
                    routine_argument_collation(argument, row, catalog)?,
                )?;
            }
            Ok(DerivedCollation::for_input_type(
                derived,
                ctype.expect("collatable result was resolved"),
            ))
        }
        _ => Ok(None),
    }
}

/// Merge function argument collations, retaining InvalidOid when implicit
/// collations conflict. An explicit COLLATE clause takes precedence.
pub(crate) fn routine_input_collation<'a>(
    arguments: &[&Expr<'a>],
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<super::ast::Collation, SqlError> {
    let mut derived = None;
    for argument in arguments {
        let value = routine_argument_collation(argument, row, catalog)?;
        derived = merge_derived_collations(derived, value)?;
    }
    Ok(derived.map_or(Collation::None, DerivedCollation::input_collation))
}

/// Keep derivation strength until supplied argument collations combine.
pub(crate) fn routine_argument_collation<'a>(
    expression: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<Option<DerivedCollation>, SqlError> {
    Ok(expression_collation(expression, row, catalog)?.or_else(|| {
        static_type(expression, row)
            .is_some_and(ColType::is_collatable)
            .then_some(DerivedCollation {
                value: Collation::Default,
                explicit: false,
                explicit_at: crate::sql::ast::SourcePosition::UNKNOWN,
                indeterminate: false,
            })
    }))
}

/// PostgreSQL moves a top-level COLLATE outside a coercion. The conversion
/// function sees the underlying source; projected column collations stay intact.
pub(crate) fn coercion_source<'source, 'a>(mut expression: &'source Expr<'a>) -> &'source Expr<'a> {
    while let Expr::Collate { operand, .. } = expression {
        expression = operand;
    }
    expression
}

pub(crate) fn coercion_input_collation<'a>(
    expression: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<Collation, SqlError> {
    // Name/type validation precedes moving the parsed COLLATE decoration.
    let _ = routine_input_collation(&[expression], row, catalog)?;
    routine_input_collation(&[coercion_source(expression)], row, catalog)
}

/// Returns the collation required by an operation that compares or orders an
/// expression. An indeterminate collatable expression is rejected here rather
/// than being mistaken for a non-collatable value.
pub(crate) fn resolved_expression_collation<'a>(
    expression: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<crate::sql::ast::Collation, SqlError> {
    // A comparison of an expression with itself needs exactly its collation.
    resolve_comparison_collation(expression, expression, row, catalog)
}

/// Returns result metadata without requiring a usable comparison collation.
/// PostgreSQL permits this state through `UNION ALL` and diagnoses it only
/// when a later operation needs collation semantics.
pub(crate) fn described_expression_collation<'a>(
    expression: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    catalog: Option<&dyn CatalogAccess>,
) -> Result<
    (
        crate::sql::ast::Collation,
        crate::sql::types::CollationDerivation,
    ),
    SqlError,
> {
    use crate::sql::types::CollationDerivation;
    Ok(match expression_collation(expression, row, catalog)? {
        Some(value) if value.indeterminate => (
            crate::sql::ast::Collation::None,
            CollationDerivation::Indeterminate,
        ),
        Some(value) if value.explicit => (value.value, CollationDerivation::Explicit),
        Some(value) => (value.value, CollationDerivation::Implicit),
        None if static_type(expression, row).is_some_and(ColType::is_collatable) => (
            crate::sql::ast::Collation::Default,
            CollationDerivation::Implicit,
        ),
        None => (crate::sql::ast::Collation::None, CollationDerivation::None),
    })
}

/// Text functions whose result retains the input collation.  Non-text calls
/// deliberately stay absent: a catalog collation OID of zero is meaningful.
fn collation_preserving_call(name: &str) -> bool {
    [
        "lower",
        "upper",
        "initcap",
        "trim",
        "btrim",
        "ltrim",
        "rtrim",
        "replace",
        "translate",
        "regexp_replace",
        "overlay",
        "substring",
        "substr",
        "left",
        "right",
        "lpad",
        "rpad",
        "repeat",
        "concat",
        "concat_ws",
        "normalize",
        "casefold",
        "unistr",
    ]
    .iter()
    .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

pub(crate) fn common_type_error(error: super::types::CommonTypeError, context: &str) -> SqlError {
    match error {
        super::types::CommonTypeError::Category { left, right } => sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "{} types {} and {} cannot be matched",
            context,
            left.name(),
            right.name()
        ),
        super::types::CommonTypeError::Conversion { from, to } => sql_err!(
            sqlstate::CANNOT_COERCE,
            "{} could not convert type {} to {}",
            context,
            from.name(),
            to.name()
        ),
    }
}

pub(crate) fn unify_arr_elem(
    a: super::types::ArrElem,
    b: super::types::ArrElem,
) -> Result<super::types::ArrElem, SqlError> {
    super::types::common_array_element(a, b).map_err(|error| common_type_error(error, "ARRAY"))
}

#[derive(Clone, Copy)]
struct ArrayConstructorInput<'a> {
    expression: &'a Expr<'a>,
    nested: Option<&'a ArrayConstructorPlan<'a>>,
    cast: Option<&'a BoundCast>,
    site: Option<super::query::InvocationSite>,
    named_conversion: bool,
}

struct ArrayConstructorSites {
    position: Option<usize>,
    next: usize,
}

#[derive(Clone, Copy)]
struct ArrayConstructorPlan<'a> {
    element: ArrElem,
    multidimensional: bool,
    inputs: &'a [ArrayConstructorInput<'a>],
    named_type: Option<&'a str>,
    /// A named element conversion's context: explicit under a cast of the
    /// whole constructor, otherwise implicit.
    coercion: DomainCoercion,
    target_type_mod: i32,
}

#[expect(
    clippy::too_many_arguments,
    reason = "array conversion selection retains each lexical leaf and its explicit target type"
)]
fn prepare_array_constructor<'a>(
    items: &[&'a Expr<'a>],
    expected: Option<ArrElem>,
    target_type_mod: i32,
    binding: CastBinding,
    context: super::ast::CastContext,
    sites: &mut ArrayConstructorSites,
    arena: &'a Arena,
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<ArrayConstructorPlan<'a>, SqlError> {
    let types = array_constructor_type(
        items,
        expected,
        &|item| Ok(expression_type_identity(item, row, hooks)?.record_field_oid()),
        &|oid| {
            hooks
                .catalog
                .and_then(|catalog| catalog.domain_base_type(oid))
        },
    )?;
    let target_oid = if types.multidimensional {
        types.element.array_oid()
    } else {
        types.element.element_oid()
    };
    let defined_context = defined_cast_context(context);
    let mut named_type = None;
    let inputs = arena
        .alloc_slice_with(items.len(), |_| ArrayConstructorInput {
            expression: &Expr::Null,
            nested: None,
            cast: None,
            site: None,
            named_conversion: false,
        })
        .map_err(|_| arena_full())?;
    // Select every leaf conversion before the first source expression runs.
    // Each leaf then evaluates and converts before the following leaf.
    for (input, expression) in inputs.iter_mut().zip(items) {
        let nested = if let Expr::Array(children) = expression {
            let child = prepare_array_constructor(
                children,
                expected,
                target_type_mod,
                binding,
                context,
                sites,
                arena,
                row,
                hooks,
            )?;
            Some(&*arena.alloc(child).map_err(|_| arena_full())?)
        } else {
            None
        };
        let site = if nested.is_none() {
            let element = sites.next;
            sites.next = sites.next.checked_add(1).ok_or_else(arena_full)?;
            sites
                .position
                .map(|position| super::query::InvocationSite::ArrayElement { position, element })
        } else {
            None
        };
        let source_oid = match nested {
            Some(child) => child.element.array_oid(),
            None => expression_type_identity(expression, row, hooks)?.record_field_oid(),
        };
        let cast = if binding == CastBinding::Resolve && source_oid != target_oid {
            match hooks.catalog {
                Some(catalog) => catalog
                    .bind_defined_cast(source_oid, target_oid, defined_context)?
                    .map(|cast| {
                        arena
                            .alloc(cast)
                            .map(|cast| &*cast)
                            .map_err(|_| arena_full())
                    })
                    .transpose()?,
                None => None,
            }
        } else {
            None
        };
        let named_conversion =
            types.element.is_named() && source_oid != target_oid && cast.is_none();
        if named_conversion && named_type.is_none() {
            let catalog = hooks.catalog.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "array constructor named type catalog access is unavailable"
                )
            })?;
            named_type = Some(catalog.type_name(target_oid, arena)?.ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "array element has no declared type name"
                )
            })?);
        }
        *input = ArrayConstructorInput {
            expression,
            nested,
            cast,
            site,
            named_conversion,
        };
    }
    Ok(ArrayConstructorPlan {
        element: types.element,
        multidimensional: types.multidimensional,
        inputs,
        named_type,
        coercion: DomainCoercion::of_cast(context),

        target_type_mod,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "array execution preserves explicit element type modifier and evaluation context"
)]
fn eval_array_constructor<'a>(
    items: &[&'a Expr<'a>],
    expected: Option<ArrElem>,
    target_type_mod: i32,
    binding: CastBinding,
    context: super::ast::CastContext,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let mut sites = ArrayConstructorSites {
        position: match (expected, super::query::input_progress::invocation_site()) {
            (Some(_), Some(super::query::InvocationSite::Expression(position))) => Some(position),
            _ => None,
        },
        next: 0,
    };
    let plan = prepare_array_constructor(
        items,
        expected,
        target_type_mod,
        binding,
        context,
        &mut sites,
        arena,
        row,
        hooks,
    )?;
    execute_array_constructor(&plan, arena, params, row, hooks)
}

fn execute_array_constructor<'a>(
    plan: &ArrayConstructorPlan<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let element = plan.element;
    let vals = super::array::alloc_items(arena, plan.inputs.len())?;
    for (target, input) in vals.iter_mut().zip(plan.inputs) {
        let value = match input.nested {
            Some(nested) => execute_array_constructor(nested, arena, params, row, hooks)?,
            None => eval_full(input.expression, arena, params, row, hooks)?,
        };
        // A literal element's input function runs on the literal, which
        // positions its notices and errors.
        let convert = || -> Result<Datum<'a>, SqlError> {
            let value = match input.cast {
                Some(cast) => {
                    let _site = input
                        .site
                        .map(super::query::input_progress::enter_array_element);
                    hooks
                        .catalog
                        .expect("selected cast has a catalog")
                        .execute_bound_cast(
                            cast,
                            value,
                            plan.target_type_mod,
                            coercion_input_collation(input.expression, row, hooks.catalog)?,
                            arena,
                            hooks.sequences,
                        )?
                }
                None => value,
            };
            Ok(if plan.multidimensional {
                if input.cast.is_some() {
                    value
                } else if input.named_conversion {
                    hooks
                        .catalog
                        .expect("named array conversion has a catalog")
                        .cast_user_type(
                            plan.named_type
                                .expect("named array conversion has its declared name"),
                            value,
                            plan.coercion,
                            arena,
                            hooks.sequences,
                        )?
                        .ok_or_else(|| {
                            sql_err!(
                                sqlstate::INTERNAL_ERROR,
                                "array type has no catalog conversion"
                            )
                        })?
                } else if element.is_catalog_reference() {
                    reg_array_cast(value, element, hooks.catalog, arena)?
                } else {
                    cast_to(value, ColType::Array(element), arena)?
                }
            } else {
                coerce_array_constructor_element(
                    value,
                    input.named_conversion,
                    element,
                    plan.named_type,
                    plan.coercion,
                    arena,
                    hooks,
                )?
            })
        };
        *target = match input.expression {
            Expr::Str(text) if input.nested.is_none() => with_input_subject(text, convert)?,
            _ => convert()?,
        };
    }
    if plan.multidimensional {
        let mut child_shape = None;
        let mut empty = false;
        for value in vals.iter() {
            let shape = match *value {
                Datum::Null => {
                    empty = true;
                    continue;
                }
                Datum::Array { raw, .. } => {
                    super::array::shape(raw).expect("array datum invariant")
                }
                _ => {
                    return Err(sql_err!(
                        sqlstate::DATATYPE_MISMATCH,
                        "cannot merge incompatible arrays"
                    ));
                }
            };
            if shape.dimension_count() == 0 {
                empty = true;
            } else if child_shape.is_some_and(|child| child != shape) {
                return Err(array_constructor_shape_error());
            } else {
                child_shape = Some(shape);
            }
        }
        let Some(child) = child_shape else {
            return Ok(Datum::Array {
                element,
                raw: super::array::EMPTY,
            });
        };
        if empty {
            return Err(array_constructor_shape_error());
        }
        if child.dimension_count() == super::array::MAX_DIMENSIONS {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "number of array dimensions ({}) exceeds the maximum allowed ({})",
                child.dimension_count() + 1,
                super::array::MAX_DIMENSIONS
            ));
        }
        let shape = child.with_first(plan.inputs.len(), 1)?;
        let flattened = super::array::alloc_items(arena, shape.element_count())?;
        let mut count = 0;
        for value in vals.iter() {
            let Datum::Array {
                element: member,
                raw,
            } = *value
            else {
                unreachable!("validated nonempty child arrays");
            };
            count = load_array(raw, member, element, &mut *flattened, count, arena)?;
        }
        return Ok(Datum::Array {
            element,
            raw: super::array::build_shaped(flattened, shape, arena)?,
        });
    }
    Ok(Datum::Array {
        element,
        raw: super::array::build(vals, arena)?,
    })
}

fn coerce_array_constructor_element<'a>(
    mut value: Datum<'a>,
    named_conversion: bool,
    element: ArrElem,
    named_type: Option<&str>,
    coercion: DomainCoercion,
    arena: &'a Arena,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let ct = element.to_coltype();
    if named_conversion {
        value = hooks
            .catalog
            .expect("named conversion has a catalog")
            .cast_user_type(
                named_type.expect("prepared named conversion"),
                value,
                coercion,
                arena,
                hooks.sequences,
            )?
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "array element type has no catalog conversion"
                )
            })?;
    } else if element.is_catalog_reference() {
        return if ct == ColType::Regtype {
            regtype_cast(value, hooks.catalog, arena)
        } else {
            regobject_cast(value, ct, hooks.catalog, arena)
        };
    }
    if value.is_null() {
        return Ok(value);
    }
    match value {
        Datum::Bpchar(text) if ct == ColType::Bpchar => Ok(Datum::Text(text)),
        Datum::Composite { slot, .. } if matches!(ct, ColType::Composite(expected) if expected == Some(slot)) => {
            match hooks.catalog {
                Some(catalog) => catalog.composite_array_element(value, slot, arena),
                None => Ok(Datum::CompositeText {
                    slot,
                    physical_fields: 0,
                    text: arena.alloc_str_display(value).map_err(|_| arena_full())?,
                }),
            }
        }
        value @ Datum::CompositeText { slot, .. } if matches!(ct, ColType::Composite(expected) if expected == Some(slot)) => {
            Ok(value)
        }
        other => cast_to(other, ct, arena),
    }
}

fn array_constructor_shape_error() -> SqlError {
    sql_err!(
        sqlstate::ARRAY_SUBSCRIPT_ERROR,
        "multidimensional arrays must have array expressions with matching dimensions"
    )
}

pub(crate) struct ArrayConstructorType {
    pub element: ArrElem,
    pub multidimensional: bool,
}

pub(crate) fn constructor_type_from_oid(
    type_oid: i32,
    domain_base: &impl Fn(i32) -> Option<ColType>,
) -> Option<ColType> {
    if let Some((crate::storage::NamedTypeKind::Domain, creation, array)) =
        crate::storage::NamedTypeKind::from_oid(type_oid)
    {
        let base = domain_base(super::types::oid::domain_oid(creation))?;
        return if array {
            ArrElem::domain(creation, base).map(ColType::Array)
        } else {
            Some(base)
        };
    }
    // An information_schema domain constructs values of its base type.
    if let Some((domain, array)) =
        crate::sql::information_schema_domains::InformationSchemaDomain::from_oid(type_oid)
    {
        return if array {
            ArrElem::from_coltype(domain.base()).map(ColType::Array)
        } else {
            Some(domain.base())
        };
    }
    ColType::from_oid(type_oid)
}

/// Resolve declarations before evaluating values. Identical domains survive;
/// mixed declarations use their base types, including typed NULL members.
pub(crate) fn array_constructor_type<'a>(
    items: &[&Expr<'a>],
    expected: Option<ArrElem>,
    resolve: &impl Fn(&Expr<'a>) -> Result<i32, SqlError>,
    domain_base: &impl Fn(i32) -> Option<ColType>,
) -> Result<ArrayConstructorType, SqlError> {
    if items.is_empty() {
        return expected
            .map(|element| ArrayConstructorType {
                element,
                multidimensional: false,
            })
            .ok_or_else(|| {
                crate::sql::error_position::with_hint(
                    sql_err!(
                        sqlstate::INDETERMINATE_DATATYPE,
                        "cannot determine type of empty array"
                    ),
                    "Explicitly cast to the desired type, for example ARRAY[]::integer[].",
                )
            });
    }
    let mut candidate = None;
    let mut needs_validation = false;
    let mut first_oid = None;
    let mut identical = true;
    let mut multidimensional = false;
    for item in items {
        let type_oid = match item {
            Expr::Array(children) => ColType::Array(
                array_constructor_type(children, expected, resolve, domain_base)?.element,
            )
            .oid(),
            other => resolve(other)?,
        };
        if let Some(first) = first_oid {
            identical &= first == type_oid;
        } else {
            first_oid = Some(type_oid);
        }
        if type_oid == super::types::oid::UNKNOWN {
            continue;
        }
        let physical = constructor_type_from_oid(type_oid, domain_base).ok_or_else(|| {
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "array element type with OID {} is not supported",
                type_oid
            )
        })?;
        // Domains over arrays are scalar elements until differing input types
        // require stripping their domain identity.
        let is_domain = matches!(
            crate::storage::NamedTypeKind::from_oid(type_oid),
            Some((crate::storage::NamedTypeKind::Domain, _, false))
        );
        multidimensional |= matches!(physical, ColType::Array(_)) && !is_domain;
        if expected.is_none() {
            candidate = Some(match candidate {
                None => physical,
                Some(prior) => {
                    let next = super::types::common_builtin_candidate(prior, physical).map_err(
                        |error| {
                            crate::sql::error_position::at_expression(
                                common_type_error(error, "ARRAY"),
                                item,
                            )
                        },
                    )?;
                    needs_validation |= !super::types::builtin_implicit_cast(prior, next)
                        || !super::types::builtin_implicit_cast(physical, next);
                    next
                }
            });
        }
    }
    if let Some(element) = expected {
        return Ok(ArrayConstructorType {
            element,
            multidimensional,
        });
    }
    if identical
        && let Some((crate::storage::NamedTypeKind::Domain, creation, array)) =
            first_oid.and_then(crate::storage::NamedTypeKind::from_oid)
    {
        let base = domain_base(super::types::oid::domain_oid(creation))
            .ok_or_else(|| sql_err!(sqlstate::INTERNAL_ERROR, "array domain has no base type"))?;
        let element = ArrElem::domain(creation, base).ok_or_else(|| {
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "array domain base type is not supported"
            )
        })?;
        return Ok(ArrayConstructorType {
            element,
            multidimensional: array,
        });
    }
    let candidate = candidate.unwrap_or(ColType::Text);
    // Builtin candidate widening preserves prior implicit conversions. Revisit
    // declarations only after a failed pair, once all categories are checked.
    if needs_validation {
        for item in items {
            let type_oid = match item {
                Expr::Array(children) => ColType::Array(
                    array_constructor_type(children, expected, resolve, domain_base)?.element,
                )
                .oid(),
                other => resolve(other)?,
            };
            if type_oid != super::types::oid::UNKNOWN {
                let from = constructor_type_from_oid(type_oid, domain_base)
                    .expect("validated constructor declaration");
                if !super::types::builtin_implicit_cast(from, candidate) {
                    return Err(crate::sql::error_position::at_expression(
                        common_type_error(
                            super::types::CommonTypeError::Conversion {
                                from,
                                to: candidate,
                            },
                            "ARRAY",
                        ),
                        item,
                    ));
                }
            }
        }
    }
    let element = match candidate {
        ColType::Array(element) => {
            multidimensional = true;
            element
        }
        scalar => ArrElem::from_coltype(scalar).ok_or_else(|| {
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "array element type {} is not supported",
                scalar.name()
            )
        })?,
    };
    Ok(ArrayConstructorType {
        element,
        multidimensional,
    })
}

/// PostgreSQL names the argument types a call was made with, so that the
/// message says which function was looked for rather than only that one was:
/// `nosuchfunc(integer)`, not `nosuchfunc()`. The types are the static ones —
/// an argument is never evaluated to build an error about a function that will
/// not run — so an untyped literal is `unknown`, exactly as PostgreSQL has it.
pub(crate) fn undefined_function<'a, T>(
    name: &str,
    args: &[&Expr<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<T, SqlError> {
    let columns = RuntimeColumnTypes {
        row,
        catalog: hooks.catalog,
    };
    let mut types = [super::types::oid::UNKNOWN; crate::storage::MAX_ROUTINE_ARGUMENTS];
    if args.len() > types.len() {
        return Err(sql_err!(
            sqlstate::TOO_MANY_ARGUMENTS,
            "function has too many arguments"
        ));
    }
    for (output, argument) in types.iter_mut().zip(args) {
        *output = super::exec::infer_routine_argument_oid(argument, &columns)?;
    }
    Err(super::exec::function_lookup_error(
        name,
        &types[..args.len()],
        &[],
        super::exec::FunctionLookupFailure::Missing,
        &columns,
    ))
}

/// Normalize only a catalog-selected builtin. Written arguments stay as AST
/// nodes so each implementation retains its strictness and short-circuit rules.
/// PostgreSQL coerces an unknown-type literal argument of the selected
/// builtin to the parameter's declared type when it parses the call
/// (`round('1.5')` reads `'1.5'` as `double precision`). Numeric and boolean
/// parameters take that conversion here; the handlers of other parameter
/// types read the literal's text themselves.
pub(crate) fn coerce_unknown_builtin_arguments<'a, 'b>(
    oid: i32,
    args: &'b [&'a Expr<'a>],
    variadic: bool,
    arena: &'a Arena,
) -> Result<&'b [&'a Expr<'a>], SqlError>
where
    'a: 'b,
{
    let Some(declaration) = super::catalog::builtin_callable_by_oid(oid) else {
        return Ok(args);
    };
    // An expanded variadic call passes its trailing arguments as elements.
    let declared = |position: usize| -> Option<ColType> {
        let oid = match declaration.variadic_element {
            Some(element) if !variadic && position + 1 >= declaration.arguments.len() => element,
            _ => *declaration.arguments.get(position)?,
        };
        ColType::from_oid(oid).filter(|ctype| {
            matches!(
                ctype,
                ColType::Int2
                    | ColType::Int4
                    | ColType::Int8
                    | ColType::Float4
                    | ColType::Float8
                    | ColType::Numeric
                    | ColType::Bool
            )
        })
    };
    if !args.iter().enumerate().any(|(position, argument)| {
        matches!(argument, Expr::Str(_)) && declared(position).is_some()
    }) {
        return Ok(args);
    }
    let coerced = arena
        .alloc_slice_with(args.len(), |position| args[position])
        .map_err(|_| arena_full())?;
    for (position, argument) in coerced.iter_mut().enumerate() {
        if let (Expr::Str(_), Some(ctype)) = (*argument, declared(position)) {
            *argument = arena
                .alloc(Expr::Cast {
                    source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                    operand: argument,
                    type_name: ctype.name(),
                    type_mod: -1,
                    binding: crate::sql::ast::CastBinding::Resolve,
                    context: crate::sql::ast::CastContext::Implicit,
                })
                .map_err(|_| arena_full())?;
        }
    }
    Ok(coerced)
}

pub(crate) fn bind_builtin_arguments<'a, 'b>(
    oid: i32,
    args: &'b [&'a Expr<'a>],
    argument_names: &[Option<&str>],
    variadic: bool,
    arena: &'a Arena,
) -> Result<&'b [&'a Expr<'a>], SqlError>
where
    'a: 'b,
{
    let declaration = super::catalog::builtin_callable_by_oid(oid).ok_or_else(|| {
        sql_err!(
            sqlstate::INTERNAL_ERROR,
            "selected builtin function {} has no declaration",
            oid
        )
    })?;
    let mapping =
        crate::storage::Storage::builtin_call_mapping(oid, argument_names, args.len(), variadic)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "selected builtin function {} has an invalid argument mapping",
                    oid
                )
            })?;
    let count = if declaration.variadic_element.is_some() && !variadic {
        declaration.arguments.len().max(args.len())
    } else {
        declaration.arguments.len()
    };
    if count == args.len() && argument_names.iter().all(Option::is_none) {
        return Ok(args);
    }
    let mut ordered = [None; crate::storage::MAX_ROUTINE_ARGUMENTS];
    let tail = declaration.arguments.len().checked_sub(1);
    let mut expanded = 0;
    for (argument, declared) in args.iter().zip(mapping) {
        let mut position = usize::from(declared);
        if declaration.variadic_element.is_some() && !variadic && Some(position) == tail {
            position += expanded;
            expanded += 1;
        }
        ordered[position] = Some(*argument);
    }
    if ordered[..count].iter().any(Option::is_none) {
        let source = declaration.defaults.ok_or_else(|| {
            sql_err!(
                sqlstate::INTERNAL_ERROR,
                "builtin function {} has no declared defaults",
                oid
            )
        })?;
        let defaults = super::parser::parse_expression_list(source, arena)?;
        if defaults.len() != declaration.arguments.len() - declaration.required_arguments {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "builtin function {} has inconsistent defaults",
                oid
            ));
        }
        for (position, output) in ordered.iter_mut().enumerate().take(count) {
            if output.is_some() {
                continue;
            }
            let expression = defaults
                .get(
                    position
                        .checked_sub(declaration.required_arguments)
                        .ok_or_else(|| {
                            sql_err!(
                                sqlstate::INTERNAL_ERROR,
                                "builtin function {} is missing a required input",
                                oid
                            )
                        })?,
                )
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::INTERNAL_ERROR,
                        "builtin function {} is missing an input default",
                        oid
                    )
                })?;
            let expression = bind_builtin_default(expression, arena)?;
            *output = Some(
                &*arena
                    .alloc(Expr::BoundDefault {
                        expression,
                        type_oid: declaration.arguments[position],
                    })
                    .map_err(|_| arena_full())?,
            );
        }
    }
    arena
        .alloc_slice_with(count, |index| {
            ordered[index].expect("all selected builtin inputs are bound")
        })
        .map(|arguments| &*arguments)
        .map_err(|_| arena_full())
}

fn bind_builtin_default<'a>(
    expression: &'a Expr<'a>,
    arena: &'a Arena,
) -> Result<&'a Expr<'a>, SqlError> {
    match *expression {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::NumericLit(_)
        | Expr::Str(_)
        | Expr::BoundLiteral { .. } => Ok(expression),
        Expr::Cast {
            operand,
            type_name,
            type_mod,
            context,
            ..
        } => {
            if ColType::from_sql_name(type_name).is_none() {
                return Err(sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "builtin input default uses an unknown type"
                ));
            }
            let operand = bind_builtin_default(operand, arena)?;
            arena
                .alloc(Expr::Cast {
                    source_position: crate::sql::ast::SourcePosition::UNKNOWN,
                    operand,
                    type_name,
                    type_mod,
                    binding: super::ast::CastBinding::Builtin,
                    context,
                })
                .map(|expression| &*expression)
                .map_err(|_| arena_full())
        }
        _ => Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "builtin input default is not a catalog literal"
        )),
    }
}

pub(crate) fn builtin_operator_function<'a>(
    oid: i32,
    args: &[&'a Expr<'a>],
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Option<Result<Datum<'a>, SqlError>> {
    let (operator, left_type, right_type) = super::catalog::builtin_operator_function(oid)?;
    let strict = super::catalog::builtin_callable_by_oid(oid)?.catalog.strict;
    Some((|| {
        let [left, right] = args else {
            return Err(sql_err!(
                sqlstate::INTERNAL_ERROR,
                "bound operator function argument contract changed"
            ));
        };
        let comparison_collation = if operators::Comparison::from_binary(operator).is_some() {
            Some(resolve_comparison_collation(
                left,
                right,
                row,
                hooks.catalog,
            )?)
        } else {
            None
        };
        let convert = |expression, target: ColType| {
            let value = eval_full(expression, arena, params, row, hooks)?;
            let source = expression_type_identity(expression, row, hooks)?.routine_argument_oid();
            let value = if source == target.oid() {
                value
            } else if let Some(catalog) = hooks.catalog
                && let Some(value) = catalog.cast_defined(
                    source,
                    target.oid(),
                    -1,
                    value,
                    DefinedCastContext::Implicit,
                    coercion_input_collation(expression, row, hooks.catalog)?,
                    arena,
                    hooks.sequences,
                )?
            {
                value
            } else {
                cast_to(value, target, arena)?
            };
            match (target, value) {
                (ColType::AclItem, Datum::Text(text)) => {
                    let catalog = hooks.catalog.ok_or_else(|| {
                        sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "aclitem role catalog access is unavailable"
                        )
                    })?;
                    crate::sql::acl::from_text(text, catalog, arena).map(Datum::AclItem)
                }
                (ColType::Array(ArrElem::AclItem), value) => {
                    materialize_acl_value(value, hooks, arena)
                }
                (_, value) => Ok(value),
            }
        };
        let mut values = [Datum::Null; 2];
        let mut constants = [false; 2];
        let targets = [left_type, right_type];
        for (index, expression) in args.iter().enumerate() {
            constants[index] = constant_evaluation(expression, hooks.catalog)?
                != Some(ExpressionEvaluation::Runtime);
            if constants[index] {
                values[index] = convert(*expression, targets[index])?;
            }
        }
        if strict
            && constants
                .iter()
                .zip(values)
                .any(|(constant, value)| *constant && value.is_null())
        {
            return Ok(Datum::Null);
        }
        for (index, expression) in args.iter().enumerate() {
            if !constants[index] {
                values[index] = convert(*expression, targets[index])?;
            }
        }
        if strict && values.iter().any(|value| value.is_null()) {
            return Ok(Datum::Null);
        }
        Ok(eval_binary_values(
            BinaryExpression {
                operator,
                left,
                right,
                search_catalog: false,
                nulls: OperatorNulls::RoutineStrictness,
            },
            values[0],
            values[1],
            comparison_collation,
            arena,
            row,
            hooks,
        )?
        .value)
    })())
}

/// Execute an already selected builtin without another namespace lookup.
pub(crate) fn call_builtin_oid<'a>(
    oid: i32,
    values: &[Datum<'a>],
    types: &[i32],
    arena: &'a Arena,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let declaration = super::catalog::builtin_callable_by_oid(oid).ok_or_else(|| {
        sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "bound builtin function with OID {} does not exist",
            oid
        )
    })?;
    if values.len() != types.len() {
        return Err(sql_err!(
            sqlstate::INTERNAL_ERROR,
            "bound builtin argument type count changed"
        ));
    }
    let nodes: &'a [Expr<'a>] = arena
        .alloc_slice_with(values.len(), |index| Expr::Param(index as u32 + 1))
        .map_err(|_| arena_full())?;
    let arguments = arena
        .alloc_slice_with(values.len(), |index| &nodes[index])
        .map_err(|_| arena_full())?;
    super::exec::with_bound_parameter_types(types, || {
        call(
            declaration.name,
            arguments,
            CallSyntax {
                argument_names: &[],
                variadic: false,
                star: false,
                builtin: Some((oid, declaration.schema)),
                kind: super::ast::CallKind::Routine,
            },
            arena,
            values,
            &NoColumns,
            hooks,
        )
    })
}

#[derive(Clone, Copy)]
struct CallSyntax<'slice, 'text> {
    argument_names: &'slice [Option<&'text str>],
    variadic: bool,
    star: bool,
    builtin: Option<(i32, &'static str)>,
    kind: super::ast::CallKind,
}

impl CallSyntax<'static, 'static> {
    const fn ordinary() -> Self {
        Self {
            argument_names: &[],
            variadic: false,
            star: false,
            builtin: None,
            kind: super::ast::CallKind::Routine,
        }
    }
}

pub(crate) fn is_backend_request(name: &str) -> bool {
    matches!(
        name.strip_prefix("pg_catalog.").unwrap_or(name),
        "pg_cancel_backend" | "pg_terminate_backend" | "pg_reload_conf"
    )
}

fn call<'a>(
    written_name: &str,
    args: &[&'a Expr<'a>],
    syntax: CallSyntax<'_, '_>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let CallSyntax {
        argument_names,
        variadic,
        star,
        builtin,
        kind,
    } = syntax;
    let args = if let Some((oid, _)) = builtin {
        if let Some(catalog) = hooks.catalog {
            catalog.require_builtin_routine_execute(oid)?;
        }
        let bound = bind_builtin_arguments(oid, args, argument_names, variadic, arena)?;
        coerce_unknown_builtin_arguments(oid, bound, variadic, arena)?
    } else {
        args
    };
    if let Some((oid, _)) = builtin
        && let Some(catalog) = hooks.catalog
        && catalog.builtin_routine_strict(oid) == Some(true)
        && super::catalog::builtin_callable_by_oid(oid)
            .is_some_and(|routine| !routine.catalog.strict)
        && args.iter().any(|argument| is_null_constant(argument))
    {
        // `ALTER FUNCTION ... STRICT` made `pg_proc` mark this built-in
        // strict: PostgreSQL's planner folds a call with a constant NULL
        // input to NULL, while execution keeps the built-in's own null
        // handling, so a later NULL still reaches it.
        return Ok(Datum::Null);
    }
    // Only a declared variadic handler unpacks the selected final input.
    let variadic = variadic
        && builtin.is_none_or(|(oid, _)| {
            super::catalog::builtin_callable_by_oid(oid)
                .expect("selected builtin declaration")
                .variadic_element
                .is_some()
        });
    let argument_names = if builtin.is_some() {
        &[][..]
    } else {
        argument_names
    };
    if written_name.starts_with("pg_catalog.")
        && matches!(
            written_name.strip_prefix("pg_catalog."),
            Some(
                "coalesce"
                    | "greatest"
                    | "least"
                    | "nullif"
                    | "row"
                    | "trim"
                    | "current_date"
                    | "current_time"
                    | "current_timestamp"
                    | "localtime"
                    | "localtimestamp"
                    | "current_role"
                    | "user"
                    | "current_catalog"
            )
        )
    {
        return undefined_function(written_name, args, row, hooks);
    }
    if kind == super::ast::CallKind::Routine
        && builtin.is_none()
        && sql_syntax_call_name(written_name)
        && super::catalog::builtin_callable_schema(written_name).is_none()
    {
        return undefined_function(written_name, args, row, hooks);
    }
    if (written_name == "_pg_expandarray" || written_name == "pg_catalog._pg_expandarray")
        && super::query::builtin_set_routine_name(written_name).is_none()
    {
        return undefined_function(written_name, args, row, hooks);
    }
    let name = if let Some((oid, _)) = builtin {
        super::catalog::builtin_callable_by_oid(oid)
            .ok_or_else(|| {
                sql_err!(
                    sqlstate::INTERNAL_ERROR,
                    "selected builtin function {} has no declaration",
                    oid
                )
            })?
            .name
    } else {
        super::query::builtin_set_routine_name(written_name).unwrap_or_else(|| {
            written_name
                .strip_prefix("pg_catalog.")
                .unwrap_or(written_name)
        })
    };
    // A volatile built-in may change shared state, so a shared step reruns
    // exclusively before calling one. Sequence calls replay from the
    // statement's log, so they protect themselves as replayable effects.
    if super::ast::is_volatile_function(name) {
        // A sequence reserves or sets its value in one hold of the sequence
        // catalog's lock, so a writing statement takes values beside other
        // writers. Backend signals use the shared registry and reload is a
        // request to the reactor, so they can be issued beside a running query.
        let sequence = is_sequence_function(name);
        let control =
            crate::sql::step_gate::in_backend_request_statement() && is_backend_request(name);
        if !(control || sequence && crate::sql::step_gate::in_writer_statement()) {
            crate::sql::step_gate::require_exclusive()?;
        }
        if !sequence {
            super::query::protect_unreplayable_effect();
        }
    }
    if let Some((oid, _)) = builtin
        && let Some(result) = builtin_operator_function(oid, args, arena, params, row, hooks)
    {
        return result;
    }
    if let Some((oid, _)) = builtin
        && let Some(expression) = builtin_function_expression(oid, args, arena)?
    {
        return eval_full(expression, arena, params, row, hooks);
    }
    let arity = |n: usize| -> Result<(), SqlError> {
        if args.len() != n || star {
            Err(sql_err!(
                sqlstate::UNDEFINED_FUNCTION,
                "function {}(...) with {} arguments does not exist",
                written_name,
                if star { 1 } else { args.len() }
            ))
        } else {
            Ok(())
        }
    };
    if argument_names.is_empty()
        && let Some(result) =
            super::statistics::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) =
            super::logical_replication::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) =
            super::large_object::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && !variadic
        && let Some(result) = funcs::hashing::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::bytea::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::math::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::money::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if let Some(result) =
        funcs::uuid::dispatch(name, args, argument_names, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::identity::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::acl::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::lsn::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::typmod::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) =
            funcs::string::dispatch(name, args, star, variadic, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::datetime::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) =
            funcs::json::dispatch(name, args, star, variadic, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::xml::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && !variadic
        && let Some(result) = funcs::array::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::net::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) =
            funcs::range::dispatch(name, args, star, variadic, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::geometry::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) =
            funcs::full_text::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if let Some(result) =
        funcs::regex::dispatch(name, args, argument_names, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) = funcs::system::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) =
            funcs::conditional::dispatch(name, args, star, arena, params, row, hooks)
    {
        return result;
    }
    if argument_names.is_empty()
        && let Some(result) =
            funcs::misc::dispatch(name, args, star, variadic, arena, params, row, hooks)
    {
        return result;
    }
    if name.eq_ignore_ascii_case("merge_action") {
        arity(0)?;
        return hooks.merge_action.map(Datum::Text).ok_or_else(|| {
            sql_err!(
                sqlstate::FEATURE_NOT_SUPPORTED,
                "merge_action() can only be used in MERGE RETURNING"
            )
        });
    }
    if !star
        && builtin.is_none()
        && let Some(catalog) = hooks.catalog
        && ((kind == super::ast::CallKind::Routine
            && catalog.has_routine_candidate(written_name, args.len()))
            || (kind == super::ast::CallKind::SqlSyntax
                && crate::sql::ast::catalog_operator_call(written_name).is_some()))
    {
        let argument_type_oids = arena
            .alloc_slice_with(args.len(), |_| crate::sql::types::oid::UNKNOWN)
            .map_err(|_| arena_full())?;
        for (slot, argument) in args.iter().enumerate() {
            argument_type_oids[slot] =
                expression_type_identity(argument, row, hooks)?.routine_argument_oid();
        }
        if args.len() == 1
            && let Some((schema, "!!")) = crate::sql::ast::catalog_operator_call(written_name)
            && schema.is_none_or(|schema| schema.eq_ignore_ascii_case("pg_catalog"))
            && argument_type_oids[0] == crate::sql::types::oid::TSQUERY
        {
            return match eval_full(args[0], arena, params, row, hooks)? {
                Datum::Null => Ok(Datum::Null),
                Datum::TsQuery(query) => crate::sql::full_text::not_query(query.as_str(), arena)
                    .map(crate::sql::full_text::restore_query)
                    .map(Datum::TsQuery),
                _ => unreachable!("tsquery operator argument identity"),
            };
        }
        if let Some(target) = catalog.resolve_routine_call(
            written_name,
            kind,
            None,
            argument_names,
            variadic,
            argument_type_oids,
        )? {
            if matches!(target, RoutineCallTarget::Builtin { .. }) {
                return undefined_function(written_name, args, row, hooks);
            }
            return catalog.call_routine(
                target,
                args,
                argument_type_oids,
                &|argument| routine_argument_collation(argument, row, hooks.catalog),
                &mut |argument| eval_full(argument, arena, params, row, hooks),
                arena,
            );
        }
    }
    match name {
        "count"
        | "sum"
        | "avg"
        | "min"
        | "max"
        | "bool_and"
        | "bool_or"
        | "every"
        | "string_agg"
        | "range_agg"
        | "range_intersect_agg" => Err(sql_err!(
            sqlstate::GROUPING_ERROR,
            "aggregate functions are not allowed here"
        )),
        // Sequence functions: side-effecting, so they run through the
        // `hooks.sequences` bridge (interior-mutable) rather than as pure eval.
        "nextval" | "currval" | "setval" => {
            if name == "setval" {
                if args.len() != 2 && args.len() != 3 || star {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "function setval(...) with {} arguments does not exist",
                        args.len()
                    ));
                }
            } else {
                arity(1)?;
            }
            let engine = hooks.sequences.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "{}() cannot be used in this context",
                    name
                )
            })?;
            let Some(values) = args::strict_arguments::<3>(args, arena, params, row, hooks)? else {
                return Ok(Datum::Null);
            };
            let seq_name = match values[0] {
                Datum::Text(value) => SequenceReference::Name(value),
                Datum::Oid(value) => SequenceReference::Oid(value),
                Datum::Int2(value) => SequenceReference::Oid(i32::from(value) as u32),
                Datum::Int4(value) => SequenceReference::Oid(value as u32),
                Datum::Int8(value) => {
                    SequenceReference::Oid(u32::try_from(value).map_err(|_| overflow("oid"))?)
                }
                Datum::RegObject {
                    type_oid: super::types::oid::REGCLASS,
                    referenced_oid,
                    ..
                } => SequenceReference::Oid(referenced_oid as u32),
                other => {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "function {}({}) does not exist",
                        name,
                        type_name_of(&other)
                    ));
                }
            };
            let result = match name {
                "nextval" => engine.nextval(seq_name)?,
                "currval" => engine.currval(seq_name)?,
                _ => {
                    let value = match values[1] {
                        Datum::Int2(value) => i64::from(value),
                        Datum::Int4(value) => i64::from(value),
                        Datum::Int8(value) => value,
                        other => return Err(function_argument_mismatch(name, &other)),
                    };
                    let is_called = if args.len() == 3 {
                        match values[2] {
                            Datum::Bool(value) => value,
                            other => return Err(function_argument_mismatch(name, &other)),
                        }
                    } else {
                        true
                    };
                    engine.setval(seq_name, value, is_called)?
                }
            };
            Ok(Datum::Int8(result))
        }
        "lastval" => {
            arity(0)?;
            let engine = hooks.sequences.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "lastval() cannot be used in this context"
                )
            })?;
            Ok(Datum::Int8(engine.lastval()?))
        }
        // Set-returning functions: during expansion `hooks.srf_index` (1-based)
        // selects which element/value this output row carries.
        "unnest" => {
            arity(1)?;
            let a = eval_full(args[0], arena, params, row, hooks)?;
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            if let Some(input) = super::array::Input::from_datum(a) {
                return Ok(input.get(k - 1).unwrap_or(Datum::Null));
            }
            match a {
                Datum::Multirange { text, kind } => Ok(
                    if let Some(component) = crate::sql::range::component_at(text, k - 1)? {
                        Datum::Range {
                            text: component,
                            kind,
                        }
                    } else {
                        Datum::Null
                    },
                ),
                Datum::Null => Ok(Datum::Null),
                _ => Err(function_argument_mismatch("unnest", &a)),
            }
        }
        "generate_series" => {
            if !(2..=3).contains(&args.len()) {
                return Err(arity_err(name, args.len()));
            }
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })? as i64;
            let start = eval_full(args[0], arena, params, row, hooks)?;
            let stop = eval_full(args[1], arena, params, row, hooks)?;
            let step = if args.len() == 3 {
                eval_full(args[2], arena, params, row, hooks)?
            } else {
                Datum::Int4(1)
            };
            if let (Some(s), Some(e), Some(st)) = (as_i64(&start), as_i64(&stop), as_i64(&step)) {
                let v = s + (k - 1) * st;
                // Past the end of this series (a shorter SRF paired with a longer
                // one runs out): NULL, matching PostgreSQL's lockstep expansion.
                if st == 0 || (st > 0 && v > e) || (st < 0 && v < e) {
                    return Ok(Datum::Null);
                }
                // int4 unless an argument is int8 or the value overflows int4.
                let wide = matches!(start, Datum::Int8(_))
                    || matches!(stop, Datum::Int8(_))
                    || matches!(step, Datum::Int8(_));
                return Ok(if !wide && i32::try_from(v).is_ok() {
                    Datum::Int4(v as i32)
                } else {
                    Datum::Int8(v)
                });
            }
            if let Some((base, kind)) = timestamp_series_start(&start)? {
                if args.len() != 3 {
                    return Err(sql_err!(
                        sqlstate::UNDEFINED_FUNCTION,
                        "generate_series over timestamps requires a step"
                    ));
                }
                let stop_micros =
                    timestamp_series_start(&cast_to(stop, kind.coltype(), arena)?)?.map(|(m, _)| m);
                // The step is an interval — coerce a bare string literal, as
                // PostgreSQL's function resolution does.
                let Datum::Interval(step_iv) = cast_to(step, ColType::Interval, arena)? else {
                    return Ok(Datum::Null);
                };
                // Iterative addition — calendar month/day arithmetic does not
                // distribute over multiplication, so the k-th value is `start`
                // stepped k-1 times (matching PostgreSQL).
                let mut v = base;
                for _ in 1..k {
                    v = super::datetime::add_interval(v, step_iv);
                }
                // Past the end of this series (lockstep with a longer SRF): NULL.
                let positive = interval_is_positive(step_iv);
                return match stop_micros {
                    Some(stop) if (positive && v > stop) || (!positive && v < stop) => {
                        Ok(Datum::Null)
                    }
                    Some(_) => Ok(kind.datum(v)),
                    None => Ok(Datum::Null),
                };
            }
            if start.is_null() || stop.is_null() || step.is_null() {
                return Ok(Datum::Null);
            }
            let (Datum::Numeric(start), Datum::Numeric(stop), Datum::Numeric(step)) = (
                cast_to(start, ColType::Numeric, arena)?,
                cast_to(stop, ColType::Numeric, arena)?,
                cast_to(step, ColType::Numeric, arena)?,
            ) else {
                return Ok(Datum::Null);
            };
            Ok(numeric_series_at(start, stop, step, k as usize, arena)?
                .map_or(Datum::Null, Datum::Numeric))
        }
        // Set-returning `regexp_matches(string, pattern [, flags])`: for the
        // current expansion index k, the capture groups of the k-th match as a
        // text[] (or the whole match when the pattern has no groups). NULLs
        // (arguments or non-participating groups) follow PostgreSQL.
        "regexp_matches" => {
            if !(2..=3).contains(&args.len()) {
                return Err(arity_err(name, args.len()));
            }
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            let (Some(string), Some(pattern)) = (
                text_arg(name, args, 0, arena, params, row, hooks)?,
                text_arg(name, args, 1, arena, params, row, hooks)?,
            ) else {
                return Ok(Datum::Null);
            };
            let flags = if args.len() == 3 {
                text_arg(name, args, 2, arena, params, row, hooks)?.unwrap_or("")
            } else {
                ""
            };
            let parsed = regexp_options(flags)?;
            let mut spans = [(-1i64, -1i64); super::regex::MAX_GROUPS];
            let mut from = 0usize;
            let mut count = 0usize;
            loop {
                let Some(((mstart, mend), ng)) = super::regex::find_captures_with_options(
                    pattern,
                    string,
                    from,
                    parsed.options,
                    &mut spans,
                )?
                else {
                    return Ok(Datum::Null);
                };
                count += 1;
                if count == k {
                    return pattern::regexp_match_array(
                        string,
                        (mstart, mend),
                        &spans[..ng],
                        arena,
                    );
                }
                if !parsed.global {
                    return Ok(Datum::Null);
                }
                let Some(next) = super::regex::next_match_from(string, mstart, mend) else {
                    return Ok(Datum::Null);
                };
                from = next;
            }
        }
        // `_pg_expandarray` keeps the element's SQL type separate from the
        // integer ordinal, including text, domains and named array elements.
        "_pg_expandarray" => {
            arity(1)?;
            let array = eval_full(args[0], arena, params, row, hooks)?;
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            let (value, type_oid) = match array {
                Datum::Array { element, raw } => (
                    super::array::get(raw, element, k - 1).unwrap_or(Datum::Null),
                    element.element_oid(),
                ),
                Datum::Int2Vector { raw, .. } => (
                    raw.as_chunks::<2>()
                        .0
                        .get(k - 1)
                        .map(|bytes| Datum::Int2(i16::from_le_bytes(*bytes)))
                        .unwrap_or(Datum::Null),
                    super::types::oid::INT2,
                ),
                Datum::OidVector { raw, .. } => (
                    raw.as_chunks::<4>()
                        .0
                        .get(k - 1)
                        .map(|bytes| Datum::Oid(u32::from_le_bytes(*bytes)))
                        .unwrap_or(Datum::Null),
                    super::types::oid::OID,
                ),
                Datum::Null => return Ok(Datum::Null),
                _ => return Err(function_argument_mismatch("_pg_expandarray", &array)),
            };
            let ordinal = i32::try_from(k).map_err(|_| {
                sql_err!(
                    sqlstate::PROGRAM_LIMIT_EXCEEDED,
                    "array expansion ordinal exceeds integer range"
                )
            })?;
            let fields = arena
                .alloc_slice_copy(&[
                    super::types::RecordField {
                        name: "x",
                        type_oid,
                        type_mod: -1,
                        value,
                    },
                    super::types::RecordField {
                        name: "n",
                        type_oid: super::types::oid::INT4,
                        type_mod: -1,
                        value: Datum::Int4(ordinal),
                    },
                ])
                .map_err(|_| arena_full())?;
            Ok(Datum::Record(fields))
        }
        // Set-returning `jsonb_object_keys(obj)` / `json_object_keys(obj)`
        // yield each key of the object as one text row.
        // Set-returning `regexp_split_to_table(source, pattern [, flags])`:
        // the k-th split piece for the current expansion index.
        "regexp_split_to_table" => {
            if !(2..=3).contains(&args.len()) {
                return Err(arity_err(name, args.len()));
            }
            let (Some(src), Some(pat)) = (
                text_arg(name, args, 0, arena, params, row, hooks)?,
                text_arg(name, args, 1, arena, params, row, hooks)?,
            ) else {
                return Ok(Datum::Null);
            };
            let parsed = if args.len() == 3 {
                let Some(flags) = text_arg(name, args, 2, arena, params, row, hooks)? else {
                    return Ok(Datum::Null);
                };
                regexp_options(flags)?
            } else {
                regexp_options("")?
            };
            if parsed.global {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "regexp_split_to_table() does not support the \"global\" option"
                ));
            }
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            Ok(regex_split_piece_at_pub(src, pat, parsed.options, k - 1)?
                .map(Datum::Text)
                .unwrap_or(Datum::Null))
        }
        // Set-returning `string_to_table(string, delimiter [, null_string])`:
        // the k-th piece for the current expansion index. The split rule is
        // shared with `string_to_array`, so the two cannot disagree.
        "string_to_table" => {
            if !(2..=3).contains(&args.len()) {
                return Err(arity_err(name, args.len()));
            }
            let Some(source) = text_arg(name, args, 0, arena, params, row, hooks)? else {
                return Ok(Datum::Null);
            };
            // A NULL delimiter splits into characters rather than yielding NULL.
            let delimiter = text_arg(name, args, 1, arena, params, row, hooks)?;
            let null_string = if args.len() == 3 {
                text_arg(name, args, 2, arena, params, row, hooks)?
            } else {
                None
            };
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            Ok(match split_piece_at(source, delimiter, k - 1) {
                Some(piece) if null_string == Some(piece) => Datum::Null,
                Some(piece) => Datum::Text(arena.alloc_str(piece).map_err(|_| arena_full())?),
                None => Datum::Null,
            })
        }
        // Set-returning `generate_subscripts(array, dim [, reverse])`.
        "generate_subscripts" => {
            if !(2..=3).contains(&args.len()) {
                return Err(arity_err(name, args.len()));
            }
            let input = match eval_full(args[0], arena, params, row, hooks)? {
                Datum::Null => return Ok(Datum::Null),
                value => super::array::Input::from_datum(value)
                    .ok_or_else(|| function_argument_mismatch("generate_subscripts", &value))?,
            };
            let dim = match eval_full(args[1], arena, params, row, hooks)? {
                Datum::Int2(v) => v as i64,
                Datum::Int4(v) => v as i64,
                Datum::Int8(v) => v,
                Datum::Null => return Ok(Datum::Null),
                other => {
                    return Err(function_argument_mismatch("generate_subscripts", &other));
                }
            };
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            let reverse = if args.len() == 3 {
                match eval_full(args[2], arena, params, row, hooks)? {
                    Datum::Bool(reverse) => reverse,
                    Datum::Null => return Ok(Datum::Null),
                    other => {
                        return Err(function_argument_mismatch("generate_subscripts", &other));
                    }
                }
            } else {
                false
            };
            let dimension = usize::try_from(dim).ok().and_then(|dim| dim.checked_sub(1));
            let Some(dimension) = dimension else {
                return Ok(Datum::Null);
            };
            let Some((length, lower, upper)) = input.bounds(dimension)? else {
                return Ok(Datum::Null);
            };
            if k > length {
                return Ok(Datum::Null);
            }
            let offset = i32::try_from(k - 1).expect("array dimension fits i32");
            let subscript = if reverse {
                upper - offset
            } else {
                lower + offset
            };
            Ok(Datum::Int4(subscript))
        }
        "jsonb_path_query" | "jsonb_path_query_tz" => {
            if !(2..=4).contains(&args.len()) || star {
                return Err(arity_err(name, args.len()));
            }
            let target = eval_full(args[0], arena, params, row, hooks)?;
            let path = eval_full(args[1], arena, params, row, hooks)?;
            let variables = if args.len() >= 3 {
                Some(eval_full(args[2], arena, params, row, hooks)?)
            } else {
                None
            };
            let silent = if args.len() == 4 {
                Some(eval_full(args[3], arena, params, row, hooks)?)
            } else {
                None
            };
            let Some(values) = funcs::json::path_query_values(
                target,
                path,
                variables,
                silent,
                name.ends_with("_tz"),
                arena,
            )?
            else {
                return Ok(Datum::Null);
            };
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            let Some(value) = values.get(k - 1) else {
                return Ok(Datum::Null);
            };
            Ok(Datum::Json {
                text: json_to_text(value, arena)?,
                jsonb: true,
            })
        }
        "jsonb_object_keys" | "json_object_keys" => {
            arity(1)?;
            let jsonb = name.starts_with("jsonb");
            let text = match eval_full(args[0], arena, params, row, hooks)? {
                Datum::Json { text, .. } => text,
                Datum::Text(s) => s,
                Datum::Null => return Ok(Datum::Null),
                other => return Err(function_argument_mismatch(name, &other)),
            };
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            let kind = super::json::container_kind(text)?;
            if kind != super::json::Kind::Object {
                return Err(super::json::object_keys_error(name, kind));
            }
            if jsonb {
                // jsonb keys: sorted, deduplicated (the normalized parse order).
                let super::json::Json::Object(members) = super::json::parse(text, arena)? else {
                    return Err(super::json::object_keys_error(name, kind));
                };
                return Ok(members
                    .get(k - 1)
                    .map(|(key, _)| Datum::Text(key))
                    .unwrap_or(Datum::Null));
            }
            // json keys: original source order, duplicates kept.
            let members = super::json::object_members_source(text, arena)?;
            Ok(members
                .get(k - 1)
                .map(|(key, _)| Datum::Text(key))
                .unwrap_or(Datum::Null))
        }
        // Set-returning `jsonb_array_elements` / `json_array_elements` yield each
        // array element as a json/jsonb row; the `_text` variants yield text.
        "jsonb_array_elements"
        | "json_array_elements"
        | "jsonb_array_elements_text"
        | "json_array_elements_text" => {
            arity(1)?;
            let jsonb = name.starts_with("jsonb");
            let as_text = name.ends_with("_text");
            let text = match eval_full(args[0], arena, params, row, hooks)? {
                Datum::Json { text, .. } => text,
                Datum::Text(s) => s,
                Datum::Null => return Ok(Datum::Null),
                other => return Err(function_argument_mismatch(name, &other)),
            };
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            let kind = super::json::container_kind(text)?;
            if kind != super::json::Kind::Array {
                return Err(super::json::array_elements_error(name, jsonb, kind));
            }
            if jsonb {
                // jsonb elements: normalized (re-rendered) json values.
                let super::json::Json::Array(items) = super::json::parse(text, arena)? else {
                    return Err(super::json::array_elements_error(name, jsonb, kind));
                };
                let Some(element) = items.get(k - 1) else {
                    return Ok(Datum::Null);
                };
                if as_text {
                    return Ok(match *element {
                        super::json::Json::Str(s) => Datum::Text(s),
                        super::json::Json::Null => Datum::Null,
                        _ => Datum::Text(json_to_text(element, arena)?),
                    });
                }
                return Ok(Datum::Json {
                    text: json_to_text(element, arena)?,
                    jsonb,
                });
            }
            // json elements: verbatim source text (interior whitespace kept).
            let items = super::json::array_elements_source(text, as_text, arena)?;
            let Some(element) = items.get(k - 1) else {
                return Ok(Datum::Null);
            };
            if as_text {
                // The text form of a json element: a string's decoded value,
                // anything else its verbatim json (NULL for a json null).
                let parsed = super::json::parse(element, arena)?;
                return Ok(match parsed {
                    super::json::Json::Str(s) => Datum::Text(s),
                    super::json::Json::Null => Datum::Null,
                    _ => Datum::Text(element),
                });
            }
            Ok(Datum::Json {
                text: element,
                jsonb,
            })
        }
        // Set-returning `json_each` / `jsonb_each[_text]` yield, for the current
        // expansion index k, the composite `(key, value)` of the k-th object
        // member as a record (`SELECT * FROM json_each(...)` expands it to two
        // columns; a bare `SELECT json_each(...)` shows the record).
        "json_each" | "jsonb_each" | "json_each_text" | "jsonb_each_text" => {
            arity(1)?;
            let jsonb = name.starts_with("jsonb");
            let value_oid = if name.ends_with("_text") {
                super::types::oid::TEXT
            } else if jsonb {
                super::types::oid::JSONB
            } else {
                super::types::oid::JSON
            };
            let text = match eval_full(args[0], arena, params, row, hooks)? {
                Datum::Json { text, .. } => text,
                Datum::Text(s) => s,
                Datum::Null => return Ok(Datum::Null),
                _ => {
                    return Err(super::json::each_error(
                        name,
                        jsonb,
                        super::json::Kind::Scalar,
                    ));
                }
            };
            let pairs = json_each_pairs(name, text, arena)?;
            let k = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            let Some((key, value)) = pairs.get(k - 1) else {
                return Ok(Datum::Null);
            };
            let fields = arena
                .alloc_slice_copy(&[
                    super::types::RecordField {
                        name: "key",
                        type_oid: super::types::oid::TEXT,
                        type_mod: -1,
                        value: Datum::Text(key),
                    },
                    super::types::RecordField {
                        name: "value",
                        type_oid: value_oid,
                        type_mod: -1,
                        value: *value,
                    },
                ])
                .map_err(|_| arena_full())?;
            Ok(Datum::Record(fields))
        }
        "aclexplode" => {
            arity(1)?;
            let raw = match eval_full(args[0], arena, params, row, hooks)? {
                Datum::Array {
                    element: ArrElem::AclItem,
                    raw,
                } => raw,
                Datum::Null => return Ok(Datum::Null),
                other => return Err(function_argument_mismatch("aclexplode", &other)),
            };
            let index = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            let catalog = hooks.catalog.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "aclitem role catalog access is unavailable"
                )
            })?;
            let Some(value) = crate::sql::acl::explode_at(raw, index - 1, catalog, arena)? else {
                return Ok(Datum::Null);
            };
            let fields = arena
                .alloc_slice_copy(&[
                    super::types::RecordField {
                        name: "grantor",
                        type_oid: super::types::oid::OID,
                        type_mod: -1,
                        value: Datum::Oid(value.grantor),
                    },
                    super::types::RecordField {
                        name: "grantee",
                        type_oid: super::types::oid::OID,
                        type_mod: -1,
                        value: Datum::Oid(value.grantee),
                    },
                    super::types::RecordField {
                        name: "privilege_type",
                        type_oid: super::types::oid::TEXT,
                        type_mod: -1,
                        value: Datum::Text(value.privilege),
                    },
                    super::types::RecordField {
                        name: "is_grantable",
                        type_oid: super::types::oid::BOOL,
                        type_mod: -1,
                        value: Datum::Bool(value.grantable),
                    },
                ])
                .map_err(|_| arena_full())?;
            Ok(Datum::Record(fields))
        }
        "pg_options_to_table" => {
            arity(1)?;
            let raw = match eval_full(args[0], arena, params, row, hooks)? {
                Datum::Array {
                    element: super::types::ArrElem::Text,
                    raw,
                } => raw,
                Datum::Null => return Ok(Datum::Null),
                other => return Err(function_argument_mismatch("pg_options_to_table", &other)),
            };
            let index = hooks.srf_index.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "set-returning function called where not allowed"
                )
            })?;
            let option = match super::array::get(raw, super::types::ArrElem::Text, index - 1) {
                Some(Datum::Text(option)) => option,
                Some(Datum::Null) => {
                    return Err(sql_err!(
                        sqlstate::NULL_VALUE_NOT_ALLOWED,
                        "null array element not allowed in this context"
                    ));
                }
                None => return Ok(Datum::Null),
                Some(other) => {
                    return Err(function_argument_mismatch("pg_options_to_table", &other));
                }
            };
            let (option_name, option_value) = match option.split_once('=') {
                Some((name, value)) => (Datum::Text(name), Datum::Text(value)),
                None => (Datum::Text(option), Datum::Null),
            };
            let fields = arena
                .alloc_slice_copy(&[
                    super::types::RecordField {
                        name: "option_name",
                        type_oid: super::types::oid::TEXT,
                        type_mod: -1,
                        value: option_name,
                    },
                    super::types::RecordField {
                        name: "option_value",
                        type_oid: super::types::oid::TEXT,
                        type_mod: -1,
                        value: option_value,
                    },
                ])
                .map_err(|_| arena_full())?;
            Ok(Datum::Record(fields))
        }
        "satisfies_hash_partition" => {
            if args.len() < 4 || args.len() > 3 + crate::storage::MAX_PARTITION_KEYS {
                return undefined_function(written_name, args, row, hooks);
            }
            let mut fixed = [Datum::Null; 3];
            for (value, argument) in fixed.iter_mut().zip(args) {
                *value = eval_full(argument, arena, params, row, hooks)?;
            }
            if fixed.iter().any(Datum::is_null) {
                return Ok(Datum::Bool(false));
            }
            let parent = match cast_to(fixed[0], ColType::Oid, arena)? {
                Datum::Oid(parent) => parent as i32,
                _ => unreachable!("validated oid conversion"),
            };
            let integer = |value: Datum<'_>| match cast_to(value, ColType::Int4, arena)? {
                Datum::Int4(value) => Ok(value),
                _ => unreachable!("validated int4 conversion"),
            };
            let (modulus, remainder) = (integer(fixed[1])?, integer(fixed[2])?);
            let keys = &args[3..];
            let mut types = [0i32; crate::storage::MAX_PARTITION_KEYS];
            let mut values = [Datum::Null; crate::storage::MAX_PARTITION_KEYS];
            let columns = RuntimeColumnTypes {
                row,
                catalog: hooks.catalog,
            };
            for (index, argument) in keys.iter().enumerate() {
                types[index] = crate::sql::exec::infer_routine_argument_oid(argument, &columns)?;
                values[index] = eval_full(argument, arena, params, row, hooks)?;
            }
            let catalog = hooks.catalog.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "satisfies_hash_partition requires catalog access"
                )
            })?;
            catalog
                .satisfies_hash_partition(
                    parent,
                    modulus,
                    remainder,
                    &types[..keys.len()],
                    &values[..keys.len()],
                )
                .map(Datum::Bool)
        }
        "pg_get_sequence_data" => {
            arity(1)?;
            let Some(oid) = sequence_data_oid(eval_full(args[0], arena, params, row, hooks)?)?
            else {
                return Ok(Datum::Null);
            };
            let (last_value, is_called) = hooks
                .catalog
                .and_then(|catalog| catalog.sequence_state_by_oid(oid))
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::UNDEFINED_OBJECT,
                        "sequence with OID {} does not exist",
                        oid
                    )
                })?;
            if hooks.srf_index != Some(1) {
                return Ok(Datum::Null);
            }
            let fields = arena
                .alloc_slice_copy(&[
                    super::types::RecordField {
                        name: "last_value",
                        type_oid: super::types::oid::INT8,
                        type_mod: -1,
                        value: Datum::Int8(last_value),
                    },
                    super::types::RecordField {
                        name: "is_called",
                        type_oid: super::types::oid::BOOL,
                        type_mod: -1,
                        value: Datum::Bool(is_called),
                    },
                ])
                .map_err(|_| arena_full())?;
            Ok(Datum::Record(fields))
        }
        _ => match builtin {
            Some((oid, _)) => Err(unsupported_builtin_function(oid, hooks)),
            None => undefined_function(written_name, args, row, hooks),
        },
    }
}

/// A listed built-in routine pos3ql cannot run: it exists in `pg_proc`, so
/// it is not missing, but calling it is unsupported.
fn unsupported_builtin_function(oid: i32, hooks: &EvalHooks<'_, '_>) -> SqlError {
    let Some(signature) = super::catalog::builtin_callable_by_oid(oid) else {
        return sql_err!(
            sqlstate::INTERNAL_ERROR,
            "selected builtin function {} has no declaration",
            oid
        );
    };
    // PostgreSQL's built-in trigger functions check how they were called.
    match oid {
        1291 => {
            return sql_err!(
                sqlstate::TRIGGER_PROTOCOL_VIOLATED,
                "suppress_redundant_updates_trigger: must be called as trigger"
            );
        }
        1250 | 1644..=1655 => {
            return sql_err!(
                sqlstate::TRIGGER_PROTOCOL_VIOLATED,
                "function \"{}\" was not called by trigger manager",
                signature.name
            );
        }
        3752 | 3753 => {
            return sql_err!(
                sqlstate::INTERNAL_ERROR,
                "tsvector_update_trigger: not fired by trigger manager"
            );
        }
        _ => {}
    }
    crate::sql::error_position::full_message_error(sqlstate::FEATURE_NOT_SUPPORTED, |message| {
        let _ = write!(message, "function {}(", signature.name);
        for (index, &argument) in signature.arguments.iter().enumerate() {
            if index != 0 {
                let _ = message.write_str(", ");
            }
            let name = hooks
                .catalog
                .and_then(|catalog| catalog.type_name_fixed(argument).ok().flatten())
                .or_else(|| super::exec::builtin_type_name_fixed(argument));
            let _ = match name {
                Some(name) => message.write_str(name.as_str()),
                None => write!(message, "{argument}"),
            };
        }
        let _ = message.write_str(") is not supported");
        Ok(())
    })
}

/// A built-in called by name that implements an operator or cast runs as that
/// operator or cast over its arguments converted to the declared input types:
/// `texteq(a, b)` is `a::text = b::text`, `int4um(x)` is `-x::integer`,
/// `int4(n)` is `n::numeric::integer` and `int4in(s)` is `s::text::integer`.
fn builtin_function_expression<'a>(
    oid: i32,
    args: &[&'a Expr<'a>],
    arena: &'a Arena,
) -> Result<Option<&'a Expr<'a>>, SqlError> {
    let Some(signature) = super::catalog::builtin_callable_by_oid(oid) else {
        return Ok(None);
    };
    if args.len() != signature.arguments.len() || signature.variadic_element.is_some() {
        return Ok(None);
    }
    let converted = |argument: &'a Expr<'a>, oid: i32| -> Result<Option<&'a Expr<'a>>, SqlError> {
        // A polymorphic input (`anyarray`) has no conversion to apply; such a
        // routine runs by its name.
        let Some(declared) = ColType::from_oid(oid).filter(|declared| !declared.is_pseudo()) else {
            return Ok(None);
        };
        arena
            .alloc(Expr::Cast {
                source_position: super::ast::SourcePosition::UNKNOWN,
                operand: argument,
                type_name: declared.name(),
                type_mod: -1,
                binding: super::ast::CastBinding::Builtin,
                context: super::ast::CastContext::Implicit,
            })
            .map(|cast| Some(&*cast))
            .map_err(|_| arena_full())
    };
    let expression =
        if let Some((name, left, right)) = super::catalog::builtin_operator_of_procedure(oid) {
            match (args, left) {
                ([left_argument, right_argument], left) if left != 0 => {
                    let (Some(left), Some(right)) = (
                        converted(left_argument, left)?,
                        converted(right_argument, right)?,
                    ) else {
                        return Ok(None);
                    };
                    let negated = name.starts_with('!');
                    match name.trim_start_matches('!') {
                        "~~" | "~~*" => Expr::Like {
                            source_position: super::ast::SourcePosition::UNKNOWN,
                            operand: left,
                            pattern: right,
                            negated,
                            case_insensitive: name.ends_with('*'),
                            escape: None,
                        },
                        "~" | "~*" => Expr::Match {
                            source_position: super::ast::SourcePosition::UNKNOWN,
                            operand: left,
                            pattern: right,
                            negated,
                            case_insensitive: name.ends_with('*'),
                        },
                        _ => {
                            let Some(operator) = BinaryOp::from_operator_name(name) else {
                                return Ok(None);
                            };
                            Expr::Binary {
                                source_position: super::ast::SourcePosition::UNKNOWN,
                                operator,
                                left,
                                right,
                            }
                        }
                    }
                }
                ([operand], 0) => {
                    let Some(operand) = converted(operand, right)? else {
                        return Ok(None);
                    };
                    let operator = match name {
                        "+" => return Ok(Some(operand)),
                        "-" => UnaryOp::Neg,
                        "~" => UnaryOp::BitNot,
                        "|/" => UnaryOp::SquareRoot,
                        "||/" => UnaryOp::CubeRoot,
                        "@" => UnaryOp::AbsoluteValue,
                        "!!" => UnaryOp::TextSearchNot,
                        _ => return Ok(None),
                    };
                    Expr::Unary {
                        source_position: super::ast::SourcePosition::UNKNOWN,
                        operator,
                        operand,
                    }
                }
                _ => return Ok(None),
            }
        } else if super::catalog::builtin_procedure_is_cast(oid)
            && let [argument] = args
        {
            let (Some(operand), Some(target)) = (
                converted(argument, signature.arguments[0])?,
                ColType::from_oid(signature.result_oid),
            ) else {
                return Ok(None);
            };
            Expr::Cast {
                source_position: super::ast::SourcePosition::UNKNOWN,
                operand,
                type_name: target.name(),
                type_mod: -1,
                binding: super::ast::CastBinding::Builtin,
                context: super::ast::CastContext::Explicit,
            }
        } else if let Some(target) = super::catalog::builtin_input_function_type(oid)
            && let [argument] = args
        {
            let (Some(operand), Some(target)) = (
                converted(argument, super::types::oid::TEXT)?,
                ColType::from_oid(target),
            ) else {
                return Ok(None);
            };
            Expr::Cast {
                source_position: super::ast::SourcePosition::UNKNOWN,
                operand,
                type_name: target.name(),
                type_mod: -1,
                binding: super::ast::CastBinding::Builtin,
                context: super::ast::CastContext::Explicit,
            }
        } else {
            return Ok(None);
        };
    arena
        .alloc(expression)
        .map(|expression| Some(&*expression))
        .map_err(|_| arena_full())
}

/// Best-effort common CASE result type. ELSE participates first, and unknown
/// literals adopt the typed branches rather than their text datum carrier.
fn case_result_type<'a>(
    whens: &[(&Expr<'a>, &Expr<'a>)],
    otherwise: &Option<&Expr<'a>>,
    row: &impl ColumnLookup<'a>,
) -> Option<ColType> {
    let mut acc: Option<ColType> = None;
    let mut mixed = false;
    let mut unresolved = false;
    let mut consider = |e: &Expr<'a>| {
        if matches!(e, Expr::Str(_) | Expr::Null) {
            return;
        }
        if let Some(t) = static_type(e, row) {
            acc = Some(match acc {
                None => t,
                Some(prev) => match unify_types(prev, t) {
                    Some(u) => u,
                    None => {
                        mixed = true;
                        prev
                    }
                },
            });
        } else {
            unresolved = true;
        }
    };
    if let Some(e) = otherwise {
        consider(e);
    }
    for (_, result) in whens {
        consider(result);
    }
    if mixed || unresolved {
        None
    } else {
        acc.or(Some(ColType::Text))
    }
}

/// Common builtin type for best-effort expression metadata.
fn unify_types(a: ColType, b: ColType) -> Option<ColType> {
    super::types::common_builtin_type(a, b).ok()
}

/// Best-effort static type of an expression for CASE unification.
pub(crate) fn static_type_pub<'a>(e: &Expr<'a>, row: &impl ColumnLookup<'a>) -> Option<ColType> {
    static_type(e, row)
}

fn static_type<'a>(e: &Expr<'a>, row: &impl ColumnLookup<'a>) -> Option<ColType> {
    if let Expr::Call {
        kind: super::ast::CallKind::SqlSyntax,
        name,
        args,
        ..
    } = e
        && let Some((Some("pg_catalog"), operator)) = super::ast::catalog_operator_call(name)
        && let [left, right] = *args
    {
        return super::query::builtin_operator_result(
            operator,
            &[
                static_type(left, row)?.oid(),
                static_type(right, row)?.oid(),
            ],
        );
    }
    match e {
        Expr::Null => None,
        Expr::Param(index) => {
            super::exec::bound_parameter_type_oid(*index).and_then(ColType::from_oid)
        }
        Expr::RoutineParam { .. } => {
            super::exec::infer_type_res(e, &RuntimeColumnTypes { row, catalog: None })
                .ok()
                .and_then(|(oid, _)| ColType::from_oid(oid))
        }
        Expr::Bool(_) => Some(ColType::Bool),
        Expr::Int(v) => Some(if i32::try_from(*v).is_ok() {
            ColType::Int4
        } else {
            ColType::Int8
        }),
        Expr::Float(_) => Some(ColType::Float8),
        Expr::NumericLit(_) => Some(ColType::Numeric),
        Expr::Str(_) => Some(ColType::Text),
        Expr::BitLit(_) => Some(ColType::Bit { varying: false }),
        Expr::Column { qualifier, name } => row.col_type(*qualifier, name),
        Expr::SchemaColumn {
            schema,
            table,
            name,
        } => {
            let qualifier = crate::stack_format!(130, "{}.{}", schema, table);
            row.col_type(Some(qualifier.as_str()), name)
        }
        Expr::BoundDefault { type_oid, .. } | Expr::BoundLiteral { type_oid, .. } => {
            ColType::from_oid(*type_oid)
        }
        Expr::Cast { type_name, .. } => ColType::from_sql_name(type_name),
        Expr::Collate { operand, .. } => static_type(operand, row),
        Expr::Array(items) => {
            let mut element = None;
            for item in *items {
                if matches!(item, Expr::Str(_) | Expr::Null) {
                    continue;
                }
                let ctype = static_type(item, row)?;
                let next = match ctype {
                    ColType::Array(element) => element,
                    scalar => super::types::ArrElem::from_coltype(scalar)?,
                };
                element = Some(match element {
                    Some(prior) => unify_arr_elem(prior, next).ok()?,
                    None => next,
                });
            }
            Some(ColType::Array(
                element.unwrap_or(super::types::ArrElem::Text),
            ))
        }
        Expr::Slice { base, .. } => static_type(base, row),
        Expr::Unary {
            operator: UnaryOp::Neg,
            operand,
            ..
        } => static_type(operand, row),
        Expr::Unary {
            operator: UnaryOp::BitNot,
            operand,
            ..
        } => static_type(operand, row).map(|ctype| {
            if matches!(ctype, ColType::Inet | ColType::Cidr) {
                ColType::Inet
            } else {
                ctype
            }
        }),
        Expr::Unary {
            operator: UnaryOp::Not,
            ..
        }
        | Expr::IsNull { .. }
        | Expr::InList { .. }
        | Expr::Like { .. }
        | Expr::Match { .. } => Some(ColType::Bool),
        Expr::Binary {
            operator,
            left,
            right,
            ..
        } => super::exec::builtin_binary_type(
            operator,
            static_type(left, row)?.oid(),
            static_type(right, row)?.oid(),
        )
        .ok()
        .and_then(|(oid, _)| ColType::from_oid(oid)),
        Expr::Case {
            whens, otherwise, ..
        } => case_result_type(whens, otherwise, row),
        // Overloaded binary-string functions must retain their input family
        // when nested.  The evaluator's function router uses this same static
        // identity before evaluating arguments, so a bytea-producing call
        // cannot fall through to the text overload merely because it is not a
        // column or cast.
        Expr::Call { name, args, .. } => match *name {
            name if funcs::hashing::signature(name).is_some() => Some(
                if funcs::hashing::signature(name).expect("recognized hash").1 {
                    ColType::Int8
                } else {
                    ColType::Int4
                },
            ),
            "sha224" | "sha256" | "sha384" | "sha512" | "decode" | "set_byte" | "convert_to"
            | "convert" | "byteacat" | "byteasend" | "float8send" | "bytea_larger"
            | "bytea_smaller" | "byteain" | "bit_send" | "varbit_send" | "bytea" | "inet_send"
            | "cidr_send" | "macaddr_send" | "macaddr8_send" => Some(ColType::Bytea),
            "set_bit" => match args.first().and_then(|argument| static_type(argument, row)) {
                Some(ColType::Bit { .. }) => Some(ColType::Bit { varying: false }),
                _ => Some(ColType::Bytea),
            },
            "overlay" | "substr" | "substring" => {
                match args.first().and_then(|argument| static_type(argument, row)) {
                    Some(ColType::Bytea) => Some(ColType::Bytea),
                    Some(ColType::Bit { .. }) => Some(ColType::Bit { varying: false }),
                    Some(_) => Some(ColType::Text),
                    None => None,
                }
            }
            "reverse" | "btrim" | "ltrim" | "rtrim" => {
                match args.first().and_then(|argument| static_type(argument, row)) {
                    Some(ColType::Bytea) => Some(ColType::Bytea),
                    Some(_) => Some(ColType::Text),
                    None => None,
                }
            }
            "encode" | "convert_from" | "md5" | "byteaout" | "bit_out" | "varbit_out"
            | "inet_out" | "cidr_out" | "macaddr_out" | "macaddr8_out" | "host" | "abbrev"
            | "text" => Some(ColType::Text),
            "get_byte" | "get_bit" | "position" | "byteacmp" | "bitcmp" | "varbitcmp"
            | "network_cmp" | "macaddr_cmp" | "macaddr8_cmp" | "family" | "masklen" => {
                Some(ColType::Int4)
            }
            "bit_count"
            | "crc32"
            | "crc32c"
            | "hashbyteaextended"
            | "hashinetextended"
            | "hashmacaddrextended"
            | "hashmacaddr8extended"
            | "inetmi" => Some(ColType::Int8),
            "hashbytea" | "hashinet" | "hashmacaddr" | "hashmacaddr8" => Some(ColType::Int4),
            "byteaeq" | "byteane" | "bytealt" | "byteale" | "byteagt" | "byteage" | "bytealike"
            | "byteanlike" | "biteq" | "bitne" | "bitlt" | "bitle" | "bitgt" | "bitge"
            | "varbiteq" | "varbitne" | "varbitlt" | "varbitle" | "varbitgt" | "varbitge"
            | "network_eq" | "network_ne" | "network_lt" | "network_le" | "network_gt"
            | "network_ge" | "network_sub" | "network_subeq" | "network_sup" | "network_supeq"
            | "network_overlap" | "inet_same_family" | "macaddr_eq" | "macaddr_ne"
            | "macaddr_lt" | "macaddr_le" | "macaddr_gt" | "macaddr_ge" | "macaddr8_eq"
            | "macaddr8_ne" | "macaddr8_lt" | "macaddr8_le" | "macaddr8_gt" | "macaddr8_ge" => {
                Some(ColType::Bool)
            }
            "bitand" | "bitor" | "bitxor" | "bitnot" | "bitshiftleft" | "bitshiftright"
            | "bit_in" => Some(ColType::Bit { varying: false }),
            "bitcat" | "varbit_in" => Some(ColType::Bit { varying: true }),
            "int2" => Some(ColType::Int2),
            "int4" => Some(ColType::Int4),
            "int8" => Some(ColType::Int8),
            "float8" => Some(ColType::Float8),
            "set_masklen" => match args.first().and_then(|argument| static_type(argument, row)) {
                Some(ColType::Cidr) => Some(ColType::Cidr),
                Some(_) => Some(ColType::Inet),
                None => None,
            },
            "inet_in" | "broadcast" | "netmask" | "hostmask" | "network_larger"
            | "network_smaller" | "inetnot" | "inetand" | "inetor" | "inetpl" | "int8pl_inet"
            | "inetmi_int8" => Some(ColType::Inet),
            "cidr_in" | "cidr" | "network" | "inet_merge" => Some(ColType::Cidr),
            "macaddr_in" | "macaddr" | "macaddr_not" | "macaddr_and" | "macaddr_or" => {
                Some(ColType::Macaddr)
            }
            "macaddr8_in" | "macaddr8" | "macaddr8_set7bit" | "macaddr8_not" | "macaddr8_and"
            | "macaddr8_or" => Some(ColType::Macaddr8),
            _ => None,
        },
        Expr::Subscript { base, .. } => match static_type(base, row) {
            Some(ColType::Array(element)) => Some(element.to_coltype()),
            Some(ColType::Int2Vector) => Some(ColType::Int2),
            Some(ColType::OidVector) => Some(ColType::Oid),
            Some(ColType::Jsonb) => Some(ColType::Jsonb),
            Some(ctype) if matches!(base, Expr::Subscript { .. }) => Some(ctype),
            _ => None,
        },
        _ => None,
    }
}

/// A string literal, NULL constant, or parameter is PostgreSQL's "unknown" type, which
/// coerces to whatever it is compared/combined with. A real typed value
/// (column, function result, cast) does not.
fn is_unknown_literal(expression: &Expr) -> bool {
    matches!(expression, Expr::Str(_) | Expr::Null | Expr::Param(_))
}

/// An `IN` list's untyped literal `item` takes the typed operand's built-in
/// type, as PostgreSQL's common type for the list resolves it; its input
/// function runs on the literal.
fn unknown_member<'a>(
    operand: &Expr<'a>,
    value: Datum<'a>,
    item: &Expr<'a>,
    member: Datum<'a>,
    arena: &'a Arena,
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let (Expr::Str(literal), Datum::Text(_)) = (item, member) else {
        return Ok(member);
    };
    if is_unknown_literal(operand)
        || matches!(
            value,
            Datum::Text(_)
                | Datum::Bpchar(_)
                | Datum::Enum { .. }
                | Datum::Record(_)
                | Datum::Composite { .. }
        )
    {
        return Ok(member);
    }
    let oid = expression_type_identity(operand, row, hooks)?.routine_argument_oid();
    match ColType::from_oid(oid) {
        Some(target)
            if crate::sql::type_inputs::builtin_input_type(target)
                && !matches!(target, ColType::Text | ColType::Bpchar | ColType::Varchar) =>
        {
            with_input_subject(literal, || cast_to(member, target, arena))
        }
        _ => Ok(member),
    }
}

#[allow(clippy::too_many_arguments)]
/// Bitwise combine of two `bit_and`/`bit_or`/`bit_xor` aggregate inputs, over
/// integers or bit strings, reusing the operator machinery (bit strings of
/// differing lengths error, as in PostgreSQL).
pub fn bit_aggregate<'a>(
    operator: BinaryOp,
    a: Datum<'a>,
    b: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    binary(operator, a, b, false, false, arena)
}

pub(crate) fn exclusion_operator<'a>(
    operator: BinaryOp,
    left: Datum<'a>,
    right: Datum<'a>,
    arena: &'a Arena,
) -> Result<bool, SqlError> {
    Ok(matches!(
        binary(operator, left, right, false, false, arena)?,
        Datum::Bool(true)
    ))
}

/// The result kind of a temporal `generate_series` / `date_bin`: a plain
/// timestamp, or a timestamptz (which a `date` argument resolves to, matching
/// PostgreSQL's preference for the timestamptz overload).
#[derive(Clone, Copy)]
pub enum SeriesKind {
    Timestamp,
    Timestamptz,
}

/// PostgreSQL resolves `generate_series` from its first argument's concrete
/// overload family. Keep the type decision in one place so select-list,
/// FROM, Describe, and Result encoding cannot disagree about a temporal
/// series' wire type.
pub(crate) fn generate_series_result_type(
    start: Option<ColType>,
    has_numeric: bool,
    has_int8: bool,
) -> ColType {
    if has_numeric {
        return ColType::Numeric;
    }
    if has_int8 {
        return ColType::Int8;
    }
    match start {
        Some(ColType::Timestamp) => ColType::Timestamp,
        Some(ColType::Timestamptz | ColType::Date) => ColType::Timestamptz,
        Some(ColType::Numeric) => ColType::Numeric,
        _ => ColType::Int4,
    }
}

/// Counts a numeric `generate_series` without allowing an unsupported value
/// family to enter the executor. The bounded arena is the ordinary result
/// limit; this counter additionally prevents an unbounded loop before a row
/// can be materialized.
pub(crate) fn numeric_series_count(
    start: Numeric<'_>,
    stop: Numeric<'_>,
    step: Numeric<'_>,
    arena: &Arena,
) -> Result<usize, SqlError> {
    use core::cmp::Ordering;
    for (value, label) in [
        (start, "start value"),
        (stop, "stop value"),
        (step, "step size"),
    ] {
        if value.is_infinite() {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "{} cannot be infinity",
                label
            ));
        }
    }
    if step.is_zero() || step.is_nan() {
        return Err(sql_err!(
            sqlstate::INVALID_PARAMETER_VALUE,
            "step size cannot equal zero"
        ));
    }
    let positive = crate::sql::numeric::compare(&step, &Numeric::ZERO) == Ordering::Greater;
    let mut value = start;
    let mut count = 0usize;
    while if positive {
        crate::sql::numeric::compare(&value, &stop) != Ordering::Greater
    } else {
        crate::sql::numeric::compare(&value, &stop) != Ordering::Less
    } {
        count += 1;
        if count > 100_000_000 {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "generate_series produces too many rows"
            ));
        }
        value = crate::sql::numeric::add(&value, &step, arena)?;
    }
    Ok(count)
}

/// The one-based numeric series value, or None after its stop bound. This is
/// shared by SELECT-list SRF expansion and FROM materialization so their row
/// count and values cannot drift.
pub(crate) fn numeric_series_at<'a>(
    start: Numeric<'a>,
    stop: Numeric<'a>,
    step: Numeric<'a>,
    index: usize,
    arena: &'a Arena,
) -> Result<Option<Numeric<'a>>, SqlError> {
    use core::cmp::Ordering;
    if index == 0 {
        return Ok(None);
    }
    for (value, label) in [
        (start, "start value"),
        (stop, "stop value"),
        (step, "step size"),
    ] {
        if value.is_infinite() {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "{} cannot be infinity",
                label
            ));
        }
    }
    if step.is_zero() || step.is_nan() {
        return Err(sql_err!(
            sqlstate::INVALID_PARAMETER_VALUE,
            "step size cannot equal zero"
        ));
    }
    let value = if index == 1 {
        start
    } else {
        let offset = Numeric::from_i64((index - 1) as i64, arena)?;
        let increment = crate::sql::numeric::mul(&step, &offset, arena)?;
        crate::sql::numeric::add(&start, &increment, arena)?
    };
    let positive = crate::sql::numeric::compare(&step, &Numeric::ZERO) == Ordering::Greater;
    if (positive && crate::sql::numeric::compare(&value, &stop) == Ordering::Greater)
        || (!positive && crate::sql::numeric::compare(&value, &stop) == Ordering::Less)
    {
        Ok(None)
    } else {
        Ok(Some(value))
    }
}

impl SeriesKind {
    pub fn datum<'a>(self, micros: i64) -> Datum<'a> {
        match self {
            SeriesKind::Timestamp => Datum::Timestamp(micros),
            SeriesKind::Timestamptz => Datum::Timestamptz(micros),
        }
    }

    pub fn coltype(self) -> ColType {
        match self {
            SeriesKind::Timestamp => ColType::Timestamp,
            SeriesKind::Timestamptz => ColType::Timestamptz,
        }
    }
}

/// Whether a `generate_series` interval step advances toward larger timestamps.
/// Uses PostgreSQL's canonical interval ordering (30-day months, 24-hour days).
pub(crate) fn interval_is_positive(step: super::types::Interval) -> bool {
    let canonical = step.months as i128 * 2_592_000_000_000
        + step.days as i128 * 86_400_000_000
        + step.micros as i128;
    canonical > 0
}

/// The number of values a temporal `generate_series(base, stop, step)` yields,
/// iterating by calendar addition. A zero step errors; a runaway series is a
/// loud error rather than an unbounded loop.
pub fn timestamp_series_count(
    base: i64,
    stop: i64,
    step: super::types::Interval,
) -> Result<usize, SqlError> {
    if step.months == 0 && step.days == 0 && step.micros == 0 {
        return Err(sql_err!(
            sqlstate::INVALID_PARAMETER_VALUE,
            "step size cannot equal zero"
        ));
    }
    let positive = interval_is_positive(step);
    let mut v = base;
    let mut n = 0usize;
    while if positive { v <= stop } else { v >= stop } {
        n += 1;
        // A generous backstop against a pathologically large series; real limits
        // come from the row arena when the values are materialized.
        if n > 100_000_000 {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "generate_series produces too many rows"
            ));
        }
        v = super::datetime::add_interval(v, step);
    }
    Ok(n)
}

/// The base micros and result kind of a temporal `generate_series` start value,
/// or None when it is not a date/timestamp. A `date` becomes UTC-midnight
/// timestamptz.
pub fn timestamp_series_start(d: &Datum) -> Result<Option<(i64, SeriesKind)>, SqlError> {
    Ok(match d {
        Datum::Timestamp(v) => Some((*v, SeriesKind::Timestamp)),
        Datum::Timestamptz(v) => Some((*v, SeriesKind::Timestamptz)),
        Datum::Date(days) => Some((cast::date_to_timestamp(*days)?, SeriesKind::Timestamptz)),
        _ => None,
    })
}

/// `json -> key/index` and `json ->> key/index`. A missing member yields NULL;
/// `->>` unwraps a JSON string to plain text.
fn json_get<'a>(
    l: Datum<'a>,
    r: Datum<'a>,
    as_text: bool,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let (text, jsonb) = match l {
        Datum::Json { text, jsonb } => (text, jsonb),
        Datum::Null => return Ok(Datum::Null),
        other => return Err(operand_type_mismatch(&other)),
    };
    if r.is_null() {
        return Ok(Datum::Null);
    }
    if !jsonb {
        // A json value's member is its source text.
        let step = match r {
            Datum::Text(key) => super::json::SourceStep::Key(key),
            Datum::Int2(i) => super::json::SourceStep::Index(i64::from(i)),
            Datum::Int4(i) => super::json::SourceStep::Index(i64::from(i)),
            Datum::Int8(i) => super::json::SourceStep::Index(i),
            other => return Err(operand_type_mismatch(&other)),
        };
        let Some(member) = super::json::source_member(text, step, arena)? else {
            return Ok(Datum::Null);
        };
        if as_text {
            return Ok(super::json::source_text(member, arena)?.map_or(Datum::Null, Datum::Text));
        }
        return Ok(Datum::Json {
            text: member,
            jsonb,
        });
    }
    let tree = super::json::parse(text, arena)?;
    let child = match r {
        Datum::Text(k) => tree.get_field(k),
        Datum::Int2(i) => tree.get_index(i as i64),
        Datum::Int4(i) => tree.get_index(i as i64),
        Datum::Int8(i) => tree.get_index(i),
        other => return Err(operand_type_mismatch(&other)),
    };
    let Some(child) = child else {
        return Ok(Datum::Null);
    };
    if as_text {
        // ->> renders a JSON string as its unescaped text; other values as
        // their canonical JSON.
        if let super::json::Json::Str(s) = child {
            return Ok(Datum::Text(s));
        }
        return Ok(Datum::Text(
            arena
                .alloc_str_display(super::json::JsonWrite(&child))
                .map_err(|_| arena_full())?,
        ));
    }
    Ok(Datum::Json {
        text: arena
            .alloc_str_display(super::json::JsonWrite(&child))
            .map_err(|_| arena_full())?,
        jsonb,
    })
}

/// Renders a `Json` value to canonical jsonb text in the arena.
/// Renders a parsed JSON node back to its canonical text, for callers outside
/// this module (set-returning-function materialization in the query layer).
pub fn json_to_text_pub<'a>(
    v: &super::json::Json<'a>,
    arena: &'a Arena,
) -> Result<&'a str, SqlError> {
    json_to_text(v, arena)
}

/// Decodes every element of an array blob into `items` starting at `start`,
/// coercing each to `to` (PostgreSQL promotes the element type when array
/// functions mix numeric widths). Returns the new count; errors on overflow.
fn load_array<'a>(
    raw: &'a [u8],
    from: super::types::ArrElem,
    to: super::types::ArrElem,
    items: &mut [Datum<'a>],
    start: usize,
    arena: &'a Arena,
) -> Result<usize, SqlError> {
    let mut n = start;
    let to_coltype = to.to_coltype();
    for el in super::array::elements(raw, from) {
        if n == items.len() {
            return Err(sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "array value too large"
            ));
        }
        items[n] = if el.is_null() || from == to {
            el
        } else {
            cast_to(el, to_coltype, arena)?
        };
        n += 1;
    }
    Ok(n)
}

fn json_to_text<'a>(v: &super::json::Json<'a>, arena: &'a Arena) -> Result<&'a str, SqlError> {
    // Render straight into the arena at exact length — a jsonb value can be
    // larger than any fixed scratch buffer, and truncating it would corrupt it.
    arena
        .alloc_str_display(super::json::JsonWrite(v))
        .map_err(|_| arena_full())
}

/// [`json_to_text`] in the compact form a `json`-typed result carries.
pub(crate) fn json_to_text_compact<'a>(
    v: &super::json::Json<'a>,
    arena: &'a Arena,
) -> Result<&'a str, SqlError> {
    arena
        .alloc_str_display(super::json::JsonWriteCompact(v))
        .map_err(|_| arena_full())
}

/// Expands a `(record).*` base to its fields for a projection. The runtime
/// field count matches the static shape (`exec::record_shape`) for every
/// supported record source, so describe and data-row column counts agree.
/// A null or non-composite value is rejected loudly (a `(t).*` over an
/// outer-join null row is the one shape whose width is not carried at runtime).
pub fn record_star_expand<'a>(
    base: &Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<&'a [super::types::RecordField<'a>], SqlError> {
    if let Expr::WholeRow(table) = base {
        let fields = row.whole_row_expansion_fields(table, arena)?;
        return Ok(fields);
    }
    if let Expr::Column {
        qualifier: None,
        name,
    } = base
        && row
            .lookup(None, name)
            .is_err_and(|error| error.sqlstate == sqlstate::UNDEFINED_COLUMN)
    {
        let fields = row.whole_row_expansion_fields(name, arena)?;
        return Ok(fields);
    }
    match eval_full(base, arena, params, row, hooks)? {
        Datum::Record(fields) | Datum::Composite { fields, .. } => Ok(fields),
        Datum::CompositeText {
            slot,
            physical_fields,
            text,
        } => {
            let catalog = hooks.catalog.ok_or_else(|| {
                sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "named composite catalog access is unavailable"
                )
            })?;
            let Datum::Composite { fields, .. } =
                catalog.materialize_composite(slot, physical_fields, text, arena)?
            else {
                unreachable!("catalog materializes named composites")
            };
            Ok(fields)
        }
        Datum::Null => {
            let ExpressionTypeIdentity::Known(type_oid) =
                expression_type_identity(base, row, hooks)?
            else {
                return Err(sql_err!(
                    sqlstate::DATATYPE_MISMATCH,
                    "record expansion of an untyped null value"
                ));
            };
            hooks
                .catalog
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "named composite catalog access is unavailable"
                    )
                })?
                .null_composite_fields(type_oid, arena)?
                .ok_or_else(|| {
                    sql_err!(
                        sqlstate::DATATYPE_MISMATCH,
                        "record expansion of a non-composite null value"
                    )
                })
        }
        other => Err(sql_err!(
            sqlstate::WRONG_OBJECT_TYPE,
            "type {} is not composite",
            type_name_of(&other)
        )),
    }
}

pub(crate) fn materialize_enum_values<'a>(
    value: Datum<'a>,
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let Some(catalog) = catalog else {
        return Ok(value);
    };
    match value {
        Datum::Enum { .. } => catalog.materialize_enum(value, arena),
        Datum::Array { element, raw } if matches!(element.to_coltype(), ColType::Enum(_)) => {
            let mut changed = false;
            for value in super::array::elements(raw, element) {
                changed |= catalog.materialize_enum(value, arena)? != value;
            }
            if !changed {
                return Ok(value);
            }
            let shape = super::array::shape(raw).expect("array datum invariant");
            let items = super::array::alloc_items(arena, shape.element_count())?;
            for (output, value) in items.iter_mut().zip(super::array::elements(raw, element)) {
                *output = if value.is_null() {
                    value
                } else {
                    catalog.materialize_enum(value, arena)?
                };
            }
            Ok(Datum::Array {
                element,
                raw: super::array::build_shaped(items, shape, arena)?,
            })
        }
        value => Ok(value),
    }
}

/// Storage rows carry named composites as canonical text. Evaluation exposes
/// the catalog-defined structural value before operators, grouping, joins, or
/// set operations can observe it, so a text representation never becomes a
/// second comparison semantics.
fn materialize_named_composite<'a>(
    value: Datum<'a>,
    hooks: &EvalHooks<'_, 'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let Datum::CompositeText {
        slot,
        physical_fields,
        text,
    } = value
    else {
        return Ok(value);
    };
    let catalog = hooks.catalog.ok_or_else(|| {
        sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "named composite catalog access is unavailable"
        )
    })?;
    catalog.materialize_composite(slot, physical_fields, text, arena)
}

/// Converts durable composite payloads to their current catalog layout before
/// a text output function can observe them. Arrays retain dimensions, lower
/// bounds, and domain element identity while every historical element gains
/// newly-added NULL attributes.
pub(crate) fn materialize_composite_text_output<'a>(
    value: Datum<'a>,
    catalog: &dyn CatalogAccess,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    match value {
        Datum::CompositeText {
            slot,
            physical_fields,
            text,
        } => materialize_composite_text_output(
            catalog.materialize_composite(slot, physical_fields, text, arena)?,
            catalog,
            arena,
        ),
        Datum::Composite { slot, fields } => {
            let output = arena.alloc_slice_copy(fields).map_err(|_| arena_full())?;
            for field in output.iter_mut() {
                field.value = materialize_composite_text_output(field.value, catalog, arena)?;
            }
            Ok(Datum::Composite {
                slot,
                fields: output,
            })
        }
        Datum::Record(fields) => {
            let output = arena.alloc_slice_copy(fields).map_err(|_| arena_full())?;
            for field in output.iter_mut() {
                field.value = materialize_composite_text_output(field.value, catalog, arena)?;
            }
            Ok(Datum::Record(output))
        }
        Datum::Enum { .. } => catalog.materialize_enum(value, arena),
        Datum::Array { element, .. } if matches!(element.to_coltype(), ColType::Enum(_)) => {
            materialize_enum_values(value, Some(catalog), arena)
        }
        Datum::Array { element, raw } if matches!(element.to_coltype(), ColType::Composite(_)) => {
            let shape = super::array::shape(raw).expect("array datum invariant");
            let items = super::array::alloc_items(arena, shape.element_count())?;
            for (item, value) in items.iter_mut().zip(super::array::elements(raw, element)) {
                *item = match value {
                    Datum::CompositeText {
                        slot,
                        physical_fields,
                        text,
                    } => materialize_composite_text_output(
                        catalog.materialize_composite(slot, physical_fields, text, arena)?,
                        catalog,
                        arena,
                    )?,
                    value => materialize_composite_text_output(value, catalog, arena)?,
                };
            }
            Ok(Datum::Text(super::array::format_shaped(
                items, shape, arena,
            )?))
        }
        value => Ok(value),
    }
}

/// The `(key, value)` members the `json_each` / `jsonb_each` family call
/// `name` yields for the object `text`. The `jsonb` variants yield normalized
/// (sorted, deduplicated, re-rendered) members, the `json` variants
/// source-order verbatim members; the `_text` variants make each value a
/// decoded string, else the value's json text. Errors match PostgreSQL's.
pub fn json_each_pairs<'a>(
    name: &str,
    text: &'a str,
    arena: &'a Arena,
) -> Result<&'a [(&'a str, Datum<'a>)], SqlError> {
    let jsonb = name
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("jsonb"));
    let as_text = name
        .get(name.len().saturating_sub(5)..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case("_text"));
    let kind = super::json::container_kind(text)?;
    if kind != super::json::Kind::Object {
        return Err(super::json::each_error(name, jsonb, kind));
    }
    if jsonb {
        let super::json::Json::Object(members) = super::json::parse(text, arena)? else {
            return Err(sql_err!(
                sqlstate::INVALID_PARAMETER_VALUE,
                "cannot deconstruct an array as an object"
            ));
        };
        let out = arena
            .alloc_slice_with(members.len(), |_| ("", Datum::Null))
            .map_err(|_| arena_full())?;
        for (slot, (key, value)) in out.iter_mut().zip(members.iter()) {
            let datum = if as_text {
                match *value {
                    super::json::Json::Str(s) => Datum::Text(s),
                    super::json::Json::Null => Datum::Null,
                    _ => Datum::Text(json_to_text(value, arena)?),
                }
            } else {
                Datum::Json {
                    text: json_to_text(value, arena)?,
                    jsonb: true,
                }
            };
            *slot = (*key, datum);
        }
        return Ok(&*out);
    }
    // json: source order, duplicates kept, values verbatim.
    let members = super::json::object_members_source(text, arena)?;
    let out = arena
        .alloc_slice_with(members.len(), |_| ("", Datum::Null))
        .map_err(|_| arena_full())?;
    for (slot, (key, value)) in out.iter_mut().zip(members.iter()) {
        let datum = if as_text {
            match super::json::parse(value, arena)? {
                super::json::Json::Str(s) => Datum::Text(s),
                super::json::Json::Null => Datum::Null,
                _ => Datum::Text(value),
            }
        } else {
            Datum::Json {
                text: value,
                jsonb: false,
            }
        };
        *slot = (*key, datum);
    }
    Ok(&*out)
}

/// `jsonb || jsonb`: merge two objects (right key wins), concatenate two
/// arrays, else concatenate as arrays wrapping any non-array operand.
/// PostgreSQL's jsonb-only operators (`||`, `-`, `#-`, `?`, `?|`, `?&`)
/// reject a plain `json` operand at resolution (SQLSTATE 42883); an unknown
/// text literal still coerces to jsonb.
fn jsonb_operator_left(op: &str, l: &Datum) -> Result<(), SqlError> {
    if matches!(l, Datum::Json { jsonb: false, .. }) {
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: json {}",
            op
        ));
    }
    Ok(())
}

fn jsonb_concat<'a>(l: Datum<'a>, r: Datum<'a>, arena: &'a Arena) -> Result<Datum<'a>, SqlError> {
    use super::json::Json;
    jsonb_operator_left("||", &l)?;
    jsonb_operator_left("||", &r)?;
    let text_of = |d: Datum<'a>| -> Result<Option<&'a str>, SqlError> {
        match d {
            Datum::Json { text, .. } => Ok(Some(text)),
            // An unknown text literal (`'{"b":2}'`) coerces to jsonb.
            Datum::Text(s) => Ok(Some(s)),
            Datum::Null => Ok(None),
            other => Err(operand_type_mismatch(&other)),
        }
    };
    let (Some(lt), Some(rt)) = (text_of(l)?, text_of(r)?) else {
        return Ok(Datum::Null);
    };
    let lj = super::json::parse(lt, arena)?;
    let rj = super::json::parse(rt, arena)?;
    let merged = match (&lj, &rj) {
        (Json::Object(a), Json::Object(b)) => {
            // Concatenate then re-sort/dedup (last wins) by re-serializing an
            // object literal through the parser.
            let mut buffer = crate::util::StackStr::<32768>::new();
            let _ = core::fmt::Write::write_str(&mut buffer, "{");
            let mut first = true;
            for (k, v) in a.iter().chain(b.iter()) {
                if !first {
                    let _ = core::fmt::Write::write_str(&mut buffer, ",");
                }
                first = false;
                let _ = super::json::write_json_raw_string(k, &mut buffer);
                let _ = core::fmt::Write::write_str(&mut buffer, ":");
                let _ = core::fmt::Write::write_fmt(
                    &mut buffer,
                    format_args!("{}", super::json::JsonWrite(v)),
                );
            }
            let _ = core::fmt::Write::write_str(&mut buffer, "}");
            let owned = arena.alloc_str(buffer.as_str()).map_err(|_| arena_full())?;
            return Ok(Datum::Json {
                text: json_to_text(&super::json::parse(owned, arena)?, arena)?,
                jsonb: true,
            });
        }
        (Json::Array(a), Json::Array(b)) => {
            let items = arena
                .alloc_slice_with(a.len() + b.len(), |_| Json::Null)
                .map_err(|_| arena_full())?;
            items[..a.len()].copy_from_slice(a);
            items[a.len()..].copy_from_slice(b);
            Json::Array(items)
        }
        // Non-array || anything (or vice-versa): each non-array becomes a
        // one-element array, then concatenate.
        _ => {
            let as_items = |j: &Json<'a>| -> &'a [Json<'a>] {
                match j {
                    Json::Array(items) => items,
                    _ => core::slice::from_ref(arena.alloc(*j).expect("arena")),
                }
            };
            let (ai, bi) = (as_items(&lj), as_items(&rj));
            let items = arena
                .alloc_slice_with(ai.len() + bi.len(), |_| Json::Null)
                .map_err(|_| arena_full())?;
            items[..ai.len()].copy_from_slice(ai);
            items[ai.len()..].copy_from_slice(bi);
            Json::Array(items)
        }
    };
    Ok(Datum::Json {
        text: json_to_text(&merged, arena)?,
        jsonb: true,
    })
}

/// `json #> path` / `#>>`: extract the value at a `text[]` path.
/// Extracts a JSON path (`text[]`, or an unknown `'{a,b}'` literal) into its
/// string parts, for `jsonb_set` / `jsonb_insert` / `#-`.
fn json_path_parts<'a>(r: Datum<'a>, arena: &'a Arena) -> Result<&'a [&'a str], SqlError> {
    let (element, raw) = match r {
        Datum::Array { element, raw } => (element, raw),
        Datum::Text(lit) => (
            super::types::ArrElem::Text,
            super::array::parse_literal(lit, super::types::ArrElem::Text, arena)?,
        ),
        other => return Err(operand_type_mismatch(&other)),
    };
    let n = super::array::len(raw);
    if n > 64 {
        return Err(sql_err!(
            sqlstate::PROGRAM_LIMIT_EXCEEDED,
            "JSON path too long"
        ));
    }
    let mut buffer = [""; 64];
    for (i, slot) in buffer[..n].iter_mut().enumerate() {
        *slot = match super::array::get(raw, element, i) {
            Some(Datum::Text(s)) => s,
            _ => {
                return Err(sql_err!(
                    sqlstate::INVALID_PARAMETER_VALUE,
                    "path element is not text"
                ));
            }
        };
    }
    Ok(&*arena
        .alloc_slice_copy(&buffer[..n])
        .map_err(|_| arena_full())?)
}

/// `jsonb - text`/`text[]`/`integer`: delete a key, several keys, or an element.
fn jsonb_delete<'a>(l: Datum<'a>, r: Datum<'a>, arena: &'a Arena) -> Result<Datum<'a>, SqlError> {
    jsonb_operator_left("-", &l)?;
    let Datum::Json { text, .. } = l else {
        return Err(operand_type_mismatch(&l));
    };
    let root = super::json::parse(text, arena)?;
    let result = match r {
        Datum::Null => return Ok(Datum::Null),
        Datum::Text(key) => super::json::delete_key(root, key, arena)?,
        Datum::Int2(i) => super::json::delete_index(root, i as i64, arena)?,
        Datum::Int4(i) => super::json::delete_index(root, i as i64, arena)?,
        Datum::Int8(i) => super::json::delete_index(root, i, arena)?,
        Datum::Array { element, raw } => {
            // `jsonb - text[]`: delete each named key.
            let mut node = root;
            for value in super::array::elements(raw, element) {
                if let Datum::Text(key) = value {
                    node = super::json::delete_key(node, key, arena)?;
                }
            }
            node
        }
        other => return Err(operand_type_mismatch(&other)),
    };
    Ok(Datum::Json {
        text: json_to_text(&result, arena)?,
        jsonb: true,
    })
}

/// `jsonb #- text[]`: delete the value at a path.
fn jsonb_delete_path<'a>(
    l: Datum<'a>,
    r: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    jsonb_operator_left("#-", &l)?;
    let text = match l {
        Datum::Json { text, .. } => text,
        Datum::Null => return Ok(Datum::Null),
        other => return Err(operand_type_mismatch(&other)),
    };
    if r.is_null() {
        return Ok(Datum::Null);
    }
    let root = super::json::parse(text, arena)?;
    let path = json_path_parts(r, arena)?;
    let result = super::json::delete_path(root, path, arena)?;
    Ok(Datum::Json {
        text: json_to_text(&result, arena)?,
        jsonb: true,
    })
}

/// Parses a json/jsonb argument (or unknown text literal) into a tree.
fn json_tree_arg<'a>(d: Datum<'a>, arena: &'a Arena) -> Result<super::json::Json<'a>, SqlError> {
    match d {
        Datum::Json { text, .. } => super::json::parse(text, arena),
        Datum::Text(s) => super::json::parse(s, arena),
        other => Err(operand_type_mismatch(&other)),
    }
}

fn json_path<'a>(
    l: Datum<'a>,
    r: Datum<'a>,
    as_text: bool,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let (text, jsonb) = match l {
        Datum::Json { text, jsonb } => (text, jsonb),
        Datum::Null => return Ok(Datum::Null),
        other => return Err(operand_type_mismatch(&other)),
    };
    // The path is a `text[]`; an unknown literal (`'{a,b}'`) arrives as text
    // and is parsed as a text-array literal, as PostgreSQL coerces it.
    let (element, raw) = match r {
        Datum::Array { element, raw } => (element, raw),
        Datum::Text(lit) => (
            super::types::ArrElem::Text,
            super::array::parse_literal(lit, super::types::ArrElem::Text, arena)?,
        ),
        Datum::Null => return Ok(Datum::Null),
        other => return Err(operand_type_mismatch(&other)),
    };
    if !jsonb {
        // A json value's member is its source text.
        let mut node = text;
        for step in super::array::elements(raw, element) {
            let Datum::Text(key) = step else {
                return Ok(Datum::Null);
            };
            let step = match super::json::kind_of(node) {
                super::json::Kind::Array => match key.trim().parse::<i64>() {
                    Ok(index) => super::json::SourceStep::Index(index),
                    Err(_) => return Ok(Datum::Null),
                },
                _ => super::json::SourceStep::Key(key),
            };
            let Some(member) = super::json::source_member(node, step, arena)? else {
                return Ok(Datum::Null);
            };
            node = member;
        }
        if as_text {
            return Ok(super::json::source_text(node, arena)?.map_or(Datum::Null, Datum::Text));
        }
        return Ok(Datum::Json { text: node, jsonb });
    }
    let mut node = super::json::parse(text, arena)?;
    for step in super::array::elements(raw, element) {
        let Datum::Text(key) = step else {
            return Ok(Datum::Null);
        };
        let next = match &node {
            super::json::Json::Object(_) => node.get_field(key),
            super::json::Json::Array(_) => key.parse::<i64>().ok().and_then(|n| node.get_index(n)),
            _ => None,
        };
        let Some(next) = next else {
            return Ok(Datum::Null);
        };
        node = next;
    }
    if as_text {
        if let super::json::Json::Str(str_value) = node {
            return Ok(Datum::Text(str_value));
        }
        if matches!(node, super::json::Json::Null) {
            return Ok(Datum::Null);
        }
        return Ok(Datum::Text(json_to_text(&node, arena)?));
    }
    Ok(Datum::Json {
        text: json_to_text(&node, arena)?,
        jsonb,
    })
}

/// `jsonb ? key` / `?|` / `?&`: key/element existence tests.
fn json_exists<'a>(
    operator: super::ast::BinaryOp,
    l: Datum<'a>,
    r: Datum<'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    use super::ast::BinaryOp::{JsonExists, JsonExistsAll, JsonExistsAny};
    use super::json::Json;
    jsonb_operator_left(
        match operator {
            JsonExists => "?",
            JsonExistsAny => "?|",
            _ => "?&",
        },
        &l,
    )?;
    let text = match l {
        Datum::Json { text, .. } => text,
        Datum::Null => return Ok(Datum::Null),
        other => return Err(operand_type_mismatch(&other)),
    };
    let node = super::json::parse(text, arena)?;
    // Does a single string key exist (object key, or array string element)?
    let has = |key: &str| -> bool {
        match &node {
            Json::Object(members) => members.iter().any(|(k, _)| *k == key),
            Json::Array(items) => items
                .iter()
                .any(|it| matches!(it, Json::Str(s) if *s == key)),
            _ => false,
        }
    };
    match operator {
        super::ast::BinaryOp::JsonExists => {
            let Datum::Text(key) = r else {
                if r.is_null() {
                    return Ok(Datum::Null);
                }
                return Err(operand_type_mismatch(&r));
            };
            Ok(Datum::Bool(has(key)))
        }
        JsonExistsAny | JsonExistsAll => {
            let (element, raw) = match r {
                Datum::Array { element, raw } => (element, raw),
                Datum::Text(lit) => (
                    super::types::ArrElem::Text,
                    super::array::parse_literal(lit, super::types::ArrElem::Text, arena)?,
                ),
                Datum::Null => return Ok(Datum::Null),
                other => return Err(operand_type_mismatch(&other)),
            };
            let all = operator == JsonExistsAll;
            let mut result = all;
            for key in super::array::elements(raw, element) {
                let present = matches!(key, Datum::Text(k) if has(k));
                if all {
                    result = result && present;
                } else if present {
                    result = true;
                    break;
                }
            }
            Ok(Datum::Bool(result))
        }
        _ => unreachable!("json_exists only handles ?, ?|, ?&"),
    }
}

/// SQL/JSON path operators. `@?` tests whether the result sequence is nonempty;
/// `@@` extracts a singleton predicate result. PostgreSQL's operator forms
/// suppress structural, numeric, and datetime path errors.
fn jsonpath_operator<'a>(
    left: Datum<'a>,
    right: Datum<'a>,
    predicate: bool,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let target = match left {
        Datum::Json { text, jsonb: true } => text,
        Datum::Null => return Ok(Datum::Null),
        other => return Err(operand_type_mismatch(&other)),
    };
    let path = match right {
        Datum::JsonPath(text) => text,
        Datum::Text(text) => super::jsonpath::canonicalize(text, arena)?,
        Datum::Null => return Ok(Datum::Null),
        other => {
            return Err(operand_type_mismatch(&other));
        }
    };
    let outcome = super::jsonpath::query_outcome(target, path, None, true, false, arena)?;
    if outcome.suppressed_error {
        return Ok(Datum::Null);
    }
    let values = outcome.values;
    if !predicate {
        return Ok(Datum::Bool(!values.is_empty()));
    }
    Ok(match values {
        [super::json::Json::Bool(value)] => Datum::Bool(*value),
        [super::json::Json::Null] | [] => Datum::Null,
        _ => Datum::Null,
    })
}

/// Evaluates `left AND right` / `left OR right` with PostgreSQL's short-circuit
/// semantics. The *absorbing* value is FALSE for AND, TRUE for OR. PostgreSQL
/// simplifies `x AND FALSE` / `x OR TRUE` at plan time — dropping `x` even when
/// it would error, and even when the settling value is nested (`A AND (FALSE
/// AND c)` drops `A`) — but is otherwise strict left-to-right: `(1/a=1) AND
/// (b>0)` errors on the division, it does not swallow it because `b>0` is not
/// statically FALSE. `fold_check` decides statically (surfacing a constant
/// operand's own error left-first, exactly as plan-time folding does).
fn eval_logic_short_circuit<'a>(
    operator: BinaryOp,
    left: &'a Expr<'a>,
    right: &'a Expr<'a>,
    arena: &'a Arena,
    params: &[Datum<'a>],
    row: &impl ColumnLookup<'a>,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Datum<'a>, SqlError> {
    let absorbing = matches!(operator, BinaryOp::Or);
    // Left first: a statically-determined left settles the result (absorbing) or
    // hands offset to the right (non-absorbing), matching plan-time folding order.
    let context = if absorbing { "OR" } else { "AND" };
    check_boolean_operand(left, row, context)?;
    check_boolean_operand(right, row, context)?;
    match fold_check(left, arena, hooks.catalog)? {
        Some(b) if b == absorbing => return Ok(Datum::Bool(absorbing)),
        Some(_) => return boolean_argument(eval_full(right, arena, params, row, hooks)?, context),
        None => {}
    }
    // Left is runtime; if the right statically folds to the absorbing value it
    // settles the result and drops the (possibly-erroring) left.
    match fold_check(right, arena, hooks.catalog)? {
        Some(b) if b == absorbing => return Ok(Datum::Bool(absorbing)),
        Some(_) => return boolean_argument(eval_full(left, arena, params, row, hooks)?, context),
        None => {}
    }
    let l = boolean_argument(eval_full(left, arena, params, row, hooks)?, context)?;
    if matches!(l, Datum::Bool(b) if b == absorbing) {
        return Ok(Datum::Bool(absorbing));
    }
    let r = boolean_argument(eval_full(right, arena, params, row, hooks)?, context)?;
    logic(operator, l, r)
}

/// Resolves `array || NULL` / `NULL || array`, which PostgreSQL decides from
/// the NULL operand's static type: an untyped NULL or a NULL of the array type
/// is the identity (returns the array), a NULL of the element type appends a
/// NULL element, and any other type is an undefined operator. Returns `None`
/// when this is not an array-with-NULL concatenation (fall through to `concat`).
fn array_null_concat<'a>(
    l: Datum<'a>,
    r: Datum<'a>,
    left: &Expr<'a>,
    right: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    arena: &'a Arena,
) -> Result<Option<Datum<'a>>, SqlError> {
    let (array, element, null_expr) = match (l, r) {
        (Datum::Array { element, .. }, Datum::Null) => (l, element, right),
        (Datum::Null, Datum::Array { element, .. }) => (r, element, left),
        _ => return Ok(None),
    };
    match static_type(null_expr, row) {
        // Untyped NULL or a NULL of the array type: identity.
        None | Some(ColType::Array(_)) => Ok(Some(array)),
        // NULL of the element type: append/prepend a NULL element.
        Some(t) if super::types::ArrElem::from_coltype(t) == Some(element) => {
            Ok(Some(array_concat(l, r, arena)?))
        }
        Some(t) => Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: {}[] || {}",
            element.to_coltype().name(),
            t.name()
        )),
    }
}

fn concat<'a>(
    l: Datum<'a>,
    r: Datum<'a>,
    l_unknown: bool,
    r_unknown: bool,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if l.is_null() || r.is_null() {
        return Ok(Datum::Null);
    }
    // `||` on arrays concatenates: array||array, and array||element or
    // element||array append/prepend the element. An *unknown literal* on the
    // scalar side is resolved as array||array (PostgreSQL casts it to the array
    // type), so it is parsed as an array literal and errors if malformed —
    // matching `ARRAY['a','b'] || 'c'` (error) vs `|| 'c'::text` (append).
    let arr_elem = match (&l, &r) {
        (Datum::Array { element, .. }, _) | (_, Datum::Array { element, .. }) => Some(*element),
        _ => None,
    };
    if let Some(element) = arr_elem {
        let coerce = |d: Datum<'a>, unknown: bool| -> Result<Datum<'a>, SqlError> {
            match d {
                Datum::Text(s) if unknown => Ok(Datum::Array {
                    element,
                    raw: super::array::parse_literal(s, element, arena)?,
                }),
                other => Ok(other),
            }
        };
        return array_concat(coerce(l, l_unknown)?, coerce(r, r_unknown)?, arena);
    }
    // `textanycat` and `anytextcat` take a side that converts implicitly to
    // text: text, varchar, name, bpchar or "char".
    if !l_unknown
        && !r_unknown
        && !matches!(l, Datum::Text(_) | Datum::Bpchar(_) | Datum::Char(_))
        && !matches!(r, Datum::Text(_) | Datum::Bpchar(_) | Datum::Char(_))
    {
        return Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: {} || {}",
            type_name_of(&l),
            type_name_of(&r)
        ));
    }
    let left = cast_to_text(l, arena)?;
    let right = cast_to_text(r, arena)?;
    let bytes = arena
        .alloc_slice_with(left.len() + right.len(), |i| {
            if i < left.len() {
                left.as_bytes()[i]
            } else {
                right.as_bytes()[i - left.len()]
            }
        })
        .map_err(|_| arena_full())?;
    Ok(Datum::Text(unsafe {
        core::str::from_utf8_unchecked(bytes)
    }))
}

/// Concatenates two operands where at least one is an array, following
/// PostgreSQL's `array || array`, `array || element`, and `element || array`.
fn array_concat<'a>(l: Datum<'a>, r: Datum<'a>, arena: &'a Arena) -> Result<Datum<'a>, SqlError> {
    let invalid = || {
        sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "operator does not exist: {} || {}",
            type_name_of(&l),
            type_name_of(&r)
        )
    };
    let element = match (&l, &r) {
        (Datum::Array { element: left, .. }, Datum::Array { element: right, .. }) => {
            super::types::common_array_element(*left, *right).map_err(|_| invalid())?
        }
        // A `cstring` element is text-shaped; operator resolution admitted it.
        (
            Datum::Array {
                element: ArrElem::Cstring,
                ..
            },
            Datum::Text(_),
        )
        | (
            Datum::Text(_),
            Datum::Array {
                element: ArrElem::Cstring,
                ..
            },
        ) => ArrElem::Cstring,
        (Datum::Array { element, .. }, scalar) | (scalar, Datum::Array { element, .. }) => {
            match ArrElem::from_datum(scalar) {
                Some(scalar) => {
                    super::types::common_array_element(*element, scalar).map_err(|_| invalid())?
                }
                None => *element,
            }
        }
        _ => unreachable!("caller ensures one side is an array"),
    };
    let left_shape = match l {
        Datum::Array { raw, .. } => Some(super::array::shape(raw).expect("array datum invariant")),
        _ => None,
    };
    let right_shape = match r {
        Datum::Array { raw, .. } => Some(super::array::shape(raw).expect("array datum invariant")),
        _ => None,
    };
    let result_shape = match (left_shape, right_shape) {
        (Some(left), Some(right)) if left.dimension_count() == 0 => right,
        (Some(left), Some(right)) if right.dimension_count() == 0 => left,
        (Some(left), Some(right)) => {
            if left.dimension_count() != right.dimension_count()
                || (1..left.dimension_count())
                    .any(|index| left.dimension(index) != right.dimension(index))
            {
                return Err(sql_err!(
                    sqlstate::ARRAY_SUBSCRIPT_ERROR,
                    "cannot concatenate incompatible multidimensional arrays"
                ));
            }
            left.without_first()?.with_first(
                left.dimension(0).unwrap() + right.dimension(0).unwrap(),
                left.lower_bound(0).unwrap(),
            )?
        }
        (Some(shape), None) => {
            if shape.dimension_count() > 1 {
                return Err(sql_err!(
                    sqlstate::ARRAY_SUBSCRIPT_ERROR,
                    "cannot append an element to a multidimensional array"
                ));
            }
            let lower = shape.lower_bound(0).unwrap_or(1);
            super::array::Shape::new(&[shape.element_count() + 1], &[lower])?
        }
        (None, Some(shape)) => {
            if shape.dimension_count() > 1 {
                return Err(sql_err!(
                    sqlstate::ARRAY_SUBSCRIPT_ERROR,
                    "cannot prepend an element to a multidimensional array"
                ));
            }
            let lower = shape.lower_bound(0).unwrap_or(1);
            super::array::Shape::new(&[shape.element_count() + 1], &[lower])?
        }
        (None, None) => unreachable!("caller ensures an array operand"),
    };
    let items = super::array::alloc_items(arena, result_shape.element_count())?;
    let mut n = 0usize;
    for side in [l, r] {
        match side {
            Datum::Array { raw, element: e } => {
                for value in super::array::elements(raw, e) {
                    items[n] = if value.is_null() || e == element {
                        value
                    } else {
                        cast_to(value, element.to_coltype(), arena)?
                    };
                    n += 1;
                }
            }
            scalar => {
                if n >= items.len() {
                    return Err(sql_err!(
                        sqlstate::PROGRAM_LIMIT_EXCEEDED,
                        "array size exceeds the maximum allowed"
                    ));
                }
                items[n] = if scalar.is_null() {
                    scalar
                } else {
                    cast_to(scalar, element.to_coltype(), arena)?
                };
                n += 1;
            }
        }
    }
    Ok(Datum::Array {
        element,
        raw: super::array::build_shaped(&items[..n], result_shape, arena)?,
    })
}

/// Converts a temporal datum to microseconds from the PostgreSQL epoch, as the
/// symbolic-age functions need. A date is taken at midnight.
fn timestamp_micros(name: &str, d: Datum) -> Result<i64, SqlError> {
    match d {
        Datum::Timestamp(t) | Datum::Timestamptz(t) => Ok(t),
        Datum::Date(day) => cast::date_to_timestamp(day),
        other => Err(function_argument_mismatch(name, &other)),
    }
}

/// A numeric scaling factor for `interval * n` / `interval / n` (integer,
/// double, or numeric). Text and other types are not factors.
fn num_factor(d: &Datum) -> Option<f64> {
    match d {
        Datum::Int2(x) => Some(f64::from(*x)),
        Datum::Int4(x) => Some(f64::from(*x)),
        Datum::Oid(x) => Some(f64::from(*x)),
        Datum::Int8(x) => Some(*x as f64),
        Datum::Float4(x) => Some(f64::from(*x)),
        Datum::Float8(x) => Some(*x),
        Datum::Numeric(n) => Some(n.to_f64()),
        _ => None,
    }
}

/// The static counterpart of [`boolean_argument`], for an operand a
/// short-circuit is about to drop. PostgreSQL type-checks both arguments of
/// AND/OR during parse analysis, so `true OR 1` is refused even though nothing
/// would evaluate the `1`; only a *runtime* error is what short-circuiting
/// spares an operand from. An operand whose type is not statically known is
/// left to the runtime check.
fn check_boolean_operand<'a>(
    expression: &Expr<'a>,
    row: &impl ColumnLookup<'a>,
    context: &str,
) -> Result<(), SqlError> {
    match static_type(expression, row) {
        Some(ColType::Bool) | None => Ok(()),
        // An unknown-type literal is read as a boolean rather than refused for
        // its type — and reading it is what reports one that is not a boolean
        // at all, which PostgreSQL also does before any short-circuit.
        Some(_) if is_unknown_literal(expression) => match expression {
            Expr::Str(text) => parse_bool(text).map(|_| ()),
            _ => Ok(()),
        },
        Some(other) => Err(crate::sql::error_position::at_expression(
            sql_err!(
                crate::sql::eval::sqlstate::DATATYPE_MISMATCH,
                "argument of {} must be type boolean, not type {}",
                context,
                other.name()
            ),
            expression,
        )),
    }
}

/// A value used where SQL requires a boolean — an AND/OR operand, a NOT
/// operand, a `CASE WHEN` condition. PostgreSQL accepts a boolean, a NULL, and
/// an unknown-type literal it can read as one (`'yes'`), and refuses every
/// other type by name rather than treating it as truthy. `context` names the
/// construct, as PostgreSQL's message does.
pub(crate) fn boolean_argument<'a>(v: Datum<'a>, context: &str) -> Result<Datum<'a>, SqlError> {
    match v {
        Datum::Null | Datum::Bool(_) => Ok(v),
        Datum::Text(s) => Ok(Datum::Bool(parse_bool(s)?)),
        other => Err(sql_err!(
            crate::sql::eval::sqlstate::DATATYPE_MISMATCH,
            "argument of {} must be type boolean, not type {}",
            context,
            type_name_of(&other)
        )),
    }
}

pub(crate) fn parse_bool(s: &str) -> Result<bool, SqlError> {
    // PostgreSQL accepts every unambiguous, case-insensitive prefix of these
    // words.  `o` alone is ambiguous between on/off, while `of` is false.
    let t = s.trim();
    if t == "1" {
        return Ok(true);
    }
    if t == "0" {
        return Ok(false);
    }
    let mut matched = None;
    for (word, value) in [
        ("true", true),
        ("yes", true),
        ("on", true),
        ("false", false),
        ("no", false),
        ("off", false),
    ] {
        if !t.is_empty()
            && word
                .get(..t.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(t))
        {
            match matched {
                None => matched = Some(value),
                Some(previous) if previous == value => {}
                Some(_) => return Err(bad_text(s, "boolean")),
            }
        }
    }
    matched.ok_or_else(|| bad_text(s, "boolean"))
}

/// Runs a type's text-input boundary without throwing its input error.  An
/// unknown type is still an error. Only data failures become results from
/// `pg_input_is_valid` / `pg_input_error_info`; controls and exceptions while
/// evaluating domain CHECK expressions remain errors.
pub(crate) struct InputError<'a> {
    pub(crate) sqlstate: SqlState,
    pub(crate) message: &'a str,
    pub(crate) detail: Option<&'a str>,
    pub(crate) hint: Option<&'a str>,
}

impl<'a> InputError<'a> {
    /// Takes `error` from the error path into a result, with the DETAIL and
    /// HINT stashed for it; its context is forgotten, as a soft error has
    /// none.
    fn caught(error: SqlError, arena: &'a Arena) -> Result<Self, SqlError> {
        crate::sql::error_context::discard(&error);
        let diagnostic = take_diagnostic();
        let copy = |text: &str| arena.alloc_str(text).map_err(|_| arena_full());
        Ok(Self {
            sqlstate: error.sqlstate,
            message: copy(error.message.as_str())?,
            detail: diagnostic
                .as_ref()
                .and_then(|diagnostic| diagnostic.detail.as_ref())
                .map(|detail| copy(detail.as_str()))
                .transpose()?,
            hint: diagnostic
                .as_ref()
                .and_then(|diagnostic| diagnostic.hint.as_ref())
                .map(|hint| copy(hint.as_str()))
                .transpose()?,
        })
    }
}

pub(crate) fn input_error<'a>(
    input: &'a str,
    type_name: &str,
    arena: &'a Arena,
    hooks: &EvalHooks<'_, 'a>,
) -> Result<Option<InputError<'a>>, SqlError> {
    let (base_name, type_mod) = crate::sql::parser::parse_type_name(type_name, arena)?;
    let parsed = if let Some(target) = ColType::from_sql_name(base_name) {
        Some(
            cast::cast_to(Datum::Text(input), target, arena)
                .and_then(|value| super::exec::apply_typmod(value, target, type_mod, arena)),
        )
    } else if let Some(catalog) = hooks.catalog {
        match catalog.cast_user_type(
            base_name,
            Datum::Text(input),
            DomainCoercion::Input,
            arena,
            hooks.sequences,
        ) {
            Ok(Some(_)) => return Ok(None),
            Ok(None) => None,
            Err(error) if !error.sqlstate.can_report_input_failure() => return Err(error),
            Err(error) => return InputError::caught(error, arena).map(Some),
        }
    } else {
        None
    };
    let Some(parsed) = parsed else {
        use crate::sql::type_name_miss::TypeNameMiss;
        let miss = TypeNameMiss::of_written(base_name, |schema| {
            hooks
                .catalog
                .is_none_or(|catalog| catalog.type_schema_exists(schema))
        });
        return Err(match miss {
            TypeNameMiss::Schema(_) | TypeNameMiss::BuiltinRowType { .. } => miss,
            TypeNameMiss::Type { .. } => TypeNameMiss::Type {
                schema: None,
                name: type_name,
            },
        }
        .error());
    };
    parsed
        .err()
        .map(|error| {
            if !error.sqlstate.can_report_input_failure() {
                return Err(error);
            }
            InputError::caught(error, arena)
        })
        .transpose()
}

/// Promotes an integer or numeric datum to Numeric (arena-allocated).
fn to_numeric<'a>(d: &Datum, arena: &'a Arena) -> Result<Numeric<'a>, SqlError> {
    match d {
        Datum::Numeric(n) => Ok(Numeric {
            sign: n.sign,
            weight: n.weight,
            dscale: n.dscale,
            // Re-alloc digit bytes into this arena scope.
            digits: arena
                .alloc_slice_copy(n.digits)
                .map_err(|_| overflow("numeric"))?,
        }),
        Datum::Int2(x) => Numeric::from_i64(*x as i64, arena),
        Datum::Int4(x) => Numeric::from_i64(*x as i64, arena),
        Datum::Oid(x) => Numeric::from_i64(i64::from(*x), arena),
        Datum::Int8(x) => Numeric::from_i64(*x, arena),
        other => Err(sql_err!(
            sqlstate::DATATYPE_MISMATCH,
            "cannot use {:?} as numeric",
            other
        )),
    }
}

/// PostgreSQL type name for a datum, for operator-error messages.
/// PostgreSQL's `interval_cmp_value`: the canonical microsecond magnitude used
/// to order intervals, counting a month as 30 days and a day as 24 hours. i128
/// keeps the full range exact.
fn interval_cmp_value(interval: super::types::Interval) -> i128 {
    i128::from(interval.months) * 30 * 86_400_000_000
        + i128::from(interval.days) * 86_400_000_000
        + i128::from(interval.micros)
}

/// `EXTRACT` / `date_part` on an interval, decomposing its `(months, days,
/// micros)` components exactly as PostgreSQL's `interval2tm` does (truncating
/// division toward zero, so negative intervals split the same way). Hours are
/// not rolled into days, and the year-scaled fields (decade/century/millennium)
/// use plain division, not the AD/BC-adjusted timestamp rule. `numeric_result`
/// selects `EXTRACT` (numeric) over `date_part` (double precision).
fn interval_extract<'a>(
    numeric_result: bool,
    field: &str,
    interval: super::types::Interval,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    use super::numeric::Numeric;
    let eq = |k: &str| field.eq_ignore_ascii_case(k);
    let months = i64::from(interval.months);
    let days = i64::from(interval.days);
    let micros = interval.micros;
    let year = months / 12;
    let hour = micros / 3_600_000_000;
    let after_hour = micros % 3_600_000_000;
    let minute = after_hour / 60_000_000;
    let sub_minute = after_hour % 60_000_000; // whole seconds + fractional micros
    let int_val: Option<i64> = if eq("year") || eq("years") {
        Some(year)
    } else if eq("month") || eq("months") {
        Some(months % 12)
    } else if eq("day") || eq("days") {
        Some(days)
    } else if eq("hour") || eq("hours") {
        Some(hour)
    } else if eq("minute") || eq("minutes") {
        Some(minute)
    } else if eq("microseconds") {
        Some(sub_minute)
    } else if eq("decade") || eq("decades") {
        Some(year / 10)
    } else if eq("century") || eq("centuries") {
        Some(year / 100)
    } else if eq("millennium") || eq("millennia") {
        Some(year / 1000)
    } else if eq("quarter") {
        Some((months % 12) / 3 + 1)
    } else {
        None
    };
    if let Some(v) = int_val {
        return Ok(if numeric_result {
            Datum::Numeric(Numeric::from_i64(v, arena)?)
        } else {
            Datum::Float8(v as f64)
        });
    }
    // Fractional fields carried in microseconds, with PostgreSQL's per-unit
    // display scale (seconds/epoch → 6 fractional digits, milliseconds → 3).
    // `epoch` scales whole years by 365.25 days and residual months by 30 days
    // (PostgreSQL's DAYS_PER_YEAR / DAYS_PER_MONTH); i128 keeps it exact.
    let (value_micros, divisor, decimals): (i128, i128, usize) = if eq("second") || eq("seconds") {
        (i128::from(sub_minute), 1_000_000, 6)
    } else if eq("milliseconds") {
        (i128::from(sub_minute), 1_000, 3)
    } else if eq("epoch") {
        let epoch = (i128::from(months) / 12) * 31_557_600_000_000
            + (i128::from(months) % 12) * 2_592_000_000_000
            + i128::from(days) * 86_400_000_000
            + i128::from(micros);
        (epoch, 1_000_000, 6)
    } else {
        return Err(sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "unit \"{}\" not supported for type interval",
            field
        ));
    };
    if numeric_result {
        let neg = value_micros < 0;
        let magnitude = value_micros.unsigned_abs();
        let text = stack_format!(
            48,
            "{}{}.{:0width$}",
            if neg { "-" } else { "" },
            magnitude / divisor as u128,
            magnitude % divisor as u128,
            width = decimals
        );
        Ok(Datum::Numeric(Numeric::parse(text.as_str(), arena)?))
    } else {
        Ok(Datum::Float8(value_micros as f64 / divisor as f64))
    }
}

/// The session zone's offset (seconds east) in effect at an instant — DST means
/// the answer depends on when.
fn session_zone_at(utc_micros: i64) -> i32 {
    super::timezone::session().resolve(utc_micros).0
}

/// The text a bpchar value presents to any text-typed context: PostgreSQL's
/// bpchar-to-text cast strips the blank padding, and every function or
/// operator without a bpchar-specific form receives the value through that
/// cast. Other datums pass through untouched.
/// A grouping key's stored value: a `regtype` groups by its name. A
/// `bpchar` keeps its padding, which its comparison ignores, so a group
/// returns its first row's value as PostgreSQL's grouping does.
pub(crate) fn group_key_view(d: Datum<'_>) -> Datum<'_> {
    match d {
        Datum::Regtype { name, .. } => Datum::Text(name),
        other => other,
    }
}

pub(crate) fn text_view(d: Datum<'_>) -> Datum<'_> {
    match d {
        Datum::Bpchar(s) => Datum::Text(s.trim_end_matches(' ')),
        Datum::Regtype { name, .. } => Datum::Text(name),
        other => other,
    }
}

/// `oid::regtype`: the canonical SQL name of the type an OID names. An OID no
/// type carries renders as the number itself, and 0 as `-`.
pub(crate) fn regtype_of_oid<'a>(o: i64, arena: &'a Arena) -> Result<Datum<'a>, SqlError> {
    regtype_of_oid_with_catalog(o, None, arena)
}

pub(crate) fn regtype_of_oid_with_catalog<'a>(
    o: i64,
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let unsigned = if let Ok(value) = u32::try_from(o) {
        value
    } else if let Ok(value) = i32::try_from(o) {
        value as u32
    } else {
        return Err(overflow("regtype"));
    };
    let referenced_oid = unsigned as i32;
    let name = if unsigned == 0 {
        "-"
    } else if let Some(catalog) = catalog
        && let Some(name) = catalog.type_name(referenced_oid, arena)?
    {
        name
    } else if let Some(name) = regtype_builtin_name(referenced_oid) {
        name
    } else if let Some(ctype) = crate::sql::exec::coltype_of_oid_pub(referenced_oid)
        && crate::storage::NamedTypeKind::from_oid(referenced_oid).is_none()
    {
        ctype.name()
    } else if let Some(name) = super::catalog::intrinsic_type_name(referenced_oid) {
        // A pseudo-type or catalog row type a built-in routine declares.
        name
    } else if let Some(name) = builtin_row_type_display(referenced_oid, arena)? {
        name
    } else {
        return arena
            .alloc_str_display(unsigned)
            .map(|name| Datum::Regtype {
                referenced_oid,
                name,
            })
            .map_err(|_| arena_full());
    };
    Ok(Datum::Regtype {
        referenced_oid,
        name,
    })
}

pub(crate) fn regtype_cast<'a>(
    value: Datum<'a>,
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    match value {
        value @ Datum::Regtype { .. } => Ok(value),
        Datum::Text(name) | Datum::Bpchar(name) => {
            let name = name.trim();
            if let Ok(oid) = name.parse::<u32>() {
                return regtype_of_oid_with_catalog(i64::from(oid), catalog, arena);
            }
            let name = without_catalog_qualifier(name, false)?;
            let (normalized, display) = written_type_name(name)?;
            if let Some(catalog) = catalog {
                if let Some(referenced_oid) =
                    catalog.user_type_oid(normalized.as_str()).or_else(|| {
                        builtin_type_oid_by_name(normalized.as_str())
                            .is_none()
                            .then(|| catalog.information_schema_row_type_oid(normalized.as_str()))
                            .flatten()
                    })
                {
                    return regtype_of_oid_with_catalog(
                        i64::from(referenced_oid),
                        Some(catalog),
                        arena,
                    );
                }
                let schema = &display.text.as_str()[..display.schema_len];
                if !schema.is_empty()
                    && catalog
                        .written_schema_oid(quote_identifier(schema).as_str())
                        .is_none()
                {
                    return Err(sql_err!(
                        sqlstate::INVALID_SCHEMA_NAME,
                        "schema \"{}\" does not exist",
                        schema
                    ));
                }
            }
            regtype_of_normalized_name(normalized.as_str(), display.text.as_str(), arena)
        }
        Datum::Oid(oid) => regtype_of_oid_with_catalog(i64::from(oid), catalog, arena),
        Datum::Int4(oid) => regtype_of_oid_with_catalog(i64::from(oid), catalog, arena),
        Datum::Int8(oid) => regtype_of_oid_with_catalog(oid, catalog, arena),
        Datum::Null => Ok(Datum::Null),
        value => Err(cast_unsupported(&value, "regtype")),
    }
}

/// PostgreSQL's `DeconstructQualifiedName` for the name a catalog-reference
/// input reads: `database.schema.name` must name the session's database, whose
/// part is dropped, and four or more names are improper. A signature after the
/// name (`f(int)`) is kept; text this cannot split is returned unchanged for
/// the input function's own diagnostics.
pub(crate) fn without_catalog_qualifier(
    written: &str,
    signature_required: bool,
) -> Result<&str, SqlError> {
    let written = written.trim();
    let bytes = written.as_bytes();
    let mut quoted = false;
    let mut signature = None;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'"' if quoted && bytes.get(index + 1) == Some(&b'"') => index += 2,
            b'"' => {
                quoted = !quoted;
                index += 1;
            }
            b'(' if !quoted => {
                signature = Some(index);
                break;
            }
            _ => index += 1,
        }
    }
    if quoted || (signature_required && signature.is_none()) {
        return Ok(written);
    }
    let identity = written[..signature.unwrap_or(written.len())].trim_end();
    let mut quoted = false;
    let mut separators = 0usize;
    let mut first_separator = 0;
    let mut index = 0;
    let identity_bytes = identity.as_bytes();
    while index < identity_bytes.len() {
        match identity_bytes[index] {
            b'"' if quoted && identity_bytes.get(index + 1) == Some(&b'"') => index += 1,
            b'"' => quoted = !quoted,
            b'.' if !quoted => {
                if separators == 0 {
                    first_separator = index;
                }
                separators += 1;
            }
            _ => {}
        }
        index += 1;
    }
    match separators {
        0 | 1 => Ok(written),
        2 => {
            use core::fmt::Write as _;
            let database = identity[..first_separator].trim();
            let mut decoded = crate::util::StackStr::<256>::new();
            if let Some(inner) = database
                .strip_prefix('"')
                .and_then(|inner| inner.strip_suffix('"'))
            {
                let mut rest = inner;
                while let Some((before, after)) = rest.split_once("\"\"") {
                    let _ = decoded.write_str(before);
                    let _ = decoded.write_char('"');
                    rest = after;
                }
                let _ = decoded.write_str(rest);
            } else {
                for character in database.chars() {
                    let _ = decoded.write_char(character.to_ascii_lowercase());
                }
            }
            if funcs::system::is_current_database(decoded.as_str()) {
                Ok(written[first_separator + 1..].trim_start())
            } else {
                Err(sql_err!(
                    sqlstate::FEATURE_NOT_SUPPORTED,
                    "cross-database references are not implemented: {}",
                    identity
                ))
            }
        }
        _ => Err(sql_err!(
            sqlstate::SYNTAX_ERROR,
            "improper qualified name (too many dotted names): {}",
            identity
        )),
    }
}

/// PostgreSQL's `parseNameAndArgTypes` for `regprocedure` and `regoperator`
/// input: the name, a parenthesized comma-separated list of existing types
/// (`NONE` too for an operator). Returns the number of argument types.
fn signature_argument_count(
    written: &str,
    allow_none: bool,
    catalog: &dyn CatalogAccess,
    arena: &Arena,
) -> Result<usize, SqlError> {
    let invalid =
        |message: &'static str| sql_err!(sqlstate::INVALID_TEXT_REPRESENTATION, "{}", message);
    let space = |byte: u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'\x0b');
    let bytes = written.as_bytes();
    let mut quoted = false;
    let open = bytes
        .iter()
        .position(|&byte| {
            if byte == b'"' {
                quoted = !quoted;
            }
            byte == b'(' && !quoted
        })
        .ok_or_else(|| invalid("expected a left parenthesis"))?;
    if written[..open]
        .trim_matches(|c: char| c.is_ascii() && space(c as u8))
        .is_empty()
    {
        return Err(invalid("invalid name syntax"));
    }
    let arguments = written[open + 1..].trim_end_matches(|c: char| c.is_ascii() && space(c as u8));
    let arguments = arguments
        .strip_suffix(')')
        .ok_or_else(|| invalid("expected a right parenthesis"))?;
    let mut count = 0usize;
    let mut rest = arguments;
    let mut after_comma = false;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii() && space(c as u8));
        if rest.is_empty() {
            if after_comma {
                return Err(invalid("expected a type name"));
            }
            break;
        }
        let (mut quoted, mut depth, mut end) = (false, 0i32, rest.len());
        for (at, byte) in rest.bytes().enumerate() {
            match byte {
                b'"' => quoted = !quoted,
                b',' if !quoted && depth == 0 => {
                    end = at;
                    break;
                }
                b'(' | b'[' if !quoted => depth += 1,
                b')' | b']' if !quoted => depth -= 1,
                _ => {}
            }
        }
        if quoted || depth != 0 {
            return Err(invalid("improper type name"));
        }
        let type_name = rest[..end].trim_end_matches(|c: char| c.is_ascii() && space(c as u8));
        after_comma = end < rest.len();
        rest = if after_comma { &rest[end + 1..] } else { "" };
        if !(allow_none && type_name.eq_ignore_ascii_case("none")) {
            regtype_cast(Datum::Text(type_name), Some(catalog), arena)?;
        }
        count += 1;
        // PostgreSQL's FUNC_MAX_ARGS.
        if count > 100 {
            return Err(sql_err!(sqlstate::TOO_MANY_ARGUMENTS, "too many arguments"));
        }
    }
    Ok(count)
}

pub(crate) fn regobject_cast<'a>(
    value: Datum<'a>,
    target: ColType,
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    if value.is_null() {
        return Ok(Datum::Null);
    }
    let value = match value {
        Datum::Bpchar(name) => Datum::Text(name.trim_end_matches(' ')),
        other => other,
    };
    let object_oid = match value {
        Datum::RegObject {
            type_oid,
            referenced_oid,
            ..
        } if type_oid == target.oid()
            || matches!(
                (type_oid, target),
                (super::types::oid::REGPROC, ColType::Regprocedure)
                    | (super::types::oid::REGPROCEDURE, ColType::Regproc)
                    | (super::types::oid::REGOPER, ColType::Regoperator)
                    | (super::types::oid::REGOPERATOR, ColType::Regoper)
            ) =>
        {
            referenced_oid
        }
        Datum::RegObject { .. } => return Err(cast_unsupported(&value, target.name())),
        Datum::Int2(value) => i32::from(value),
        Datum::Int4(value) => value,
        Datum::Oid(value) => value as i32,
        Datum::Int8(value) => u32::try_from(value).map_err(|_| overflow(target.name()))? as i32,
        Datum::Text(name) => {
            if name == "-" {
                0
            } else if !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()) {
                name.parse::<u32>().map_err(|_| overflow(target.name()))? as i32
            } else {
                let signature_required =
                    matches!(target, ColType::Regprocedure | ColType::Regoperator);
                let name = if matches!(
                    target,
                    ColType::Regproc
                        | ColType::Regprocedure
                        | ColType::Regoper
                        | ColType::Regoperator
                        | ColType::Regcollation
                ) {
                    without_catalog_qualifier(name, signature_required)?
                } else {
                    name
                };
                let catalog = catalog.ok_or_else(|| {
                    sql_err!(
                        sqlstate::FEATURE_NOT_SUPPORTED,
                        "{} input requires catalog access",
                        target.name()
                    )
                })?;
                match target {
                    ColType::Regclass => catalog.reloid(name)?.ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_TABLE,
                            "relation \"{}\" does not exist",
                            name
                        )
                    })?,
                    ColType::Regrole => catalog.written_role_oid(name).ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_OBJECT,
                            "role \"{}\" does not exist",
                            name
                        )
                    })?,
                    ColType::Regnamespace => catalog.written_schema_oid(name).ok_or_else(|| {
                        sql_err!(
                            sqlstate::INVALID_SCHEMA_NAME,
                            "schema \"{}\" does not exist",
                            name
                        )
                    })?,
                    ColType::Regprocedure => {
                        signature_argument_count(name, false, catalog, arena)?;
                        catalog.routine_oid(name, true)?.ok_or_else(|| {
                            sql_err!(
                                sqlstate::UNDEFINED_FUNCTION,
                                "function \"{}\" does not exist",
                                name
                            )
                        })?
                    }
                    ColType::Regoperator => {
                        match signature_argument_count(name, true, catalog, arena)? {
                            2 => {}
                            1 => {
                                return Err(crate::sql::error_position::with_hint(
                                    sql_err!(sqlstate::UNDEFINED_PARAMETER, "missing argument"),
                                    "Use NONE to denote the missing argument of a unary operator.",
                                ));
                            }
                            _ => {
                                return Err(crate::sql::error_position::with_hint(
                                    sql_err!(sqlstate::TOO_MANY_ARGUMENTS, "too many arguments"),
                                    "Provide two argument types for operator.",
                                ));
                            }
                        }
                        catalog.operator_oid(name, true)?.ok_or_else(|| {
                            sql_err!(
                                sqlstate::UNDEFINED_FUNCTION,
                                "operator does not exist: {}",
                                name
                            )
                        })?
                    }
                    ColType::Regproc => catalog.routine_oid(name, false)?.ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_FUNCTION,
                            "function \"{}\" does not exist",
                            name
                        )
                    })?,
                    ColType::Regoper => catalog.operator_oid(name, false)?.ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_FUNCTION,
                            "operator does not exist: {}",
                            name
                        )
                    })?,
                    ColType::Regconfig | ColType::Regdictionary => {
                        let (schema, unqualified) =
                            name.rsplit_once('.')
                                .map_or((None, name), |(schema, name)| {
                                    (Some(schema.trim_matches('"')), name.trim_matches('"'))
                                });
                        let resolved = if target == ColType::Regconfig {
                            catalog.resolve_text_search_configuration(schema, unqualified)
                        } else {
                            catalog.resolve_text_search_dictionary(schema, unqualified)
                        };
                        resolved.ok_or_else(|| {
                            sql_err!(
                                sqlstate::UNDEFINED_OBJECT,
                                "text search {} \"{}\" does not exist",
                                if target == ColType::Regconfig {
                                    "configuration"
                                } else {
                                    "dictionary"
                                },
                                name
                            )
                        })?
                    }
                    ColType::Regcollation => catalog.collation_oid(name).ok_or_else(|| {
                        sql_err!(
                            sqlstate::UNDEFINED_OBJECT,
                            "collation \"{}\" for encoding \"UTF8\" does not exist",
                            name
                        )
                    })?,
                    _ => {
                        return Err(sql_err!(
                            sqlstate::FEATURE_NOT_SUPPORTED,
                            "named {} input is not modeled",
                            target.name()
                        ));
                    }
                }
            }
        }
        _ => return Err(cast_unsupported(&value, target.name())),
    };
    let name = match target {
        ColType::Regclass => catalog
            .map(|catalog| catalog.relname(object_oid, arena))
            .transpose()?
            .flatten(),
        ColType::Regrole => catalog
            .map(|catalog| catalog.role_name(object_oid, arena))
            .transpose()?
            .flatten(),
        ColType::Regnamespace => catalog
            .map(|catalog| catalog.schema_name(object_oid, arena))
            .transpose()?
            .flatten(),
        ColType::Regproc | ColType::Regprocedure => catalog
            .map(|catalog| catalog.routine_name(object_oid, target == ColType::Regprocedure, arena))
            .transpose()?
            .flatten(),
        ColType::Regoper | ColType::Regoperator => catalog
            .map(|catalog| catalog.operator_name(object_oid, target == ColType::Regoperator, arena))
            .transpose()?
            .flatten(),
        ColType::Regconfig => (if let Some(catalog) = catalog {
            catalog.text_search_configuration_name(object_oid)
        } else {
            crate::sql::full_text::builtin_object(
                crate::sql::ast::TextSearchObjectKind::Configuration,
                object_oid,
            )
            .map(|definition| crate::util::StackStr::from_str(definition.name().as_str()))
        })
        .map(|name| arena.alloc_str(name.as_str()).map_err(|_| arena_full()))
        .transpose()?,
        ColType::Regdictionary => (if let Some(catalog) = catalog {
            catalog.text_search_dictionary_name(object_oid)
        } else {
            crate::sql::full_text::builtin_object(
                crate::sql::ast::TextSearchObjectKind::Dictionary,
                object_oid,
            )
            .map(|definition| crate::util::StackStr::from_str(definition.name().as_str()))
        })
        .map(|name| arena.alloc_str(name.as_str()).map_err(|_| arena_full()))
        .transpose()?,
        ColType::Regcollation => catalog
            .map(|catalog| catalog.collation_name(object_oid, arena))
            .transpose()?
            .flatten(),
        _ => None,
    };
    let name = match name {
        Some(name) => name,
        None if object_oid == 0 => arena.alloc_str("-").map_err(|_| arena_full())?,
        None => arena
            .alloc_str_display(object_oid as u32)
            .map_err(|_| arena_full())?,
    };
    Ok(Datum::RegObject {
        type_oid: target.oid(),
        referenced_oid: object_oid,
        name,
    })
}

/// Resolves each text or already-typed member of a `reg*` array at the same
/// catalog boundary as the scalar input function.  Keeping the array shape
/// while rebuilding values avoids accepting unresolved object names into a
/// durable array datum.
pub(crate) fn reg_array_cast<'a>(
    value: Datum<'a>,
    target: ArrElem,
    catalog: Option<&dyn CatalogAccess>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    debug_assert!(target.is_catalog_reference());
    let (source, raw) = match value {
        Datum::Array { element, raw } => (element, raw),
        Datum::Text(text) | Datum::Bpchar(text) => (
            ArrElem::Text,
            crate::sql::array::parse_literal(text.trim_end_matches(' '), ArrElem::Text, arena)?,
        ),
        Datum::Null => return Ok(Datum::Null),
        // oidvector is binary coercible to oid[] (`proargtypes::regtype[]`).
        Datum::OidVector { .. } => {
            return reg_array_cast(
                cast_to(value, ColType::Array(ArrElem::Oid), arena)?,
                target,
                catalog,
                arena,
            );
        }
        other => return Err(cast_unsupported(&other, target.array_name())),
    };
    let shape = crate::sql::array::shape(raw).expect("array datum carries a valid shape");
    let count = shape.element_count();
    let items = crate::sql::array::alloc_items(arena, count)?;
    let element_type = target.to_coltype();
    for (output, input) in items
        .iter_mut()
        .zip(crate::sql::array::elements(raw, source))
    {
        *output = if element_type == ColType::Regtype {
            regtype_cast(input, catalog, arena)?
        } else {
            regobject_cast(input, element_type, catalog, arena)?
        };
    }
    Ok(Datum::Array {
        element: target,
        raw: crate::sql::array::build_shaped(items, shape, arena)?,
    })
}

fn regtype_builtin_name(type_oid: i32) -> Option<&'static str> {
    use crate::sql::types::oid;
    Some(match type_oid {
        oid::REGPROC => "regproc",
        oid::REGPROCEDURE => "regprocedure",
        oid::REGOPER => "regoper",
        oid::REGOPERATOR => "regoperator",
        oid::REGCLASS => "regclass",
        oid::REGTYPE => "regtype",
        oid::REGNAMESPACE => "regnamespace",
        oid::REGROLE => "regrole",
        oid::REGCONFIG => "regconfig",
        oid::REGDICTIONARY => "regdictionary",
        oid::REGCOLLATION => "regcollation",
        oid::ANYELEMENT => "anyelement",
        oid::ANYARRAY => "anyarray",
        oid::ANYNONARRAY => "anynonarray",
        oid::ANYENUM => "anyenum",
        oid::ANYRANGE => "anyrange",
        oid::ANYMULTIRANGE => "anymultirange",
        oid::ANYCOMPATIBLE => "anycompatible",
        oid::ANYCOMPATIBLEARRAY => "anycompatiblearray",
        oid::ANYCOMPATIBLENONARRAY => "anycompatiblenonarray",
        oid::ANYCOMPATIBLERANGE => "anycompatiblerange",
        oid::ANYCOMPATIBLEMULTIRANGE => "anycompatiblemultirange",
        oid::FDW_HANDLER => "fdw_handler",
        oid::TRIGGER => "trigger",
        oid::EVENT_TRIGGER => "event_trigger",
        oid::ANY => "\"any\"",
        oid::UNKNOWN => "unknown",
        2275 => "cstring",
        2280 => "language_handler",
        325 => "index_am_handler",
        269 => "table_am_handler",
        3310 => "tsm_handler",
        _ => return None,
    })
}

/// A type name written in catalog input text (`'x'::regtype`, the argument
/// list of `'f(x)'::regprocedure`), normalized as the SQL parser normalizes
/// a type name: unquoted words fold to lower case and multi-word spellings
/// join with one space, quoted names keep their case, a `pg_catalog`
/// qualification is dropped, a type modifier is ignored and any array bounds
/// become one `[]` suffix. Another schema stays as `schema.name`. An unquoted
/// reserved word is a syntax error, as in PostgreSQL's `parseTypeString`.
pub(crate) fn normalize_written_type_name(
    spelled: &str,
) -> Result<crate::util::StackStr<192>, SqlError> {
    written_type_name(spelled).map(|(normalized, _)| normalized)
}

/// PostgreSQL's `TypeNameToString` of a written type name and the length of
/// its schema qualification, if any.
struct WrittenTypeDisplay {
    text: crate::util::StackStr<192>,
    schema_len: usize,
}

/// [`normalize_written_type_name`] plus PostgreSQL's `TypeNameToString` of
/// the same spelling (`pg_catalog.foo`, `public.foo[]`), which names a
/// missing type.
fn written_type_name(
    spelled: &str,
) -> Result<(crate::util::StackStr<192>, WrittenTypeDisplay), SqlError> {
    // `parseTypeString` names the string in a grammar error's context.
    scan_written_type_name(spelled).map_err(|error| {
        if error.sqlstate == sqlstate::SYNTAX_ERROR {
            crate::sql::error_context::with_line(
                error,
                format_args!("invalid type name \"{}\"", spelled),
            )
        } else {
            error
        }
    })
}

fn scan_written_type_name(
    spelled: &str,
) -> Result<(crate::util::StackStr<192>, WrittenTypeDisplay), SqlError> {
    use core::fmt::Write as _;
    #[derive(Clone, Copy, PartialEq)]
    enum Token<'t> {
        Word(&'t str),
        Quoted(&'t str),
        Symbol(u8),
    }
    let bytes = spelled.as_bytes();
    let mut tokens = [Token::Symbol(0); 24];
    let mut count = 0;
    let mut at = 0;
    let too_long = || {
        sql_err!(
            sqlstate::UNDEFINED_OBJECT,
            "type \"{}\" does not exist",
            spelled.trim()
        )
    };
    while at < bytes.len() {
        let byte = bytes[at];
        let token = if byte.is_ascii_whitespace() {
            at += 1;
            continue;
        } else if byte == b'"' {
            let start = at + 1;
            at = start;
            loop {
                match bytes.get(at) {
                    None => {
                        return Err(sql_err!(
                            sqlstate::SYNTAX_ERROR,
                            "unterminated quoted identifier"
                        ));
                    }
                    Some(b'"') if bytes.get(at + 1) == Some(&b'"') => at += 2,
                    Some(b'"') => break,
                    Some(_) => at += 1,
                }
            }
            at += 1;
            Token::Quoted(&spelled[start..at - 1])
        } else if byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80 {
            let start = at;
            while bytes.get(at).is_some_and(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || *byte >= 0x80
            }) {
                at += 1;
            }
            Token::Word(&spelled[start..at])
        } else {
            at += 1;
            Token::Symbol(byte)
        };
        *tokens.get_mut(count).ok_or_else(too_long)? = token;
        count += 1;
    }
    let tokens = &tokens[..count];
    let syntax = |token: Option<&Token<'_>>| match token {
        Some(Token::Word(word) | Token::Quoted(word)) => sql_err!(
            sqlstate::SYNTAX_ERROR,
            "syntax error at or near \"{}\"",
            word
        ),
        Some(Token::Symbol(symbol)) => sql_err!(
            sqlstate::SYNTAX_ERROR,
            "syntax error at or near \"{}\"",
            char::from(*symbol)
        ),
        None => sql_err!(sqlstate::SYNTAX_ERROR, "syntax error at end of input"),
    };
    let mut out = crate::util::StackStr::<192>::new();
    let lowered = |out: &mut crate::util::StackStr<192>, word: &str| {
        for character in word.chars() {
            let _ = out.write_char(character.to_ascii_lowercase());
        }
    };
    // A quoted identifier's doubled quote is one quote character.
    let unquoted = |out: &mut crate::util::StackStr<192>, word: &str| {
        let mut pending_quote = false;
        for character in word.chars() {
            if character == '"' && !pending_quote {
                pending_quote = true;
                continue;
            }
            pending_quote = false;
            let _ = out.write_char(character);
        }
    };
    let mut index = 0;
    let mut catalog_prefix = 0;
    let mut schema_len = 0;
    let first = match tokens.first() {
        Some(token @ Token::Word(word))
            if crate::sql::parser::is_reserved_keyword(
                {
                    let mut folded = crate::util::StackStr::<192>::new();
                    lowered(&mut folded, word);
                    folded
                }
                .as_str(),
            ) =>
        {
            return Err(syntax(Some(token)));
        }
        Some(token @ (Token::Word(_) | Token::Quoted(_))) => *token,
        other => return Err(syntax(other)),
    };
    index += 1;
    let mut base = first;
    if tokens.get(index) == Some(&Token::Symbol(b'.')) {
        let schema_is_catalog = match first {
            Token::Word(word) => word.eq_ignore_ascii_case("pg_catalog"),
            Token::Quoted(word) => word == "pg_catalog",
            Token::Symbol(_) => false,
        };
        base = match tokens.get(index + 1) {
            Some(token @ (Token::Word(_) | Token::Quoted(_))) => *token,
            other => return Err(syntax(other)),
        };
        index += 2;
        match first {
            Token::Word(word) => lowered(&mut out, word),
            Token::Quoted(word) => unquoted(&mut out, word),
            Token::Symbol(_) => {}
        }
        schema_len = out.len();
        let _ = out.write_char('.');
        if schema_is_catalog {
            catalog_prefix = out.len();
        }
    }
    let quoted = matches!(base, Token::Quoted(_));
    match base {
        Token::Word(word) => lowered(&mut out, word),
        Token::Quoted("char") => {
            let _ = out.write_str("\"char\"");
        }
        Token::Quoted(word) => unquoted(&mut out, word),
        Token::Symbol(_) => {}
    }
    let mut array = false;
    while let Some(token) = tokens.get(index) {
        match token {
            Token::Word(word) if !quoted && !array => {
                let _ = out.write_char(' ');
                lowered(&mut out, word);
                index += 1;
            }
            Token::Symbol(b'(') => {
                // A type modifier names the same type.
                let close = tokens[index..]
                    .iter()
                    .position(|token| *token == Token::Symbol(b')'))
                    .ok_or_else(|| syntax(None))?;
                index += close + 1;
            }
            Token::Symbol(b'[') => {
                let mut next = index + 1;
                if matches!(tokens.get(next), Some(Token::Word(bound)) if bound.bytes().all(|byte| byte.is_ascii_digit()))
                {
                    next += 1;
                }
                if tokens.get(next) != Some(&Token::Symbol(b']')) {
                    return Err(syntax(tokens.get(next)));
                }
                array = true;
                index = next + 1;
            }
            other => return Err(syntax(Some(other))),
        }
    }
    if array {
        let _ = out.write_str("[]");
    }
    if out.is_truncated() {
        return Err(too_long());
    }
    let normalized = crate::util::StackStr::from_str(&out.as_str()[catalog_prefix..]);
    Ok((
        normalized,
        WrittenTypeDisplay {
            text: out,
            schema_len,
        },
    ))
}

/// The OID of a built-in `pg_catalog` type named by a normalized spelling:
/// a modeled column type, a pseudo-type, or any other `pg_type` row
/// (`_cstring`, `anyelement`, a catalog's row type), with `[]` naming the
/// element's array type.
pub(crate) fn builtin_type_oid_by_name(name: &str) -> Option<i32> {
    if matches!(
        name,
        "serial" | "serial2" | "serial4" | "serial8" | "smallserial" | "bigserial"
    ) {
        return None;
    }
    if let Some(ctype) = ColType::from_sql_name(name) {
        return ctype.try_oid();
    }
    let rows = super::catalog::builtin_type_rows();
    let row = |name: &str| rows.iter().find(|row| row.name == name);
    if let Some(element) = name.strip_suffix("[]") {
        let element = builtin_type_oid_by_name(element)?;
        let array = rows.iter().find(|row| row.oid == element)?.array;
        return (array != 0).then_some(array);
    }
    let name = if name == "\"char\"" { "char" } else { name };
    row(name).map(|row| row.oid)
}

/// `'typename'::regtype` for a built-in type: the modifier is ignored and the
/// serial pseudo-names are not types (42704), as in PostgreSQL.
pub(crate) fn regtype_of_name<'a>(spelled: &str, arena: &'a Arena) -> Result<Datum<'a>, SqlError> {
    let (normalized, display) = written_type_name(spelled)?;
    regtype_of_normalized_name(normalized.as_str(), display.text.as_str(), arena)
}

/// [`regtype_of_name`] for a name the SQL parser already normalized.
pub(crate) fn regtype_of_normalized_name<'a>(
    normalized: &str,
    written: &str,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let referenced_oid = builtin_type_oid_by_name(normalized).ok_or_else(|| {
        sql_err!(
            sqlstate::UNDEFINED_OBJECT,
            "type \"{}\" does not exist",
            written
        )
    })?;
    regtype_of_oid(i64::from(referenced_oid), arena)
}

/// PostgreSQL's `can_coerce_type` refusal of an array cast to `anynonarray`
/// or `anycompatiblenonarray`.
fn reject_polymorphic_array(source_oid: i32, type_name: &str) -> Result<(), SqlError> {
    match crate::sql::exec::coltype_of_oid(source_oid) {
        Some(source @ ColType::Array(_)) => Err(sql_err!(
            sqlstate::CANNOT_COERCE,
            "cannot cast type {} to {}",
            source.name(),
            type_name
        )),
        _ => Ok(()),
    }
}

/// A cast to `cstring`, `unknown` or `"any"`. PostgreSQL converts a string
/// value or an untyped literal to `cstring` through its output, keeps an
/// untyped literal as `unknown`, and treats `"any"` as no conversion; other
/// sources fail with `42846`, and the remaining pseudo-types refuse an
/// untyped literal (`NULL` included) in their input function.
fn pseudo_type_cast<'a>(
    kind: super::types::PseudoType,
    value: Datum<'a>,
    source_oid: i32,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    use super::types::{PseudoType, oid};
    let accepted = match kind {
        PseudoType::Any => return Ok(value),
        PseudoType::Cstring => matches!(
            source_oid,
            oid::UNKNOWN | oid::TEXT | oid::VARCHAR | oid::BPCHAR | oid::NAME | oid::CSTRING
        ),
        PseudoType::Unknown => source_oid == oid::UNKNOWN,
        // An untyped literal or a string, converted through I/O, reaches the
        // input function, which refuses every value; another source has no
        // coercion path.
        _ if matches!(
            source_oid,
            oid::UNKNOWN | oid::TEXT | oid::VARCHAR | oid::BPCHAR | oid::NAME
        ) =>
        {
            return Err(cast::pseudo_type_value(kind));
        }
        _ => false,
    };
    if !accepted {
        return Err(sql_err!(
            sqlstate::CANNOT_COERCE,
            "cannot cast type {} to {}",
            crate::sql::exec::coltype_of_oid(source_oid).map_or("record", ColType::name),
            kind.display_name()
        ));
    }
    cast_to(value, ColType::Text, arena)
}

/// `format_type` of a built-in `pg_type` row that no routine or column type
/// names: arrays print as their element with `[]`, other names as quoted
/// identifiers.
fn builtin_row_type_display(type_oid: i32, arena: &Arena) -> Result<Option<&str>, SqlError> {
    let rows = super::catalog::builtin_type_rows();
    let Ok(index) = rows.binary_search_by_key(&type_oid, |row| row.oid) else {
        return Ok(None);
    };
    let row = &rows[index];
    if row.category == b'A' && row.element != 0 && row.name.starts_with('_') {
        let Some(Datum::Regtype { name, .. }) =
            Some(regtype_of_oid(i64::from(row.element), arena)?)
        else {
            return Ok(None);
        };
        let mut text = crate::util::StackStr::<200>::new();
        use core::fmt::Write as _;
        let _ = write!(text, "{name}[]");
        return arena
            .alloc_str(text.as_str())
            .map(Some)
            .map_err(|_| arena_full());
    }
    arena
        .alloc_str(quote_identifier(row.name).as_str())
        .map(Some)
        .map_err(|_| arena_full())
}

pub(crate) fn type_name_of_pub(d: &Datum) -> &'static str {
    type_name_of(d)
}

/// Resolves textual input against the selected enum's durable identity.
fn coerce_enum_value<'a>(
    slot: crate::storage::TypeCreation,
    value: Datum<'a>,
    hooks: &EvalHooks<'_, 'a>,
    arena: &'a Arena,
) -> Result<Datum<'a>, SqlError> {
    let label = match value {
        Datum::Text(s) => s,
        Datum::Bpchar(s) => s.trim_end_matches(' '),
        _ => return Ok(value),
    };
    // Without catalog access the label cannot be checked; a context-free
    // constant probe leaves this to execution.
    let catalog = hooks.catalog.ok_or_else(|| {
        sql_err!(
            sqlstate::FEATURE_NOT_SUPPORTED,
            "enum input requires catalog access"
        )
    })?;
    let Some(sort) = catalog.enum_label_sort(slot, label)? else {
        return Err(sql_err!(
            sqlstate::INVALID_TEXT_REPRESENTATION,
            "invalid input value for enum: \"{}\"",
            label
        ));
    };
    Ok(Datum::Enum {
        slot,
        member: catalog.enum_member_identity(slot, label)?,
        sort,
        label: arena.alloc_str(label).map_err(|_| arena_full())?,
    })
}

fn coerce_enum_literal<'a>(
    l: Datum<'a>,
    r: Datum<'a>,
    l_unknown: bool,
    r_unknown: bool,
    hooks: &EvalHooks<'_, 'a>,
    arena: &'a Arena,
) -> Result<(Datum<'a>, Datum<'a>), SqlError> {
    match (l, r) {
        (Datum::Enum { slot, .. }, _) if r_unknown => {
            Ok((l, coerce_enum_value(slot, r, hooks, arena)?))
        }
        (_, Datum::Enum { slot, .. }) if l_unknown => {
            Ok((coerce_enum_value(slot, l, hooks, arena)?, r))
        }
        _ => Ok((l, r)),
    }
}

fn type_name_of(d: &Datum) -> &'static str {
    match d {
        Datum::Array { element, .. } => element.array_name(),
        Datum::Int2Vector { .. } => "int2vector",
        Datum::OidVector { .. } => "oidvector",
        Datum::Null => "unknown",
        Datum::PgDdlCommand => "pg_ddl_command",
        Datum::PgNodeTree(_) => "pg_node_tree",
        Datum::Bool(_) => "boolean",
        Datum::Int2(_) => "smallint",
        Datum::Int4(_) => "integer",
        Datum::Oid(_) => "oid",
        Datum::Xid8(_) => "xid8",
        Datum::Snapshot { legacy: false, .. } => "pg_snapshot",
        Datum::Snapshot { legacy: true, .. } => "txid_snapshot",
        Datum::PgLsn(_) => "pg_lsn",
        Datum::Money(_) => "money",
        Datum::Tid(_) => "tid",
        Datum::Cid(_) => "cid",
        Datum::Int8(_) => "bigint",
        Datum::Float4(_) => "real",
        Datum::Float8(_) => "double precision",
        Datum::Char(_) => "\"char\"",
        Datum::Numeric(_) => "numeric",
        Datum::Text(_) => "text",
        Datum::AclItem(_) => "aclitem",
        Datum::Bpchar(_) => "character",
        Datum::Regtype { .. } => "regtype",
        Datum::RegObject { type_oid, .. } => match *type_oid {
            crate::sql::types::oid::REGPROC => "regproc",
            crate::sql::types::oid::REGPROCEDURE => "regprocedure",
            crate::sql::types::oid::REGOPER => "regoper",
            crate::sql::types::oid::REGOPERATOR => "regoperator",
            crate::sql::types::oid::REGCLASS => "regclass",
            crate::sql::types::oid::REGNAMESPACE => "regnamespace",
            crate::sql::types::oid::REGROLE => "regrole",
            crate::sql::types::oid::REGCONFIG => "regconfig",
            crate::sql::types::oid::REGDICTIONARY => "regdictionary",
            crate::sql::types::oid::REGCOLLATION => "regcollation",
            _ => "regobject",
        },
        Datum::Date(_) => "date",
        Datum::Timestamp(_) => "timestamp without time zone",
        Datum::Timestamptz(_) => "timestamp with time zone",
        Datum::Time(_) => "time without time zone",
        Datum::Timetz(..) => "time with time zone",
        Datum::Interval(_) => "interval",
        Datum::Json { jsonb: false, .. } => "json",
        Datum::Json { jsonb: true, .. } => "jsonb",
        Datum::Xml(_) => "xml",
        Datum::JsonPath(_) => "jsonpath",
        Datum::TsVector(_) => "tsvector",
        Datum::TsQuery(_) => "tsquery",
        Datum::Uuid(_) => "uuid",
        Datum::Bytea(_) => "bytea",
        Datum::Range { kind, .. } => kind.name(),
        Datum::Bit { varying: false, .. } => "bit",
        Datum::Bit { varying: true, .. } => "bit varying",
        Datum::Multirange { kind, .. } => kind.multirange_name(),
        Datum::Inet(_) => "inet",
        Datum::Cidr(_) => "cidr",
        Datum::Macaddr(_) => "macaddr",
        Datum::Macaddr8(_) => "macaddr8",
        Datum::Geometry { kind, .. } => kind.name(),
        Datum::Record(_) => "record",
        // The catalog-free diagnostic names the dynamic enum category.
        Datum::Enum { .. } => "enum",
        Datum::Composite { .. } | Datum::CompositeText { .. } => "record",
    }
}

fn as_i64(d: &Datum) -> Option<i64> {
    match d {
        Datum::Int2(x) => Some(i64::from(*x)),
        Datum::Int4(x) => Some(i64::from(*x)),
        Datum::Oid(x) => Some(i64::from(*x)),
        Datum::Int8(x) => Some(*x),
        _ => None,
    }
}

fn as_f64(d: &Datum) -> Option<f64> {
    if let Datum::Numeric(n) = d {
        return Some(n.to_f64());
    }
    match d {
        Datum::Int2(x) => Some(f64::from(*x)),
        Datum::Int4(x) => Some(f64::from(*x)),
        Datum::Int8(x) => Some(*x as f64),
        Datum::Float4(x) => Some(f64::from(*x)),
        Datum::Float8(x) => Some(*x),
        _ => None,
    }
}

fn overflow(what: &'static str) -> SqlError {
    sql_err!(sqlstate::NUMERIC_OUT_OF_RANGE, "{} out of range", what)
}

/// PostgreSQL's out-of-range error for a *text* value that names the value and
/// the type — distinct from [`overflow`], which a value-to-value cast raises
/// without a value. `'3000000000'::int4` gets this; `(big::int8)::int4` gets
/// the other.
pub(crate) fn out_of_range(value: &str, target: &'static str) -> SqlError {
    sql_err!(
        sqlstate::NUMERIC_OUT_OF_RANGE,
        "value \"{}\" is out of range for type {}",
        value,
        target
    )
}

fn division_by_zero() -> SqlError {
    sql_err!(sqlstate::DIVISION_BY_ZERO, "division by zero")
}

pub(crate) fn sequence_data_oid(value: Datum<'_>) -> Result<Option<i32>, SqlError> {
    match value {
        Datum::Oid(oid) => Ok(Some(oid as i32)),
        Datum::Int4(oid) => Ok(Some(oid)),
        Datum::Null => Ok(None),
        _ => Err(sql_err!(
            sqlstate::UNDEFINED_FUNCTION,
            "function pg_get_sequence_data does not exist for the supplied argument type"
        )),
    }
}

/// PostgreSQL's error for a cast with no conversion path, naming both types
/// as `format_type` does.
fn cast_unsupported(from: &Datum, to: &str) -> SqlError {
    sql_err!(
        sqlstate::CANNOT_COERCE,
        "cannot cast type {} to {}",
        type_name_of(from),
        to
    )
}

fn bad_text(s: &str, target: &'static str) -> SqlError {
    sql_err!(
        sqlstate::INVALID_TEXT_REPRESENTATION,
        "invalid input syntax for type {}: \"{}\"",
        target,
        s
    )
}

pub(crate) fn arena_full() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "statement too large for SQL arena"
    )
}

#[cfg(all(
    test,
    not(all(miri, feature = "miri-ownership")),
    not(feature = "sql-fixture-suite")
))]
mod tests {
    use super::*;
    use crate::mem::Budget;
    use crate::sql::ast::{SelectItem, Stmt};
    use crate::sql::parser::Parser;

    fn eval_one<'a>(arena: &'a Arena, text: &'a str) -> Result<Datum<'a>, SqlError> {
        let mut p = Parser::new(text, arena).unwrap();
        let Stmt::Select(s) = p.next_stmt().unwrap().unwrap() else {
            panic!()
        };
        let SelectItem::Expr { expression, .. } = s.items[0] else {
            panic!()
        };
        eval(expression, arena, NO_PARAMS, &NoColumns)
    }

    fn with_arena(f: impl FnOnce(&Arena)) {
        let mut budget = Budget::new(1 << 20);
        let arena = Arena::new(&mut budget, "test", 1 << 18).unwrap();
        f(&arena);
    }

    #[test]
    fn routine_input_collation_preserves_explicit_and_indeterminate_arguments() {
        use crate::sql::ast::Collation;
        with_arena(|arena| {
            crate::mem::guard::forbid_alloc(|| {
                for (source, expected) in [
                    ("'a'", Collation::Default),
                    ("42", Collation::None),
                    ("'a' COLLATE \"C\"", Collation::C),
                    ("'a' COLLATE \"POSIX\"", Collation::Posix),
                ] {
                    let expression = crate::sql::parser::parse_expression(source, arena).unwrap();
                    assert_eq!(
                        routine_input_collation(&[expression], &NoColumns, None).unwrap(),
                        expected
                    );
                }
                struct Columns;
                impl<'a> ColumnLookup<'a> for Columns {
                    fn lookup(&self, _: Option<&str>, _: &str) -> Result<Datum<'a>, SqlError> {
                        panic!("collation inference must not evaluate an argument")
                    }
                    fn col_type(&self, _: Option<&str>, _: &str) -> Option<ColType> {
                        Some(ColType::Text)
                    }
                    fn collation(&self, _: Option<&str>, name: &str) -> Collation {
                        if name == "c" {
                            Collation::C
                        } else {
                            Collation::Posix
                        }
                    }
                }
                let c = Expr::Column {
                    qualifier: None,
                    name: "c",
                };
                let posix = Expr::Column {
                    qualifier: None,
                    name: "posix",
                };
                assert_eq!(
                    routine_input_collation(&[&c, &posix], &Columns, None).unwrap(),
                    Collation::None
                );
                assert_eq!(
                    routine_input_collation(&[&c, &posix, &c], &Columns, None).unwrap(),
                    Collation::None
                );
                let explicit =
                    crate::sql::parser::parse_expression("'a' COLLATE \"C\"", arena).unwrap();
                assert_eq!(
                    routine_input_collation(&[&c, &posix, explicit], &Columns, None).unwrap(),
                    Collation::C
                );
                let derived = routine_argument_collation(explicit, &Columns, None).unwrap();
                assert!(DerivedCollation::for_input_type(derived, ColType::Int4).is_none());
                assert_eq!(
                    DerivedCollation::for_input_type(None, ColType::Text)
                        .unwrap()
                        .input_collation(),
                    Collation::Default
                );
            });
        });
    }

    #[test]
    fn formal_parameter_collations_restore_and_yield_to_columns_without_reading_values() {
        use crate::sql::ast::{Collation, ParameterSource};
        let formal = [crate::storage::RoutineArgumentDef {
            name: crate::storage::SqlName::parse("input").unwrap(),
            ctype: ColType::Text,
            user_type: None,
        }];
        struct Columns;
        impl<'a> ColumnLookup<'a> for Columns {
            fn lookup(&self, _: Option<&str>, _: &str) -> Result<Datum<'a>, SqlError> {
                panic!("collation inference must not read row values")
            }
            fn col_type(&self, _: Option<&str>, name: &str) -> Option<ColType> {
                Some(if name == "integer" {
                    ColType::Int4
                } else {
                    ColType::Text
                })
            }
            fn collation(&self, _: Option<&str>, name: &str) -> Collation {
                if name == "integer" {
                    Collation::None
                } else {
                    Collation::Posix
                }
            }
        }
        crate::mem::guard::forbid_alloc(|| {
            let _outer =
                super::super::exec::enter_routine_parameter_types(&formal, None, Collation::C)
                    .unwrap();
            let positional = Expr::Param(1);
            let named = Expr::RoutineParam {
                qualifier: None,
                name: "input",
                index: 1,
                source: ParameterSource::SqlRoutine,
            };
            assert_eq!(
                routine_input_collation(&[&positional], &NoColumns, None).unwrap(),
                Collation::C
            );
            assert_eq!(
                routine_input_collation(&[&named], &NoColumns, None).unwrap(),
                Collation::C
            );
            assert_eq!(
                routine_input_collation(&[&named], &Columns, None).unwrap(),
                Collation::Posix
            );
            let cursor = Expr::RoutineParam {
                qualifier: None,
                name: "input",
                index: 1,
                source: ParameterSource::PlpgsqlCursor(crate::sql::guc::VariableConflict::Error),
            };
            assert_eq!(
                routine_input_collation(&[&cursor], &Columns, None)
                    .unwrap_err()
                    .sqlstate,
                sqlstate::AMBIGUOUS_COLUMN
            );
            {
                let _inner = super::super::exec::enter_routine_parameter_types(
                    &formal,
                    None,
                    Collation::None,
                )
                .unwrap();
                assert_eq!(
                    routine_input_collation(&[&positional], &NoColumns, None).unwrap(),
                    Collation::Default
                );
            }
            assert_eq!(
                routine_input_collation(&[&positional], &NoColumns, None).unwrap(),
                Collation::C
            );
            super::super::exec::with_bound_parameter_types(
                &[super::super::types::oid::TEXT],
                || {
                    assert_eq!(
                        routine_input_collation(&[&positional], &NoColumns, None).unwrap(),
                        Collation::Default
                    );
                },
            );
            let integer = Expr::Column {
                qualifier: None,
                name: "integer",
            };
            assert_eq!(
                routine_input_collation(&[&integer, &Expr::Str("text")], &Columns, None).unwrap(),
                Collation::Default
            );
        });
    }

    #[test]
    fn catalog_operator_receives_argument_collation_without_evaluating_twice() {
        use crate::sql::ast::Collation;
        struct Operator(core::cell::Cell<Collation>, core::cell::Cell<usize>);
        impl CatalogAccess for Operator {
            fn type_schema_exists(&self, _: &str) -> bool {
                panic!("unexpected schema lookup in conversion metadata test")
            }
            fn relation_is_visible(&self, _: i32) -> Option<bool> {
                panic!("unexpected relation lookup in conversion metadata test")
            }
            fn type_is_visible(&self, _: i32) -> Option<bool> {
                panic!("unexpected type visibility lookup in conversion metadata test")
            }
            fn function_is_visible(&self, _: i32) -> Option<bool> {
                panic!("unexpected function visibility lookup in conversion metadata test")
            }
            fn collation_is_visible(&self, _: i32) -> Option<bool> {
                panic!("unexpected collation visibility lookup in conversion metadata test")
            }
            fn relation_is_publishable(&self, _: i32) -> Option<bool> {
                panic!("unexpected publication lookup in conversion metadata test")
            }
            fn index_def<'a>(
                &self,
                _: i32,
                _: i32,
                _: bool,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                panic!("unexpected index lookup in conversion metadata test")
            }
            fn constraint_def<'a>(
                &self,
                _: i32,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                panic!("unexpected constraint lookup in conversion metadata test")
            }
            fn partition_key_def<'a>(
                &self,
                _: i32,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                panic!("unexpected partition lookup in conversion metadata test")
            }
            fn relname<'a>(&self, _: i32, _: &'a Arena) -> Result<Option<&'a str>, SqlError> {
                panic!("unexpected relation name lookup in conversion metadata test")
            }
            fn reloid(&self, _: &str) -> Result<Option<i32>, SqlError> {
                panic!("unexpected relation identity lookup in conversion metadata test")
            }
            fn comment<'a>(
                &self,
                _: DescriptionTarget<'_>,
                _: u32,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                panic!("unexpected comment lookup in conversion metadata test")
            }

            fn has_operator_candidate(&self, name: &str) -> bool {
                name == "="
            }
            fn call_operator<'a>(
                &self,
                _: &str,
                arguments: [Datum<'a>; 2],
                _: [i32; 2],
                collation: Collation,
                _: [Collation; 2],
                _: OperatorNulls,
                _: &'a Arena,
            ) -> Result<Option<OperatorEvaluation<'a>>, SqlError> {
                self.0.set(collation);
                self.1.set(self.1.get() + 1);
                Ok(Some(OperatorEvaluation {
                    value: Datum::Bool(true),
                    first_argument: arguments[0],
                }))
            }
        }
        with_arena(|arena| {
            let catalog = Operator(
                core::cell::Cell::new(Collation::None),
                core::cell::Cell::new(0),
            );
            let hooks = EvalHooks {
                catalog: Some(&catalog),
                ..NO_HOOKS
            };
            crate::mem::guard::forbid_alloc(|| {
                let expression =
                    crate::sql::parser::parse_expression("('a' COLLATE \"C\") = 'b'", arena)
                        .unwrap();
                assert_eq!(
                    eval_full(expression, arena, NO_PARAMS, &NoColumns, &hooks).unwrap(),
                    Datum::Bool(true)
                );
                assert_eq!(catalog.0.get(), Collation::C);
                assert_eq!(catalog.1.get(), 1);
            });
        });
    }

    #[test]
    fn explicit_function_cast_moves_top_level_collation_outside_conversion() {
        use crate::sql::ast::Collation;
        struct Cast(core::cell::Cell<Collation>);
        impl CatalogAccess for Cast {
            fn type_schema_exists(&self, _: &str) -> bool {
                panic!("unexpected schema lookup in conversion metadata test")
            }
            fn relation_is_visible(&self, _: i32) -> Option<bool> {
                panic!("unexpected relation lookup in conversion metadata test")
            }
            fn type_is_visible(&self, _: i32) -> Option<bool> {
                panic!("unexpected type visibility lookup in conversion metadata test")
            }
            fn function_is_visible(&self, _: i32) -> Option<bool> {
                panic!("unexpected function visibility lookup in conversion metadata test")
            }
            fn collation_is_visible(&self, _: i32) -> Option<bool> {
                panic!("unexpected collation visibility lookup in conversion metadata test")
            }
            fn relation_is_publishable(&self, _: i32) -> Option<bool> {
                panic!("unexpected publication lookup in conversion metadata test")
            }
            fn index_def<'a>(
                &self,
                _: i32,
                _: i32,
                _: bool,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                panic!("unexpected index lookup in conversion metadata test")
            }
            fn constraint_def<'a>(
                &self,
                _: i32,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                panic!("unexpected constraint lookup in conversion metadata test")
            }
            fn partition_key_def<'a>(
                &self,
                _: i32,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                panic!("unexpected partition lookup in conversion metadata test")
            }
            fn relname<'a>(&self, _: i32, _: &'a Arena) -> Result<Option<&'a str>, SqlError> {
                panic!("unexpected relation name lookup in conversion metadata test")
            }
            fn reloid(&self, _: &str) -> Result<Option<i32>, SqlError> {
                panic!("unexpected relation identity lookup in conversion metadata test")
            }
            fn comment<'a>(
                &self,
                _: DescriptionTarget<'_>,
                _: u32,
                _: &'a Arena,
            ) -> Result<Option<&'a str>, SqlError> {
                panic!("unexpected comment lookup in conversion metadata test")
            }

            fn cast_defined<'a>(
                &self,
                source: i32,
                target: i32,
                target_type_mod: i32,
                _: Datum<'a>,
                context: DefinedCastContext,
                collation: Collation,
                _: &'a Arena,
                _sequences: Option<&dyn crate::sql::eval::SequenceAccess>,
            ) -> Result<Option<Datum<'a>>, SqlError> {
                if target == crate::sql::types::oid::TEXT {
                    return Ok(None);
                }
                assert_eq!(source, crate::sql::types::oid::TEXT);
                assert_eq!(target, crate::sql::types::oid::INT4);
                assert_eq!(context, DefinedCastContext::Explicit);
                assert_eq!(target_type_mod, -1);
                self.0.set(collation);
                Ok(Some(Datum::Int4(42)))
            }
        }
        with_arena(|arena| {
            let catalog = Cast(core::cell::Cell::new(Collation::None));
            let hooks = EvalHooks {
                catalog: Some(&catalog),
                ..NO_HOOKS
            };
            crate::mem::guard::forbid_alloc(|| {
                let expression = crate::sql::parser::parse_expression(
                    "('42'::text COLLATE \"C\")::integer",
                    arena,
                )
                .unwrap();
                assert_eq!(
                    eval_full(expression, arena, NO_PARAMS, &NoColumns, &hooks).unwrap(),
                    Datum::Int4(42)
                );
                assert_eq!(catalog.0.get(), Collation::Default);
            });
        });
    }

    #[test]
    fn builtin_dispatch_accepts_only_catalog_qualification() {
        with_arena(|arena| {
            for (name, expected) in [("pg_catalog.lower", "hello"), ("pg_catalog.upper", "HELLO")] {
                assert!(matches!(
                    call(name, &[&Expr::Str("Hello")], CallSyntax::ordinary(), arena,
                        NO_PARAMS, &NoColumns, &NO_HOOKS).unwrap(),
                    Datum::Text(value) if value == expected
                ));
            }
            assert!(matches!(
                call(
                    "pg_catalog.length",
                    &[&Expr::Str("Hello")],
                    CallSyntax::ordinary(),
                    arena,
                    NO_PARAMS,
                    &NoColumns,
                    &NO_HOOKS
                )
                .unwrap(),
                Datum::Int4(5)
            ));
            assert!(matches!(
                call(
                    "pg_catalog.abs",
                    &[&Expr::Int(-7)],
                    CallSyntax::ordinary(),
                    arena,
                    NO_PARAMS,
                    &NoColumns,
                    &NO_HOOKS
                )
                .unwrap(),
                Datum::Int4(7)
            ));
            for name in ["public.lower", "pg_catalog.missing_function"] {
                let error = call(
                    name,
                    &[&Expr::Str("Hello")],
                    CallSyntax::ordinary(),
                    arena,
                    NO_PARAMS,
                    &NoColumns,
                    &NO_HOOKS,
                )
                .unwrap_err();
                assert_eq!(error.sqlstate.as_str(), sqlstate::UNDEFINED_FUNCTION);
                assert!(error.message.as_str().contains(name));
            }
        });
    }

    #[test]
    fn cursor_array_type_analysis_visits_valid_nested_members_once() {
        let mut sql = String::from("ARRAY[1::double precision]");
        for _ in 0..24 {
            sql = format!("ARRAY[{sql},ARRAY[1]]");
        }
        let mut budget = Budget::new(1 << 20);
        let arena = Arena::new(&mut budget, "nested array types", 1 << 20).unwrap();
        let calls = core::cell::Cell::new(0usize);
        crate::mem::guard::forbid_alloc(|| {
            let expression = crate::sql::parser::parse_expression(&sql, &arena).unwrap();
            let Expr::Array(items) = expression else {
                panic!("array constructor");
            };
            let plan = array_constructor_type(
                items,
                None,
                &|item| {
                    calls.set(calls.get() + 1);
                    crate::sql::exec::infer_type_res(item, &crate::sql::exec::NoCols)
                        .map(|result| result.0)
                },
                &|_| None,
            )
            .unwrap();
            assert!(matches!(plan.element, ArrElem::Float8));
            assert!(
                calls.get() <= 64,
                "nested declarations were repeatedly resolved"
            );
        });
    }

    #[test]
    fn subquery_execution_short_circuits_and_keeps_nested_result_frames() {
        use core::cell::Cell;
        struct Queries(Cell<usize>);
        impl SubqueryExecution for Queries {
            fn evaluate<'a>(
                &self,
                expression: &Expr<'a>,
                arena: &'a Arena,
                _: &[Datum<'a>],
                _: &dyn ColumnLookup<'a>,
                _: Option<&dyn SequenceAccess>,
            ) -> Result<SubqueryResult<'a>, SqlError> {
                self.0.set(self.0.get() + 1);
                match expression {
                    Expr::Exists(_) => Ok(SubqueryResult::Scalar {
                        value: Datum::Bool(true),
                        witness: Datum::Bool(false),
                    }),
                    Expr::Subquery(_) => Ok(SubqueryResult::Scalar {
                        value: Datum::Int4(1),
                        witness: Datum::Int4(0),
                    }),
                    Expr::InSubquery { .. } => Ok(SubqueryResult::List(SubqueryList {
                        node: core::ptr::null(),
                        values: arena
                            .alloc_slice_copy(&[Datum::Int4(1), Datum::Int4(2)])
                            .map_err(|_| arena_full())?,
                        probe: None,
                        saw_null: false,
                        witness: Datum::Int4(0),
                        column_types: &[crate::sql::types::oid::INT4],
                        collations: &[],
                    })),
                    _ => panic!("unexpected subquery"),
                }
            }
        }
        let mut budget = Budget::new(1 << 16);
        let arena = Arena::new(&mut budget, "subquery expression frames", 1 << 16).unwrap();
        let queries = Queries(Cell::new(0));
        let hooks = EvalHooks {
            subquery_executor: Some(&queries),
            ..NO_HOOKS
        };
        crate::mem::guard::forbid_alloc(|| {
            for (sql, choose, expected, calls) in [
                ("$1 OR EXISTS (SELECT 1)", true, Datum::Bool(true), 0),
                ("$1 OR EXISTS (SELECT 1)", false, Datum::Bool(true), 1),
                (
                    "CASE WHEN $1 THEN 7 ELSE (SELECT 1) END",
                    true,
                    Datum::Int4(7),
                    0,
                ),
                (
                    "CASE WHEN $1 THEN 7 ELSE (SELECT 1) END",
                    false,
                    Datum::Int4(1),
                    1,
                ),
                ("(SELECT 1) IN (SELECT 1)", false, Datum::Bool(true), 2),
            ] {
                queries.0.set(0);
                let mark = arena.mark();
                let expression = crate::sql::parser::parse_expression(sql, &arena).unwrap();
                assert_eq!(
                    eval_full(
                        expression,
                        &arena,
                        &[Datum::Bool(choose)],
                        &NoColumns,
                        &hooks
                    )
                    .unwrap(),
                    expected
                );
                assert_eq!(queries.0.get(), calls);
                // Evaluation has consumed the parsed tree and every result frame.
                unsafe { arena.rewind_to(mark) };
            }
        });
    }

    #[test]
    fn arithmetic_matches_postgres() {
        with_arena(|a| {
            assert_eq!(eval_one(a, "SELECT 1 + 2 * 3").unwrap(), Datum::Int4(7));
            assert_eq!(eval_one(a, "SELECT 7 / 2").unwrap(), Datum::Int4(3));
            assert_eq!(eval_one(a, "SELECT 7 % 2").unwrap(), Datum::Int4(1));
            // Decimal literals are NUMERIC (as in PostgreSQL), so 7.0/2 is
            // numeric 3.5000000000000000, not float8.
            assert_eq!(
                eval_one(a, "SELECT 7.0 / 2").unwrap().to_string(),
                "3.5000000000000000"
            );
            assert_eq!(
                eval_one(a, "SELECT 7.0::float8 / 2").unwrap(),
                Datum::Float8(3.5)
            );
            assert_eq!(eval_one(a, "SELECT -(-5)").unwrap(), Datum::Int4(5));
            // int4 + int4 overflows like PostgreSQL (no silent widening);
            // int8 arithmetic carries the value.
            assert_eq!(
                eval_one(a, "SELECT 2147483647 + 1").unwrap_err().sqlstate,
                "22003"
            );
            assert_eq!(
                eval_one(a, "SELECT 2147483647::bigint + 1").unwrap(),
                Datum::Int8(2147483648)
            );
        });
    }

    #[test]
    fn division_by_zero_is_22012() {
        with_arena(|a| {
            for q in ["SELECT 1/0", "SELECT 1.0/0", "SELECT 1%0"] {
                let err = eval_one(a, q).unwrap_err();
                assert_eq!(err.sqlstate, "22012", "{q}");
            }
        });
    }

    #[test]
    fn int8_overflow_is_22003() {
        with_arena(|a| {
            let err = eval_one(a, "SELECT 9223372036854775807 + 1").unwrap_err();
            assert_eq!(err.sqlstate, "22003");
        });
    }

    #[test]
    fn three_valued_logic() {
        with_arena(|a| {
            assert_eq!(
                eval_one(a, "SELECT NULL AND FALSE").unwrap(),
                Datum::Bool(false)
            );
            assert_eq!(eval_one(a, "SELECT NULL AND TRUE").unwrap(), Datum::Null);
            assert_eq!(
                eval_one(a, "SELECT NULL OR TRUE").unwrap(),
                Datum::Bool(true)
            );
            assert_eq!(eval_one(a, "SELECT NULL OR FALSE").unwrap(), Datum::Null);
            assert_eq!(eval_one(a, "SELECT NOT NULL::bool").unwrap(), Datum::Null);
            assert_eq!(eval_one(a, "SELECT 1 = NULL").unwrap(), Datum::Null);
            assert_eq!(
                eval_one(a, "SELECT NULL IS NULL").unwrap(),
                Datum::Bool(true)
            );
        });
    }

    #[test]
    fn comparisons_and_concat() {
        with_arena(|a| {
            assert_eq!(eval_one(a, "SELECT 1 < 2").unwrap(), Datum::Bool(true));
            assert_eq!(eval_one(a, "SELECT 2.5 >= 2").unwrap(), Datum::Bool(true));
            assert_eq!(
                eval_one(a, "SELECT 'abc' < 'abd'").unwrap(),
                Datum::Bool(true)
            );
            assert_eq!(
                eval_one(a, "SELECT 'a' || 'b' || 'c'").unwrap(),
                Datum::Text("abc")
            );
            assert_eq!(
                eval_one(a, "SELECT 'n=' || 42").unwrap(),
                Datum::Text("n=42")
            );
            assert_eq!(eval_one(a, "SELECT 'x' || NULL").unwrap(), Datum::Null);
        });
    }

    #[test]
    fn casts() {
        with_arena(|a| {
            assert_eq!(eval_one(a, "SELECT '42'::int").unwrap(), Datum::Int4(42));
            assert_eq!(eval_one(a, "SELECT 42::bigint").unwrap(), Datum::Int8(42));
            assert_eq!(eval_one(a, "SELECT 2.7::int").unwrap(), Datum::Int4(3));
            assert_eq!(
                eval_one(a, "SELECT true::text").unwrap(),
                Datum::Text("true")
            );
            assert_eq!(eval_one(a, "SELECT 'on'::bool").unwrap(), Datum::Bool(true));
            assert_eq!(eval_one(a, "SELECT 'y'::bool").unwrap(), Datum::Bool(true));
            assert_eq!(
                eval_one(a, "SELECT 'of'::bool").unwrap(),
                Datum::Bool(false)
            );
            assert_eq!(
                eval_one(a, "SELECT '2.5'::float8").unwrap(),
                Datum::Float8(2.5)
            );
            let err = eval_one(a, "SELECT 'zap'::int").unwrap_err();
            assert_eq!(err.sqlstate, "22P02");
            let err = eval_one(a, "SELECT 1::geometry").unwrap_err();
            assert_eq!(err.sqlstate, "42704");
        });
    }

    #[test]
    fn minimum_bigint_remainder_negative_one_is_zero() {
        with_arena(|arena| {
            assert_eq!(
                eval_one(arena, "SELECT (-9223372036854775808)::int8 % (-1)::int8").unwrap(),
                Datum::Int8(0)
            );
        });
    }

    #[test]
    fn sqlstate_is_a_validated_fixed_value() {
        assert_eq!(SqlState::parse("ZX123").unwrap().as_str(), "ZX123");
        assert!(SqlState::parse("00000").unwrap().is_successful_completion());
        for invalid in ["", "2201", "220123", "22p02", "22-02"] {
            assert!(SqlState::parse(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn whole_row_argument_types_do_not_read_values() {
        struct SchemaOnly;
        impl<'a> ColumnLookup<'a> for SchemaOnly {
            fn lookup(&self, _: Option<&str>, _: &str) -> Result<Datum<'a>, SqlError> {
                panic!("type inference must not read a row");
            }

            fn col_type(&self, qualifier: Option<&str>, name: &str) -> Option<ColType> {
                (qualifier == Some("rt") && name == "a").then_some(ColType::Int4)
            }

            fn whole_row_type(&self, table: &str) -> Option<ColType> {
                (table == "rt").then_some(ColType::Record)
            }
        }
        let base = Expr::Column {
            qualifier: None,
            name: "rt",
        };
        let field = Expr::Field {
            base: &base,
            field: "a",
        };
        crate::mem::guard::forbid_alloc(|| {
            assert_eq!(
                crate::sql::exec::infer_type_res(
                    &field,
                    &RuntimeColumnTypes {
                        row: &SchemaOnly,
                        catalog: None
                    }
                )
                .unwrap(),
                (crate::sql::types::oid::INT4, 4)
            );
            assert_eq!(
                crate::sql::exec::infer_type_res(
                    &base,
                    &RuntimeColumnTypes {
                        row: &SchemaOnly,
                        catalog: None
                    }
                )
                .unwrap(),
                (crate::sql::types::oid::RECORD, -1)
            );
        });
    }

    #[test]
    fn empty_scope_qualified_references_report_missing_from_entries() {
        use crate::sql::exec::ColTypeResolver as _;
        struct Hidden;
        impl crate::sql::exec::ColTypeResolver for Hidden {
            fn resolve(&self, _: Option<&str>, _: &str) -> Result<ColType, SqlError> {
                Err(sql_err!(
                    sqlstate::UNDEFINED_TABLE,
                    "invalid reference to FROM-clause entry for table \"pg_class\""
                ))
            }
        }
        impl<'a> ColumnLookup<'a> for Hidden {
            fn lookup(&self, _: Option<&str>, _: &str) -> Result<Datum<'a>, SqlError> {
                Err(sql_err!(
                    sqlstate::UNDEFINED_TABLE,
                    "invalid reference to FROM-clause entry for table \"pg_class\""
                ))
            }
        }
        with_arena(|arena| {
            crate::mem::guard::forbid_alloc(|| {
                for (qualifier, state, message) in [
                    (
                        None,
                        sqlstate::UNDEFINED_COLUMN,
                        "column \"value\" does not exist",
                    ),
                    (
                        Some("missing"),
                        sqlstate::UNDEFINED_TABLE,
                        "missing FROM-clause entry for table \"missing\"",
                    ),
                    (
                        Some("a.b"),
                        sqlstate::UNDEFINED_TABLE,
                        "missing FROM-clause entry for table \"a.b\"",
                    ),
                ] {
                    let described = crate::sql::exec::NoCols
                        .resolve(qualifier, "value")
                        .unwrap_err();
                    let evaluated = NoColumns.lookup(qualifier, "value").unwrap_err();
                    assert_eq!(described.sqlstate, state);
                    assert_eq!(evaluated.sqlstate, state);
                    assert_eq!(described.message.as_str(), message);
                    assert_eq!(evaluated.message.as_str(), message);
                }
                let reference = Expr::SchemaColumn {
                    schema: "pg_catalog",
                    table: "pg_class",
                    name: "relname",
                };
                let described =
                    crate::sql::exec::infer_type_res(&reference, &crate::sql::exec::NoCols)
                        .unwrap_err();
                let evaluated =
                    eval_full(&reference, arena, NO_PARAMS, &NoColumns, &NO_HOOKS).unwrap_err();
                for error in [described, evaluated] {
                    assert_eq!(error.sqlstate, sqlstate::UNDEFINED_TABLE);
                    assert_eq!(
                        error.message.as_str(),
                        "missing FROM-clause entry for table \"pg_class\""
                    );
                }
                let described = crate::sql::exec::infer_type_res(&reference, &Hidden).unwrap_err();
                let evaluated =
                    eval_full(&reference, arena, NO_PARAMS, &Hidden, &NO_HOOKS).unwrap_err();
                for error in [described, evaluated] {
                    assert_eq!(error.sqlstate, sqlstate::UNDEFINED_TABLE);
                    assert_eq!(
                        error.message.as_str(),
                        "invalid reference to FROM-clause entry for table \"pg_class\""
                    );
                }
            })
        });
    }
}
