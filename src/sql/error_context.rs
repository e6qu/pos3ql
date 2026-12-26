//! PostgreSQL's error context: the `CONTEXT` lines (ErrorResponse `W`) that
//! name each procedural statement, routine and query active when an error or
//! notice is raised, and the internal query (`q`, `p`) that positions an
//! error inside a query a routine runs.
//!
//! PostgreSQL computes context while raising an error, from callbacks pushed
//! by every active routine and query. Here each active routine or query is a
//! [`Frame`] linked through the Rust stack the same way. Errors propagate as
//! values, so the first frame an error leaves records the context of the
//! whole active stack in a worker-local snapshot keyed by the error's
//! SQLSTATE and message; frames further out see the snapshot is taken. The
//! wire responder and exception handlers take the snapshot with the error.

use core::cell::{Cell, RefCell};
use core::fmt::{self, Write};

use crate::sql::eval::{SqlError, SqlState, sqlstate};
use crate::util::StackStr;

/// The longest context an error reports. A longer context, such as one from
/// very deep recursion, is reported as a 54000 error naming this bound.
pub(crate) const CONTEXT_BYTES: usize = 64 * 1024;

/// The longest internal query an error reports, under the same rule.
pub(crate) const INTERNAL_QUERY_BYTES: usize = 64 * 1024;

/// One active routine or query.
pub(crate) trait Frame {
    /// The text an error's cursor is positioned in while this frame runs, if
    /// a positioned error becomes this frame's internal query.
    fn query(&self) -> Option<&str> {
        None
    }

    /// Writes this frame's context line, or nothing when PostgreSQL adds
    /// none. `positioned` says the error's cursor became this frame's
    /// internal query position.
    fn write_line(&self, out: &mut dyn Write, positioned: bool) -> fmt::Result;

    /// The text of the assignment statement this frame is running, whose
    /// expressions PostgreSQL evaluates as one query.
    fn assignment(&self) -> Option<&str> {
        None
    }

    /// For a PL/pgSQL invocation: the statement it runs when a `STRICT`
    /// failure there reports its parameters, else `Some(None)`. Other frames
    /// answer `None`.
    fn strict_parameters(&self) -> Option<Option<&str>> {
        None
    }

    /// Names the dynamic query this frame runs; false if it runs none.
    fn begin_dynamic(&self, _text: *const str) -> bool {
        false
    }

    /// Whether this frame writes no line for an error with a cursor.
    fn omitted_when_positioned(&self) -> bool {
        false
    }

    /// Blames the error about to be raised on the routine body's statement
    /// `index` (one-based), as PostgreSQL's `error_query_index` does.
    fn blame_statement(&self, _index: usize) {}

    /// Whether this frame is a SQL function body's validation at CREATE.
    fn is_body_validation(&self) -> bool {
        false
    }

    /// Whether this frame is a query a procedural statement runs, which
    /// PostgreSQL's SPI names only while it parses, plans and executes it.
    fn is_statement_query(&self) -> bool {
        false
    }

    /// Whether this frame is the planner simplifying the query of the frame
    /// outside it, as `inline_function` does.
    fn plans(&self) -> bool {
        false
    }

    /// Marks the error being recorded as raised while planning this frame's
    /// query.
    fn mark_planned(&self) {}
}

/// A dynamic query (`EXECUTE`) whose text is known once its string has been
/// evaluated: `SQL statement "..."` from then on.
pub(crate) struct DynamicQueryFrame {
    text: Cell<Option<*const str>>,
    /// A `FOR` loop reads the query's rows from a cursor, whose fetches
    /// PostgreSQL's SPI runs without naming the query: only an error raised
    /// planning it adds the line.
    fetched: bool,
    /// The error being recorded was raised planning the query.
    planned: Cell<bool>,
}

impl DynamicQueryFrame {
    pub(crate) const fn new(fetched: bool) -> Self {
        Self {
            text: Cell::new(None),
            fetched,
            planned: Cell::new(false),
        }
    }

    /// The query's text, once its string has been evaluated.
    pub(crate) fn query_text(&self) -> Option<&str> {
        self.text()
    }

    /// Marks the error about to be recorded as raised while planning.
    pub(crate) fn planned(&self) {
        self.planned.set(true);
    }

    fn text(&self) -> Option<&str> {
        // `begin_dynamic` stores a query that lives until the statement ends,
        // which outlasts this frame.
        self.text.get().map(|text| unsafe { &*text })
    }
}

impl Frame for DynamicQueryFrame {
    fn query(&self) -> Option<&str> {
        self.text()
    }

    fn write_line(&self, out: &mut dyn Write, positioned: bool) -> fmt::Result {
        match self.text() {
            Some(text) if !positioned && (!self.fetched || self.planned.get()) => {
                write!(out, "SQL statement \"{text}\"")
            }
            _ => Ok(()),
        }
    }

    fn begin_dynamic(&self, text: *const str) -> bool {
        self.text.set(Some(text));
        true
    }

    fn is_statement_query(&self) -> bool {
        true
    }

    fn mark_planned(&self) {
        self.planned();
    }
}

/// Names `text` as the query of the innermost frame when it is a
/// [`DynamicQueryFrame`], and positions analysis errors in it.
pub(crate) fn begin_dynamic_query(text: &str) {
    let node = HEAD.with(Cell::get);
    // Linked nodes and frames outlive their links.
    if !node.is_null() && unsafe { &*(*node).frame }.begin_dynamic(text) {
        crate::sql::error_position::set_internal_source(text);
    }
}

/// How PostgreSQL describes a query a procedural statement runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryMode {
    /// `SQL statement "..."`.
    Statement,
    /// `PL/pgSQL expression "..."`.
    Expression,
    /// `PL/pgSQL assignment "..."`.
    Assignment,
}

/// A query a procedural statement runs. PostgreSQL evaluates a simple
/// expression (one value, no table, subquery, aggregate or set-returning
/// call) without its query machinery, so an error raised while one runs
/// adds no line for it; analysis errors still report it as the internal
/// query.
pub(crate) struct QueryFrame<'a> {
    text: &'a str,
    mode: QueryMode,
    simple: bool,
    /// The error being recorded was raised planning the query.
    planned: Cell<bool>,
}

impl<'a> QueryFrame<'a> {
    pub(crate) const fn new(text: &'a str, mode: QueryMode, simple: bool) -> Self {
        Self {
            text,
            mode,
            simple,
            planned: Cell::new(false),
        }
    }

    /// Marks the error about to be recorded as raised while planning, when a
    /// simple expression is named like any other query.
    pub(crate) fn planned(&self) {
        self.planned.set(true);
    }

    /// Whether the error being recorded was raised while planning.
    pub(crate) fn is_planned(&self) -> bool {
        self.planned.get()
    }
}

impl Frame for QueryFrame<'_> {
    fn query(&self) -> Option<&str> {
        Some(self.text)
    }

    fn write_line(&self, out: &mut dyn Write, positioned: bool) -> fmt::Result {
        if positioned || (self.simple && !self.planned.get()) {
            return Ok(());
        }
        let what = match self.mode {
            QueryMode::Statement => "SQL statement",
            QueryMode::Expression => "PL/pgSQL expression",
            QueryMode::Assignment => "PL/pgSQL assignment",
        };
        write!(out, "{what} \"{}\"", self.text)
    }

    fn is_statement_query(&self) -> bool {
        true
    }

    fn mark_planned(&self) {
        self.planned();
    }
}

/// A SQL-language function's body: `SQL function "f" statement N`, or
/// `during startup` before its first statement runs.
pub(crate) struct SqlFunctionFrame<'a> {
    pub(crate) name: &'a str,
    pub(crate) body: &'a str,
    /// One-based index of the running statement; zero before the first.
    pub(crate) statement: Cell<usize>,
    pub(crate) inlining: SqlFunctionInlining,
}

/// How PostgreSQL's planner treats a SQL-language function call.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SqlFunctionInlining {
    /// The body runs as its own statements.
    Executed,
    /// The body is inlined into its caller's query: the call has no frame.
    Inlined,
    /// The planner is inlining the body: checking its result, or folding
    /// its expression with constant arguments: `SQL function "f" during
    /// inlining`.
    Inlining,
}

impl SqlFunctionFrame<'_> {
    /// Runs `run`, which parses, analyses or runs the body, with this frame
    /// active, recording the context of an error it returns. While the call
    /// has a frame, the body is the text its analysis errors are positioned
    /// in: PostgreSQL's SQL function error callbacks turn such a cursor into
    /// one in the body, reported as the internal query.
    pub(crate) fn run<T>(&self, run: impl FnOnce() -> Result<T, SqlError>) -> Result<T, SqlError> {
        self.run_parsed(&[], run)
    }

    /// [`Self::run`] for a body the parser read from this frame's text,
    /// recording its copied tokens in `copies`.
    pub(crate) fn run_parsed<T>(
        &self,
        copies: &[crate::sql::error_position::SourceCopy],
        run: impl FnOnce() -> Result<T, SqlError>,
    ) -> Result<T, SqlError> {
        within(self, || {
            if self.inlining == SqlFunctionInlining::Inlined {
                run()
            } else {
                crate::sql::error_position::with_internal_parsed_source(self.body, copies, run)
            }
        })
    }

    /// [`Self::run_parsed`] for `program`, parsed from this frame's text
    /// unless it is the `SELECT` written around a `RETURN` body.
    pub(crate) fn run_program<T>(
        &self,
        program: &crate::sql::query::RoutineFunctionProgram<'_>,
        run: impl FnOnce() -> Result<T, SqlError>,
    ) -> Result<T, SqlError> {
        let parsed_here = core::ptr::eq(program.source, self.body);
        self.run_parsed(if parsed_here { program.copies } else { &[] }, run)
    }
}

impl Frame for SqlFunctionFrame<'_> {
    fn blame_statement(&self, index: usize) {
        self.statement.set(index);
    }

    fn plans(&self) -> bool {
        self.inlining == SqlFunctionInlining::Inlining
    }

    fn query(&self) -> Option<&str> {
        (self.inlining != SqlFunctionInlining::Inlined).then_some(self.body)
    }

    fn write_line(&self, out: &mut dyn Write, _positioned: bool) -> fmt::Result {
        match (self.inlining, self.statement.get()) {
            (SqlFunctionInlining::Inlined, _) => Ok(()),
            (SqlFunctionInlining::Inlining, _) => {
                write!(out, "SQL function \"{}\" during inlining", self.name)
            }
            (SqlFunctionInlining::Executed, 0) => {
                write!(out, "SQL function \"{}\" during startup", self.name)
            }
            (SqlFunctionInlining::Executed, statement) => write!(
                out,
                "SQL function \"{}\" statement {}",
                self.name, statement
            ),
        }
    }
}

/// A SQL-language function body validated at `CREATE FUNCTION`: an error
/// that cannot point into the statement names the function.
pub(crate) struct SqlFunctionValidationFrame<'a> {
    pub(crate) name: &'a str,
}

impl Frame for SqlFunctionValidationFrame<'_> {
    fn is_body_validation(&self) -> bool {
        true
    }

    /// `sql_function_parse_error_callback` adds no line when it moves the
    /// error's cursor into the `CREATE` statement.
    fn omitted_when_positioned(&self) -> bool {
        true
    }

    fn write_line(&self, out: &mut dyn Write, _positioned: bool) -> fmt::Result {
        write!(out, "SQL function \"{}\"", self.name)
    }
}

/// One COPY FROM input row: `CopyFromErrorCallback`'s context line.
/// The connection creates one per input row and reads it after an error:
/// a column still set names the input conversion that failed. Its soft
/// failures are the errors `ON_ERROR ignore` skips.
pub(crate) struct CopyFrame<'a> {
    pub(crate) relation: Cell<StackStr<64>>,
    pub(crate) line: u64,
    pub(crate) binary: bool,
    /// The input row while it still describes the error (`line_buf_valid`).
    pub(crate) text: Cell<Option<&'a str>>,
    /// The column being converted and its input, `None` for NULL.
    pub(crate) column: Cell<Option<(StackStr<64>, Option<&'a str>)>>,
}

impl CopyFrame<'_> {
    pub(crate) const fn new(line: u64, binary: bool) -> Self {
        Self {
            relation: Cell::new(StackStr::new()),
            line,
            binary,
            text: Cell::new(None),
            column: Cell::new(None),
        }
    }
}

/// The input conversion a COPY row failed in, kept past the row's input.
#[derive(Clone, Copy)]
pub(crate) struct CopyConversion {
    relation: StackStr<64>,
    line: u64,
    column: StackStr<64>,
    /// The input as `CopyLimitPrintoutLength` shows it; `None` for NULL.
    value: Option<StackStr<128>>,
}

impl CopyFrame<'_> {
    /// The failed conversion, when the row's error came from one.
    pub(crate) fn conversion(&self) -> Option<CopyConversion> {
        let (column, value) = self.column.get()?;
        Some(CopyConversion {
            relation: self.relation.get(),
            line: self.line,
            column,
            value: value.map(|value| {
                let mut shown = StackStr::new();
                let _ = write!(shown, "{}", CopyData(value));
                shown
            }),
        })
    }
}

impl CopyConversion {
    /// The row's `CONTEXT` line.
    pub(crate) fn context(&self) -> StackStr<512> {
        let mut line = StackStr::new();
        let _ = write!(
            line,
            "COPY {}, line {}, column {}",
            self.relation.as_str(),
            self.line,
            self.column.as_str()
        );
        let _ = match &self.value {
            Some(value) => write!(line, ": \"{}\"", value.as_str()),
            None => line.write_str(": null input"),
        };
        line
    }

    /// `ON_ERROR ignore`'s verbose notice for the skipped row.
    pub(crate) fn skipped_notice(&self) -> StackStr<512> {
        let mut notice = StackStr::new();
        let _ = write!(
            notice,
            "skipping row due to data type incompatibility at line {} for column \"{}\": ",
            self.line,
            self.column.as_str()
        );
        let _ = match &self.value {
            Some(value) => write!(notice, "\"{}\"", value.as_str()),
            None => notice.write_str("null input"),
        };
        notice
    }
}

/// `CopyLimitPrintoutLength`: at most 100 bytes of COPY data, cut at a
/// character boundary and marked with `...`.
struct CopyData<'a>(&'a str);

impl fmt::Display for CopyData<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MAX_COPY_DATA_DISPLAY: usize = 100;
        if self.0.len() <= MAX_COPY_DATA_DISPLAY {
            return out.write_str(self.0);
        }
        let mut end = MAX_COPY_DATA_DISPLAY;
        while !self.0.is_char_boundary(end) {
            end -= 1;
        }
        write!(out, "{}...", &self.0[..end])
    }
}

impl Frame for CopyFrame<'_> {
    fn write_line(&self, out: &mut dyn Write, _positioned: bool) -> fmt::Result {
        write!(
            out,
            "COPY {}, line {}",
            self.relation.get().as_str(),
            self.line
        )?;
        match (self.binary, self.column.get(), self.text.get()) {
            (true, Some((column, _)), _) => write!(out, ", column {}", column.as_str()),
            (true, None, _) | (false, None, None) => Ok(()),
            (false, Some((column, Some(value))), _) => {
                write!(out, ", column {}: \"{}\"", column.as_str(), CopyData(value))
            }
            (false, Some((column, None)), _) => {
                write!(out, ", column {}: null input", column.as_str())
            }
            (false, None, Some(text)) => write!(out, ": \"{}\"", CopyData(text)),
        }
    }
}

/// A COPY FROM's relation alone (`relname_only`), as PostgreSQL reports an
/// error of a buffered rows' flush: the input line has moved on.
pub(crate) struct CopyRelationFrame<'a> {
    pub(crate) relation: &'a str,
}

impl Frame for CopyRelationFrame<'_> {
    fn write_line(&self, out: &mut dyn Write, _positioned: bool) -> fmt::Result {
        write!(out, "COPY {}", self.relation)
    }
}

/// A PL/pgSQL function being compiled, as PostgreSQL's
/// `plpgsql_compile_error_callback` reports an error raised meanwhile: an
/// error with a cursor position is positioned in the body and gets no line.
pub(crate) struct PlpgsqlCompilationFrame<'a> {
    pub(crate) name: &'a str,
}

impl Frame for PlpgsqlCompilationFrame<'_> {
    fn write_line(&self, out: &mut dyn Write, _positioned: bool) -> fmt::Result {
        write!(
            out,
            "compilation of PL/pgSQL function \"{}\" near line {}",
            self.name,
            compilation_line()
        )
    }

    fn omitted_when_positioned(&self) -> bool {
        true
    }
}

/// The PL/pgSQL body being compiled and the latest piece of it the compiler
/// read, as addresses, while [`within_plpgsql_compilation`] runs: PostgreSQL
/// reports the line of its latest token.
#[derive(Clone, Copy)]
struct Compilation {
    active: bool,
    start: usize,
    len: usize,
    at: usize,
}

const NO_COMPILATION: Compilation = Compilation {
    active: false,
    start: 0,
    len: 0,
    at: 0,
};

std::thread_local! {
    static COMPILATION: Cell<Compilation> = const { Cell::new(NO_COMPILATION) };
}

/// Runs `compile`, a PL/pgSQL compilation of the function `name`, adding
/// PostgreSQL's `compilation of PL/pgSQL function` context to its errors.
pub(crate) fn within_plpgsql_compilation<T>(
    name: &str,
    compile: impl FnOnce() -> Result<T, SqlError>,
) -> Result<T, SqlError> {
    struct Restore(Compilation);
    impl Drop for Restore {
        fn drop(&mut self) {
            COMPILATION.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(COMPILATION.with(|slot| {
        slot.replace(Compilation {
            active: true,
            ..NO_COMPILATION
        })
    }));
    within(&PlpgsqlCompilationFrame { name }, compile)
}

/// Names `body` as the text being compiled.
pub(crate) fn compiling_body(body: &str) {
    COMPILATION.with(|slot| {
        if slot.get().active {
            let start = body.as_ptr() as usize;
            slot.set(Compilation {
                active: true,
                start,
                len: body.len(),
                at: start,
            });
        }
    });
}

/// Records that the compiler has read `piece`, a slice of the body.
pub(crate) fn compiling_at(piece: &str) {
    let at = piece.as_ptr() as usize + piece.trim_end().len();
    COMPILATION.with(|slot| {
        let compilation = slot.get();
        if compilation.active
            && compilation.len > 0
            && at >= compilation.start
            && at <= compilation.start + compilation.len
        {
            slot.set(Compilation { at, ..compilation });
        }
    });
}

fn compilation_line() -> usize {
    let compilation = COMPILATION.with(Cell::get);
    if !compilation.active || compilation.len == 0 {
        return 1;
    }
    // The body outlives the compilation whose error this line reports.
    let read = unsafe {
        core::slice::from_raw_parts(
            compilation.start as *const u8,
            compilation.at - compilation.start,
        )
    };
    1 + read.iter().filter(|&&byte| byte == b'\n').count()
}

/// A PL/pgSQL declaration's type that does not parse, as PostgreSQL's
/// `parse_datatype` names it.
pub(crate) struct PlpgsqlTypeNameFrame<'a> {
    pub(crate) text: &'a str,
}

impl Frame for PlpgsqlTypeNameFrame<'_> {
    fn write_line(&self, out: &mut dyn Write, _positioned: bool) -> fmt::Result {
        write!(out, "invalid type name \"{}\"", self.text)
    }
}

struct Node {
    frame: *const (dyn Frame + 'static),
    previous: *const Node,
}

std::thread_local! {
    static HEAD: Cell<*const Node> = const { Cell::new(core::ptr::null()) };
    static SNAPSHOT: RefCell<Snapshot> = const { RefCell::new(Snapshot::EMPTY) };
    /// How many probes are running whose errors are discarded; their errors
    /// record no context, so the error being reported keeps its own.
    static PROBES: Cell<u32> = const { Cell::new(0) };
}

/// Runs `probe`, an evaluation whose errors are discarded, without
/// recording their context.
pub(crate) fn without_recording<R>(probe: impl FnOnce() -> R) -> R {
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            PROBES.with(|probes| probes.set(probes.get() - 1));
        }
    }
    PROBES.with(|probes| probes.set(probes.get() + 1));
    let _leave = Leave;
    probe()
}

fn probing() -> bool {
    PROBES.with(Cell::get) != 0
}

/// The innermost active frame's identity, which changes as a routine or
/// trigger body's frame becomes active.
pub(crate) fn frame_mark() -> usize {
    HEAD.with(Cell::get).addr()
}

/// Runs `run` with `frame` active.
pub(crate) fn with_frame<R>(frame: &dyn Frame, run: impl FnOnce() -> R) -> R {
    let node = Node {
        // The node is unlinked below before `frame`'s borrow ends.
        frame: unsafe {
            core::mem::transmute::<*const (dyn Frame + '_), *const (dyn Frame + 'static)>(frame)
        },
        previous: HEAD.with(Cell::get),
    };
    struct Unlink(*const Node);
    impl Drop for Unlink {
        fn drop(&mut self) {
            HEAD.with(|head| head.set(self.0));
        }
    }
    HEAD.with(|head| head.set(&node));
    let _unlink = Unlink(node.previous);
    run()
}

/// Like [`with_frame`], recording the context of an error `run` returns
/// while `frame` is still active.
pub(crate) fn within<T>(
    frame: &dyn Frame,
    run: impl FnOnce() -> Result<T, SqlError>,
) -> Result<T, SqlError> {
    with_frame(frame, || run().map_err(capture))
}

/// Records the context of `error`, which `CREATE FUNCTION` raises
/// transforming a SQL-standard body before `fmgr_sql_validator` runs: the
/// innermost frame, that validation, adds no line.
pub(crate) fn raised_before_validation(error: SqlError) -> SqlError {
    let head = HEAD.with(Cell::get);
    // Linked nodes and frames outlive their links.
    if head.is_null() || !unsafe { &*(*head).frame }.is_body_validation() {
        return error;
    }
    struct Relink(*const Node);
    impl Drop for Relink {
        fn drop(&mut self) {
            HEAD.with(|current| current.set(self.0));
        }
    }
    HEAD.with(|current| current.set(unsafe { (*head).previous }));
    let _relink = Relink(head);
    capture_outer(error)
}

/// [`capture`] by the frames outside the one an error is raised past. With
/// none left, the error is recorded as having no context, so the frame it
/// then leaves through adds none.
fn capture_outer(error: SqlError) -> SqlError {
    if !HEAD.with(Cell::get).is_null() {
        return capture(error);
    }
    if error.sqlstate.internal_control().is_some() || probing() {
        return error;
    }
    let error_key = key(&error);
    SNAPSHOT.with(|snapshot| {
        let mut snapshot = snapshot.borrow_mut();
        // A context recorded by frames inside, or a line the error was
        // raised with, stays.
        if same_key(snapshot.key, error_key) {
            snapshot.frames_pending = false;
            return;
        }
        snapshot.context.clear();
        snapshot.query.clear();
        snapshot.position = None;
        snapshot.frames_pending = false;
        snapshot.key = Some(error_key);
    });
    error
}

/// Runs `run` outside the innermost frame when that frame is a statement's
/// query, as the statement goes on after its query ends (storing `INTO`
/// targets, checking a cursor's plan), recording the context of an error it
/// returns.
pub(crate) fn outside_query<T>(run: impl FnOnce() -> Result<T, SqlError>) -> Result<T, SqlError> {
    let head = HEAD.with(Cell::get);
    // Linked nodes and frames outlive their links.
    if head.is_null() || !unsafe { &*(*head).frame }.is_statement_query() {
        return run().map_err(capture);
    }
    struct Relink(*const Node);
    impl Drop for Relink {
        fn drop(&mut self) {
            HEAD.with(|head| head.set(self.0));
        }
    }
    // The innermost node stays linked to its frame until `Relink` restores it.
    HEAD.with(|current| current.set(unsafe { (*head).previous }));
    let _relink = Relink(head);
    run().map_err(capture_outer)
}

/// Records the context of `error`, which a procedural statement raises
/// itself after its query was prepared: PostgreSQL's SPI no longer names the
/// query.
pub(crate) fn raised_after_query(error: SqlError) -> SqlError {
    match outside_query(|| Err::<core::convert::Infallible, _>(error)) {
        Ok(never) => match never {},
        Err(error) => error,
    }
}

struct Snapshot {
    key: Option<(SqlState, u64)>,
    context: StackStr<CONTEXT_BYTES>,
    query: StackStr<INTERNAL_QUERY_BYTES>,
    /// One-based character position in `query`; `None` when the error has
    /// no internal query.
    position: Option<usize>,
    /// Whether `context` holds only the line the error was raised with, and
    /// the active frames' lines are still to follow it.
    frames_pending: bool,
}

impl Snapshot {
    const EMPTY: Self = Self {
        key: None,
        context: StackStr::new(),
        query: StackStr::new(),
        position: None,
        frames_pending: false,
    };
}

fn message_hash(message: &dyn fmt::Display) -> u64 {
    struct Hasher(u64);
    impl Write for Hasher {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            for byte in text.bytes() {
                // FNV-1a.
                self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
            Ok(())
        }
    }
    let mut hasher = Hasher(0xcbf2_9ce4_8422_2325);
    let _ = write!(hasher, "{message}");
    hasher.0
}

fn key(error: &SqlError) -> (SqlState, u64) {
    (error.sqlstate, message_hash(&error.message))
}

fn same_key(left: Option<(SqlState, u64)>, right: (SqlState, u64)) -> bool {
    left.is_some_and(|(state, hash)| state == right.0 && hash == right.1)
}

/// Separates lines written by successive frames.
struct Lines<'o> {
    out: &'o mut dyn Write,
    started: bool,
    pending_line: bool,
}

impl Write for Lines<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.is_empty() {
            return Ok(());
        }
        if self.pending_line {
            if self.started {
                self.out.write_char('\n')?;
            }
            self.started = true;
            self.pending_line = false;
        }
        self.out.write_str(text)
    }
}

/// Walks the active frames from the innermost, writing their lines after
/// any already `started`. `position` is the error's cursor, which the first
/// frame that runs a query takes as its internal query position.
fn write_frames(
    out: &mut dyn Write,
    started: bool,
    mut position: Option<usize>,
) -> Result<Internal, fmt::Error> {
    let mut lines = Lines {
        out,
        started,
        pending_line: false,
    };
    let mut internal = None;
    let mut planning = false;
    let mut node = HEAD.with(Cell::get);
    while !node.is_null() {
        // Every linked node and frame outlives its link (see `with_frame`).
        let current = unsafe { &*node };
        let frame = unsafe { &*current.frame };
        // The planner's frames end at the query being planned.
        if frame.plans() {
            planning = true;
        } else if planning {
            frame.mark_planned();
            planning = false;
        }
        let positioned = match (position, frame.query()) {
            (Some(at), Some(query)) => {
                internal = Some((query as *const str, at));
                position = None;
                true
            }
            _ => false,
        };
        lines.pending_line = true;
        if !(position.is_some() && frame.omitted_when_positioned()) {
            frame.write_line(&mut lines, positioned)?;
        }
        node = current.previous;
    }
    Ok(Internal {
        query: internal,
        unclaimed: position,
    })
}

struct Internal {
    query: Option<(*const str, usize)>,
    unclaimed: Option<usize>,
}

/// Records the context of `error`, raised while the active frames run,
/// unless it already has one. Returns the error to propagate: a context or
/// internal query too long to report becomes a 54000 error.
pub(crate) fn capture(error: SqlError) -> SqlError {
    if error.sqlstate.internal_control().is_some() || HEAD.with(Cell::get).is_null() || probing() {
        return error;
    }
    let error_key = key(&error);
    let raised_line = SNAPSHOT.with(|snapshot| {
        let snapshot = snapshot.borrow();
        same_key(snapshot.key, error_key).then_some(snapshot.frames_pending)
    });
    if raised_line == Some(false) {
        return error;
    }
    let position = crate::sql::error_position::take_position(&error);
    SNAPSHOT.with(|snapshot| {
        let mut snapshot = snapshot.borrow_mut();
        snapshot.key = None;
        snapshot.frames_pending = false;
        if raised_line.is_none() {
            snapshot.context.clear();
        }
        snapshot.query.clear();
        snapshot.position = None;
        let started = !snapshot.context.is_empty();
        let written = write_frames(&mut snapshot.context, started, position);
        let Ok(internal) = written else {
            return context_full();
        };
        if snapshot.context.is_truncated() {
            return context_full();
        }
        if let Some(at) = internal.unclaimed {
            crate::sql::error_position::restore_position(&error, at);
        }
        if let Some((query, at)) = internal.query {
            // The frame that owns `query` is still active.
            let query = unsafe { &*query };
            snapshot.query = StackStr::from_str(query);
            if snapshot.query.is_truncated() {
                return internal_query_full();
            }
            snapshot.position = Some(at);
        }
        snapshot.key = Some(error_key);
        error
    })
}

/// Records `line` as the first CONTEXT line of `error`, as PostgreSQL's
/// `errcontext` adds one where an error is raised (`JSON data, line 1: ...`).
/// The active frames' lines follow it once the error leaves the innermost
/// frame.
pub(crate) fn with_line(error: SqlError, line: fmt::Arguments<'_>) -> SqlError {
    if error.sqlstate.internal_control().is_some() || probing() {
        return error;
    }
    SNAPSHOT.with(|snapshot| {
        let mut snapshot = snapshot.borrow_mut();
        snapshot.context.clear();
        snapshot.query.clear();
        snapshot.position = None;
        if snapshot.context.write_fmt(line).is_err() || snapshot.context.is_truncated() {
            snapshot.key = None;
            return context_full();
        }
        snapshot.key = Some(key(&error));
        snapshot.frames_pending = true;
        error
    })
}

/// Forgets the context recorded for `error`, an error a caller handles
/// itself, so no later error with the same SQLSTATE and message reports it.
pub(crate) fn discard(error: &SqlError) {
    take(error, |_| ());
}

fn context_full() -> SqlError {
    crate::sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "error context exceeds {} bytes",
        CONTEXT_BYTES
    )
}

fn internal_query_full() -> SqlError {
    crate::sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "error internal query exceeds {} bytes",
        INTERNAL_QUERY_BYTES
    )
}

/// An error's recorded context and internal query.
pub(crate) struct Reported<'s> {
    pub(crate) context: &'s str,
    /// The internal query and the one-based position in it.
    pub(crate) internal: Option<(&'s str, usize)>,
}

/// Runs `report` with the context recorded for the error being reported,
/// then forgets it.
pub(crate) fn with_reported<R>(
    sqlstate: &str,
    message: &dyn fmt::Display,
    report: impl FnOnce(Option<Reported<'_>>) -> R,
) -> R {
    SNAPSHOT.with(|snapshot| {
        let mut snapshot = snapshot.borrow_mut();
        let matches = snapshot
            .key
            .is_some_and(|(state, hash)| state == sqlstate && hash == message_hash(message));
        snapshot.key = None;
        snapshot.frames_pending = false;
        if !matches {
            return report(None);
        }
        let reported = Reported {
            context: snapshot.context.as_str(),
            internal: snapshot
                .position
                .map(|position| (snapshot.query.as_str(), position)),
        };
        report(Some(reported))
    })
}

/// Takes the context recorded for `error`, for an exception handler.
pub(crate) fn take<R>(error: &SqlError, take: impl FnOnce(Option<Reported<'_>>) -> R) -> R {
    with_reported(error.sqlstate.as_str(), &error.message, take)
}

/// Records `reported` as the context of `error`, which an exception handler
/// raises again.
pub(crate) fn restore(error: &SqlError, context: &str, internal: Option<(&str, usize)>) {
    SNAPSHOT.with(|snapshot| {
        let mut snapshot = snapshot.borrow_mut();
        snapshot.context = StackStr::from_str(context);
        snapshot.query = StackStr::from_str(internal.map_or("", |(query, _)| query));
        snapshot.position = internal.map(|(_, position)| position);
        snapshot.key = Some(key(error));
        snapshot.frames_pending = false;
    });
}

/// Forgets any context left by an earlier statement.
pub(crate) fn reset() {
    SNAPSHOT.with(|snapshot| snapshot.borrow_mut().key = None);
}

/// The context of the active frames, as a notice or `PG_CONTEXT` reports it.
pub(crate) struct Live;

impl fmt::Display for Live {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_frames(out, false, None).map(|_| ())
    }
}

/// Writes the active frames' context, as a notice raised now reports it,
/// after `out`'s text. `position` is the notice's cursor in a routine's
/// query, which the first frame that runs a query claims as its internal
/// query; the returned query is borrowed from that frame, so the caller
/// copies it before the frame ends.
pub(crate) fn write_live<'f>(
    out: &mut dyn Write,
    position: Option<usize>,
) -> Result<Option<(&'f str, usize)>, fmt::Error> {
    let internal = write_frames(out, false, position)?;
    // The frame owning the query is active while the notice is raised.
    Ok(internal.query.map(|(query, at)| (unsafe { &*query }, at)))
}

/// The assignment statement the innermost frame is running.
pub(crate) fn innermost_assignment<'s>() -> Option<&'s str> {
    let node = HEAD.with(Cell::get);
    if node.is_null() {
        return None;
    }
    // The innermost frame outlives the expression evaluation asking for it.
    let frame = unsafe { &*(*node).frame };
    frame
        .assignment()
        .map(|text| unsafe { &*(text as *const str) })
}

/// The statement whose `STRICT` failure reports its parameters: the
/// innermost PL/pgSQL invocation's, when `#print_strict_params` is on.
pub(crate) fn strict_parameters_statement<'s>() -> Option<&'s str> {
    let mut node = HEAD.with(Cell::get);
    while !node.is_null() {
        // Active frames outlive the statement asking for them.
        let frame = unsafe { &*(*node).frame };
        if let Some(statement) = frame.strict_parameters() {
            return statement.map(|text| unsafe { &*(text as *const str) });
        }
        node = unsafe { (*node).previous };
    }
    None
}

/// Blames the error about to be raised on statement `index` of the SQL
/// function body the innermost frame runs, if it runs one.
pub(crate) fn blame_statement(index: usize) {
    let node = HEAD.with(Cell::get);
    if !node.is_null() {
        // Linked nodes and frames outlive their links.
        unsafe { &*(*node).frame }.blame_statement(index);
    }
}

/// Whether any frame is active, so a notice has a context.
pub(crate) fn is_active() -> bool {
    !HEAD.with(Cell::get).is_null()
}
