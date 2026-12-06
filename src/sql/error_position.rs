//! The cursor position (the ErrorResponse `P` field) PostgreSQL reports for an
//! error its parse analysis raises: the unknown relation, column, type,
//! function or operator, or the constant whose input failed.
//!
//! Analysis here happens deep inside planning and evaluation, where the
//! statement text is out of reach. The client's statement text and the
//! parser's map of copied tokens are installed for the duration of a
//! statement; an analysis site names the AST slice its error is about, and
//! the slice's address locates it in that text. Slices from other text, such
//! as a function body or catalog definition, have no position, as in
//! PostgreSQL. The position travels beside the error and is attached only to
//! the error it was computed for (same SQLSTATE and message).

use core::cell::{Cell, RefCell};

use crate::mem::arena::Arena;
use crate::sql::eval::SqlError;

/// A token the lexer copied into the arena (folded, unescaped or dequoted)
/// or whose text starts after its token: the copy's address and the token's
/// byte offset in the statement text.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SourceCopy {
    pub(crate) address: usize,
    pub(crate) len: usize,
    pub(crate) at: usize,
}

/// The length a [`SourceCopy`] of an expression node records: the node's
/// address locates a constant that keeps no source text.
const NODE: usize = usize::MAX;

/// The length a [`SourceCopy`] of a simple `CASE`'s `WHEN` value records:
/// the value's address locates its `WHEN` keyword, where PostgreSQL reports
/// the comparison with the `CASE` operand.
const CASE_WHEN: usize = usize::MAX - 1;

impl SourceCopy {
    /// Records that the sublink querying `select` was written at byte `at`.
    pub(crate) fn query(select: &crate::sql::ast::Select<'_>, at: usize) -> Self {
        Self {
            address: core::ptr::from_ref(select) as usize,
            len: NODE,
            at,
        }
    }

    /// Records that the `WHEN` comparing `value` with a simple `CASE`'s
    /// operand was written at byte `at`.
    pub(crate) fn case_when(value: &crate::sql::ast::Expr<'_>, at: usize) -> Self {
        Self {
            address: core::ptr::from_ref(value) as usize,
            len: CASE_WHEN,
            at,
        }
    }

    /// Records that the constant `expression` was written at byte `at`.
    pub(crate) fn node(expression: &crate::sql::ast::Expr<'_>, at: usize) -> Self {
        Self {
            address: core::ptr::from_ref(expression) as usize,
            len: NODE,
            at,
        }
    }
}

#[derive(Clone, Copy)]
struct Source {
    text: *const u8,
    len: usize,
    copies: *const SourceCopy,
    copies_len: usize,
    /// Where the text the statement was parsed from starts in `text`, which
    /// parsed source offsets are relative to.
    offset_base: usize,
    /// Where the text `copies` were recorded from starts in `text`.
    copies_base: usize,
    /// Whether `text` is a query a routine runs rather than the client's.
    internal: bool,
}

const NO_SOURCE: Source = Source {
    text: core::ptr::null(),
    len: 0,
    copies: core::ptr::null(),
    copies_len: 0,
    offset_base: 0,
    copies_base: 0,
    internal: false,
};

#[derive(Clone)]
struct Pending {
    sqlstate: crate::sql::eval::SqlState,
    message_hash: u64,
    /// One-based character position, as the `P` field counts.
    position: Option<usize>,
    hint: Option<&'static str>,
    note: Option<AnalysisNote>,
    /// A spelling suggestion was searched for, even if none was found.
    suggested: bool,
}

/// What PostgreSQL adds to an analysis error: its cursor and hint.
#[derive(Clone, Default)]
pub(crate) struct Annotation {
    pub(crate) position: Option<usize>,
    pub(crate) hint: Option<&'static str>,
    pub(crate) note: Option<AnalysisNote>,
}

/// A computed DETAIL or HINT of a name-resolution error, kept beside the
/// error it explains: it reaches the client only with that error (same
/// SQLSTATE and message), so a probe that discards its error cannot attach
/// text to an unrelated later one.
#[derive(Clone)]
pub(crate) enum AnalysisNote {
    Detail(crate::sql::error_text::ErrorText),
    Hint(crate::sql::error_text::ErrorText),
    /// A missing column's spelling suggestion: a later search over more
    /// enclosing queries replaces it.
    Suggestion(crate::util::StackStr<NOTE_BYTES>),
    /// A DETAIL or HINT that did not fit the error text pool; the error is
    /// reported as this exhaustion's `54000`.
    Exhausted(crate::sql::error_text::TextExhausted),
}

/// Two quoted identifiers of `NAMEDATALEN - 1` bytes plus the wording, the
/// longest spelling suggestion.
pub(crate) const NOTE_BYTES: usize = 2 * crate::sql::lexer::MAX_IDENTIFIER_BYTES + 128;

/// Attaches a computed DETAIL to `error`, kept whole in the error text pool.
pub(crate) fn with_detail(error: SqlError, detail: core::fmt::Arguments<'_>) -> SqlError {
    note(
        error,
        crate::sql::error_text::ErrorText::format(detail)
            .map_or_else(AnalysisNote::Exhausted, AnalysisNote::Detail),
    )
}

/// Attaches a computed HINT to `error`, kept whole in the error text pool.
pub(crate) fn with_computed_hint(error: SqlError, hint: core::fmt::Arguments<'_>) -> SqlError {
    note(
        error,
        crate::sql::error_text::ErrorText::format(hint)
            .map_or_else(AnalysisNote::Exhausted, AnalysisNote::Hint),
    )
}

/// Attaches PostgreSQL's spelling suggestion for a missing column to
/// `error`, replacing an earlier suggestion; an explanation already attached
/// (why an existing column is out of reach) stays.
pub(crate) fn with_column_suggestion(
    error: SqlError,
    suggestion: &crate::sql::column_suggestion::ColumnSuggestion<'_>,
) -> SqlError {
    if error.sqlstate.as_str() != crate::sql::eval::sqlstate::UNDEFINED_COLUMN
        || error.sqlstate.internal_control().is_some()
    {
        return error;
    }
    let message_hash = message_hash(&error.message);
    PENDING.with(|pending| {
        let known = pending
            .borrow()
            .clone()
            .filter(|known| known.sqlstate == error.sqlstate && known.message_hash == message_hash);
        if known.as_ref().is_some_and(|known| {
            matches!(
                known.note,
                Some(AnalysisNote::Detail(_) | AnalysisNote::Hint(_) | AnalysisNote::Exhausted(_))
            ) || known.hint.is_some()
        }) {
            return;
        }
        let mut suggestion = *suggestion;
        crate::sql::column_suggestion::offer_set_branches(&mut suggestion);
        let (hint, note) = match suggestion.out_of_reach() {
            Some(crate::sql::column_suggestion::OutOfReach::In(relation)) => (
                None,
                Some(
                    crate::sql::error_text::ErrorText::format(format_args!(
                        "There is a column named \"{}\" in table \"{}\", but it cannot be referenced from this part of the query.",
                        suggestion.name(),
                        relation
                    ))
                    .map_or_else(AnalysisNote::Exhausted, AnalysisNote::Detail),
                ),
            ),
            Some(crate::sql::column_suggestion::OutOfReach::Several) => (
                Some("Try using a table-qualified name."),
                Some(
                    crate::sql::error_text::ErrorText::format(format_args!(
                        "There are columns named \"{}\", but they are in tables that cannot be referenced from this part of the query.",
                        suggestion.name()
                    ))
                    .map_or_else(AnalysisNote::Exhausted, AnalysisNote::Detail),
                ),
            ),
            None => (None, suggestion.hint().map(AnalysisNote::Suggestion)),
        };
        *pending.borrow_mut() = Some(Pending {
            sqlstate: error.sqlstate,
            message_hash,
            position: known.and_then(|known| known.position),
            hint,
            note,
            suggested: true,
        })
    });
    error
}

/// Whether `error` already carries a detail or hint, or a search for a
/// suggestion already covered the earlier branches in reach.
fn has_pending_note(error: &SqlError) -> bool {
    let message_hash = message_hash(&error.message);
    PENDING.with(|pending| {
        pending.borrow().as_ref().is_some_and(|known| {
            known.sqlstate == error.sqlstate
                && known.message_hash == message_hash
                && (known.note.is_some() || known.hint.is_some() || known.suggested)
        })
    })
}

fn note(error: SqlError, note: AnalysisNote) -> SqlError {
    if error.sqlstate.internal_control().is_some() {
        return error;
    }
    let message_hash = message_hash(&error.message);
    PENDING.with(|pending| {
        let known = pending
            .borrow()
            .clone()
            .filter(|known| known.sqlstate == error.sqlstate && known.message_hash == message_hash);
        *pending.borrow_mut() = Some(Pending {
            sqlstate: error.sqlstate,
            message_hash,
            position: known.as_ref().and_then(|known| known.position),
            hint: known.as_ref().and_then(|known| known.hint),
            suggested: known.as_ref().is_some_and(|known| known.suggested),
            note: Some(note),
        })
    });
    error
}

const FUNCTION_HINT: &str = "No function matches the given name and argument types. You might need to add explicit type casts.";
const AMBIGUOUS_FUNCTION_HINT: &str =
    "Could not choose a best candidate function. You might need to add explicit type casts.";
const BINARY_OPERATOR_HINT: &str = "No operator matches the given name and argument types. You might need to add explicit type casts.";
const AMBIGUOUS_OPERATOR_HINT: &str =
    "Could not choose a best candidate operator. You might need to add explicit type casts.";
const UNARY_OPERATOR_HINT: &str = "No operator matches the given name and argument type. You might need to add an explicit type cast.";

std::thread_local! {
    static SOURCE: Cell<Source> = const { Cell::new(NO_SOURCE) };
    /// Whether the statement is one PostgreSQL analyses as a query (or a
    /// query-bearing command), whose relation and column lookups report a
    /// position; utility commands look names up without one.
    static ANALYZED: Cell<bool> = const { Cell::new(false) };
    static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
    /// The client's whole query string, PostgreSQL's `debug_query_string`:
    /// the outermost statement source while it runs.
    static CLIENT_QUERY: Cell<(*const u8, usize)> = const { Cell::new((core::ptr::null(), 0)) };
}

/// This thread's pending error position, which moves with the engine between SQL threads
/// (see `crate::sql::thread_carry`).
pub(crate) struct ThreadCarry(Option<Pending>);

/// The values a thread that never ran SQL holds: a new connection's.
pub(crate) fn fresh_thread_carry() -> ThreadCarry {
    ThreadCarry(None)
}

pub(crate) fn take_thread_carry() -> ThreadCarry {
    ThreadCarry(PENDING.with(|slot| slot.borrow_mut().take()))
}

pub(crate) fn put_thread_carry(ThreadCarry(pending): ThreadCarry) {
    PENDING.with(|slot| *slot.borrow_mut() = pending);
}

struct ClientQueryScope(Option<(*const u8, usize)>);

impl Drop for ClientQueryScope {
    fn drop(&mut self) {
        if let Some(prior) = self.0 {
            CLIENT_QUERY.with(|client| client.set(prior));
        }
    }
}

/// Runs `run` with the client's whole query string, if a client statement is
/// running.
pub(crate) fn with_client_query<R>(run: impl FnOnce(Option<&str>) -> R) -> R {
    let (text, len) = CLIENT_QUERY.with(Cell::get);
    if text.is_null() {
        return run(None);
    }
    // with_statement_source keeps the client's text alive while it is installed.
    let bytes = unsafe { core::slice::from_raw_parts(text, len) };
    run(core::str::from_utf8(bytes).ok())
}

/// Runs `run` with the query string `slice` was parsed from: the running
/// statement's source (a routine's or dynamic command's text) or the
/// client's whole query string, whichever holds it.
pub(crate) fn with_source_containing<R>(slice: &str, run: impl FnOnce(Option<&str>) -> R) -> R {
    let contains = |text: *const u8, len: usize| {
        let start = text as usize;
        let at = slice.as_ptr() as usize;
        !text.is_null() && at >= start && at + slice.len() <= start + len
    };
    let source = SOURCE.with(Cell::get);
    if contains(source.text, source.len) {
        // SAFETY: the statement source scope keeps its text alive while installed.
        let bytes = unsafe { core::slice::from_raw_parts(source.text, source.len) };
        return run(core::str::from_utf8(bytes).ok());
    }
    let (text, len) = CLIENT_QUERY.with(Cell::get);
    if contains(text, len) {
        // SAFETY: with_statement_source keeps the client's text alive while it is installed.
        let bytes = unsafe { core::slice::from_raw_parts(text, len) };
        return run(core::str::from_utf8(bytes).ok());
    }
    run(None)
}

struct SourceScope(Source, bool);

impl Drop for SourceScope {
    fn drop(&mut self) {
        SOURCE.with(|source| source.set(self.0));
        ANALYZED.with(|analyzed| analyzed.set(self.1));
    }
}

/// Runs `run` with `text`, the client's query text, as the statement source
/// that analysis errors are positioned in. Any position still pending from
/// an earlier statement is discarded.
/// `analyzed` says whether relation and column lookups are positioned;
/// `offset_base` is where the text the statement was parsed from starts.
pub(crate) fn with_statement_source<R>(
    text: &str,
    copies: &[SourceCopy],
    analyzed: bool,
    offset_base: usize,
    run: impl FnOnce() -> R,
) -> R {
    PENDING.with(|pending| *pending.borrow_mut() = None);
    crate::sql::error_context::reset();
    let _client = ClientQueryScope(CLIENT_QUERY.with(|client| {
        client
            .get()
            .0
            .is_null()
            .then(|| client.replace((text.as_ptr(), text.len())))
    }));
    let _scope = SourceScope(
        SOURCE.with(|source| {
            source.replace(Source {
                text: text.as_ptr(),
                len: text.len(),
                copies: copies.as_ptr(),
                copies_len: copies.len(),
                offset_base,
                copies_base: 0,
                internal: false,
            })
        }),
        ANALYZED.with(|flag| flag.replace(analyzed)),
    );
    run()
}

/// [`at_subject`] for a relation or column reference, which PostgreSQL
/// positions only while analysing a query.
pub(crate) fn at_reference(error: SqlError, subject: &str) -> SqlError {
    if ANALYZED.with(Cell::get) {
        at_subject(error, subject)
    } else {
        error
    }
}

/// The byte offset of `subject` in the installed statement text: a token the
/// parser copied, or a slice of the text itself.
/// A slice inside a token the lexer copied verbatim, such as a word of a
/// dollar-quoted function body: the copy's text appears in the statement
/// just after the token's opening delimiter.
fn within_copy(
    copies: &[SourceCopy],
    source: Source,
    address: usize,
    len: usize,
) -> Option<(usize, Source)> {
    const MAX_DELIMITER: usize = 64;
    let text = unsafe { core::slice::from_raw_parts(source.text, source.len) };
    copies.iter().find_map(|copy| {
        if copy.len >= CASE_WHEN
            || address < copy.address
            || address + len > copy.address + copy.len
        {
            return None;
        }
        // The copy lives in the statement arena for the statement's duration.
        let copied = unsafe { core::slice::from_raw_parts(copy.address as *const u8, copy.len) };
        let at = copy.at + source.copies_base;
        (0..=MAX_DELIMITER)
            .find(|delimiter| text.get(at + delimiter..at + delimiter + copy.len) == Some(copied))
            .map(|delimiter| (at + delimiter + (address - copy.address), source))
    })
}

fn locate(subject: &str) -> Option<(usize, Source)> {
    let source = SOURCE.with(Cell::get);
    if source.text.is_null() {
        return None;
    }
    let address = subject.as_ptr() as usize;
    // with_statement_source owns the only installation path, and its guard
    // restores the prior source before the caller can free the slices.
    let copies = unsafe { core::slice::from_raw_parts(source.copies, source.copies_len) };
    if let Some(copy) = copies
        .iter()
        .find(|copy| copy.address == address && copy.len == subject.len())
    {
        return Some((copy.at + source.copies_base, source));
    }
    let start = source.text as usize;
    let at = if address < start || address + subject.len() > start + source.len {
        within_copy(copies, source, address, subject.len())?.0
    } else {
        address - start
    };
    // A quoted token parsed without a copy map (a routine's query, or a
    // copy of the client's text) is a slice inside its quotes; PostgreSQL
    // points at the opening quote.
    let text = unsafe { core::slice::from_raw_parts(source.text, source.len) };
    let quoted = at > 0
        && matches!(text[at - 1], b'\'' | b'"')
        && text.get(at + subject.len()) == Some(&text[at - 1]);
    Some((if quoted { at - 1 } else { at }, source))
}

/// Where `expression` starts in the installed statement text, as
/// PostgreSQL's `exprLocation` places an error about the whole expression.
fn expression_start(expression: &crate::sql::ast::Expr<'_>) -> Option<(usize, Source)> {
    use crate::sql::ast::Expr;
    let source = SOURCE.with(Cell::get);
    if source.text.is_null() {
        return None;
    }
    let parsed = |position: crate::sql::ast::SourcePosition| {
        position
            .get()
            .map(|at| at + source.offset_base)
            .filter(|at| *at <= source.len)
            .map(|at| (at, source))
    };
    match expression {
        Expr::Int(_)
        | Expr::Float(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::Param(_)
        | Expr::Array(_)
        | Expr::Case { .. }
        | Expr::Subquery(_) => {
            // with_statement_source keeps the copy map alive with its text.
            let copies = unsafe { core::slice::from_raw_parts(source.copies, source.copies_len) };
            node_addresses(expression)
                .into_iter()
                .flatten()
                .find_map(|address| {
                    copies
                        .iter()
                        .find(|copy| copy.len == NODE && copy.address == address)
                        .map(|copy| (copy.at + source.copies_base, source))
                })
        }
        Expr::Str(text) | Expr::NumericLit(text) | Expr::BitLit(text) => locate(text),
        Expr::Column { qualifier, name }
        | Expr::RoutineParam {
            qualifier, name, ..
        } => locate(qualifier.unwrap_or(name)),
        Expr::Binary { left, .. } => expression_start(left),
        Expr::Cast {
            operand,
            source_position,
            ..
        } => {
            let operand = expression_start(operand);
            match (operand, parsed(*source_position)) {
                (Some(operand), Some(cast)) if cast.0 < operand.0 => Some(cast),
                (Some(operand), _) => Some(operand),
                (None, cast) => cast,
            }
        }
        Expr::Unary {
            source_position, ..
        }
        | Expr::Call {
            source_position, ..
        } => parsed(*source_position),
        Expr::RecordFieldIndex {
            base: Expr::RowSubquery { select, .. },
            index,
        } => match select.items.get(usize::from(*index)) {
            Some(crate::sql::ast::SelectItem::Expr { expression, .. }) => {
                expression_start(expression)
            }
            _ => None,
        },
        Expr::IsNull { operand, .. }
        | Expr::Collate { operand, .. }
        | Expr::InList { operand, .. }
        | Expr::Like { operand, .. }
        | Expr::Match { operand, .. }
        | Expr::AnyAll { operand, .. }
        | Expr::InSubquery { operand, .. }
        | Expr::QuantifiedSubquery { operand, .. } => expression_start(operand),
        // A field selection or subscript starts with its base expression.
        Expr::Field { base, .. } | Expr::Subscript { base, .. } | Expr::Slice { base, .. } => {
            expression_start(base)
        }
        _ => None,
    }
}

/// Marks `error` as being about the whole of `expression`, at its start.
pub(crate) fn at_expression(error: SqlError, expression: &crate::sql::ast::Expr<'_>) -> SqlError {
    let position = expression_start(expression).map(|(at, source)| character_position(source, at));
    record(&error, position, None);
    error
}

/// Marks `error` as being about the node `expression` at the position the
/// parser recorded for it: a subquery at its parenthesis, an `IN` or
/// quantified sublink at its keyword or operator.
pub(crate) fn at_node(error: SqlError, expression: &crate::sql::ast::Expr<'_>) -> SqlError {
    let source = SOURCE.with(Cell::get);
    let position = (!source.copies.is_null())
        .then(|| {
            // with_statement_source keeps the copy map alive with its text.
            let copies = unsafe { core::slice::from_raw_parts(source.copies, source.copies_len) };
            node_addresses(expression)
                .into_iter()
                .flatten()
                .find_map(|address| {
                    copies
                        .iter()
                        .find(|copy| copy.len == NODE && copy.address == address)
                        .map(|copy| character_position(source, copy.at + source.copies_base))
                })
        })
        .flatten();
    record(&error, position, None);
    error
}

/// [`at_node`] for a missing comparison operator of an `IN` or quantified
/// sublink, with PostgreSQL's hint; other errors pass through.
pub(crate) fn operator_at_node(
    error: SqlError,
    expression: &crate::sql::ast::Expr<'_>,
) -> SqlError {
    if error.sqlstate != crate::sql::eval::sqlstate::UNDEFINED_FUNCTION
        || !error
            .message
            .as_str()
            .starts_with("operator does not exist: ")
    {
        return error;
    }
    let error = at_node(error, expression);
    record(&error, None, Some(BINARY_OPERATOR_HINT));
    error
}

/// Positions a missing comparison operator between a simple `CASE`'s
/// operand and its `WHEN` `value` at the `WHEN` keyword, with PostgreSQL's
/// hint; other errors pass through.
pub(crate) fn operator_at_case_when(
    error: SqlError,
    value: &crate::sql::ast::Expr<'_>,
) -> SqlError {
    if error.sqlstate != crate::sql::eval::sqlstate::UNDEFINED_FUNCTION
        || !error
            .message
            .as_str()
            .starts_with("operator does not exist: ")
    {
        return error;
    }
    let address = core::ptr::from_ref(value) as usize;
    let source = SOURCE.with(Cell::get);
    let position = (!source.copies.is_null())
        .then(|| {
            // with_statement_source keeps the copy map alive with its text.
            let copies = unsafe { core::slice::from_raw_parts(source.copies, source.copies_len) };
            copies
                .iter()
                .find(|copy| copy.len == CASE_WHEN && copy.address == address)
                .map(|copy| character_position(source, copy.at + source.copies_base))
        })
        .flatten();
    record(&error, position, Some(BINARY_OPERATOR_HINT));
    error
}

/// Marks `error` as being about a select-list item: `t.*` at its
/// qualifier, a bare `*` where the parser read it.
pub(crate) fn at_item(error: SqlError, item: &crate::sql::ast::SelectItem<'_>) -> SqlError {
    use crate::sql::ast::SelectItem;
    match item {
        SelectItem::Expr { expression, .. } | SelectItem::RecordStar(expression) => {
            at_expression(error, expression)
        }
        SelectItem::TableWildcard(qualifier) => at_reference(error, qualifier),
        SelectItem::Wildcard(at) => at_parsed_offset(error, at.get()),
    }
}

/// The addresses the copy map may record `expression`'s position under: the
/// node's own, then for a sublink its query's, since a rewrite's copy of the
/// node shares the query, then the query a rebound copy of the query was
/// made from.
fn node_addresses(expression: &crate::sql::ast::Expr<'_>) -> [Option<usize>; 3] {
    let query = sublink_query(expression);
    [
        Some(core::ptr::from_ref(expression) as usize),
        query.map(|select| core::ptr::from_ref(select) as usize),
        query.and_then(|select| select.instrument_origin.map(|origin| origin as usize)),
    ]
}

/// The query of a sublink expression.
pub(crate) fn sublink_query<'e, 'a>(
    expression: &'e crate::sql::ast::Expr<'a>,
) -> Option<&'e crate::sql::ast::Select<'a>> {
    use crate::sql::ast::Expr;
    match expression {
        Expr::Subquery(select)
        | Expr::ArraySubquery(select)
        | Expr::Exists(select)
        | Expr::RowSubquery { select, .. }
        | Expr::InSubquery { select, .. }
        | Expr::QuantifiedSubquery { select, .. } => Some(select),
        _ => None,
    }
}

/// One-based character position of byte offset `at` in the source text.
fn character_position(source: Source, at: usize) -> usize {
    let text = unsafe { core::slice::from_raw_parts(source.text, source.len) };
    1 + text[..at.min(text.len())]
        .iter()
        .filter(|byte| (**byte & 0xC0) != 0x80)
        .count()
}

fn message_hash(message: &dyn core::fmt::Display) -> u64 {
    struct Hasher(u64);
    impl core::fmt::Write for Hasher {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            for byte in text.bytes() {
                // FNV-1a.
                self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
            }
            Ok(())
        }
    }
    let mut hasher = Hasher(0xcbf2_9ce4_8422_2325);
    let _ = core::fmt::Write::write_fmt(&mut hasher, format_args!("{message}"));
    hasher.0
}

/// Marks `error` as being about `subject`, a slice of the statement's AST.
pub(crate) fn at_subject(error: SqlError, subject: &str) -> SqlError {
    let position = locate(subject).map(|(at, source)| character_position(source, at));
    record(&error, position, None);
    error
}

/// PostgreSQL's hint for a type without a default operator class.
pub(crate) const DEFAULT_OPERATOR_CLASS_HINT: &str = "You must specify an operator class for the index or define a default operator class for the data type.";

/// `op_error`'s hint for a binary operator no candidate matches.
pub(crate) fn missing_binary_operator(error: SqlError) -> SqlError {
    with_hint(error, BINARY_OPERATOR_HINT)
}

/// `ParseFuncOrColumn`'s hint for a function call no candidate matches.
pub(crate) fn missing_function(error: SqlError) -> SqlError {
    with_hint(error, FUNCTION_HINT)
}

/// `ParseFuncOrColumn`'s hint for a function call several candidates match.
pub(crate) fn ambiguous_function(error: SqlError) -> SqlError {
    with_hint(error, AMBIGUOUS_FUNCTION_HINT)
}

/// `op_error`'s hint for a binary operator several candidates match.
pub(crate) fn ambiguous_operator(error: SqlError) -> SqlError {
    with_hint(error, AMBIGUOUS_OPERATOR_HINT)
}

/// `get_sort_group_operators`' error for a sort key whose type has no
/// default ordering operator.
pub(crate) fn missing_ordering_operator(type_name: &dyn core::fmt::Display) -> SqlError {
    with_hint(
        crate::sql_err!(
            crate::sql::eval::sqlstate::UNDEFINED_FUNCTION,
            "could not identify an ordering operator for type {}",
            type_name
        ),
        "Use an explicit ordering operator or modify the query.",
    )
}

/// Attaches PostgreSQL's `hint` to `error`.
pub(crate) fn with_hint(error: SqlError, hint: &'static str) -> SqlError {
    record(&error, None, Some(hint));
    error
}

/// The one-based character position of `subject`, a slice of the client's
/// statement, for a notice that points at it; `None` inside a routine's
/// stored text.
pub(crate) fn client_position(subject: &str) -> Option<usize> {
    locate(subject)
        .filter(|(_, source)| !source.internal)
        .map(|(at, source)| character_position(source, at))
}

/// Where a notice about a slice of statement text points.
pub(crate) enum NoticePosition {
    /// A one-based character position in the client's statement.
    Client(usize),
    /// A one-based character position in a query a routine runs.
    Internal(usize),
}

/// Where a notice about `subject` points, in the client's statement or in
/// the routine query being analysed.
pub(crate) fn notice_position(subject: &str) -> Option<NoticePosition> {
    locate(subject).map(|(at, source)| {
        let position = character_position(source, at);
        if source.internal {
            NoticePosition::Internal(position)
        } else {
            NoticePosition::Client(position)
        }
    })
}

/// Positions `error` where the parser recorded `position`.
pub(crate) fn at_source_position(
    error: SqlError,
    position: crate::sql::ast::SourcePosition,
) -> SqlError {
    at_parsed_offset(error, position.get())
}

/// A position at byte `at` of the parsed source.
fn at_parsed_offset(error: SqlError, at: Option<usize>) -> SqlError {
    let source = SOURCE.with(Cell::get);
    let position = at
        .map(|at| at + source.offset_base)
        .filter(|at| !source.text.is_null() && *at <= source.len)
        .map(|at| character_position(source, at));
    record(&error, position, None);
    error
}

/// A position at byte `at` of the parsed source with PostgreSQL's hint.
fn annotated(error: SqlError, at: Option<usize>, hint: &'static str) -> SqlError {
    let source = SOURCE.with(Cell::get);
    let position = at
        .map(|at| at + source.offset_base)
        .filter(|at| !source.text.is_null() && *at <= source.len)
        .map(|at| character_position(source, at));
    record(&error, position, Some(hint));
    error
}

/// Whether `error` reports that the written type name `type_name`, or its
/// schema, does not exist.
pub(crate) fn names_missed_type(error: &SqlError, type_name: &str) -> bool {
    use crate::sql::type_name_miss::{TypeNameMiss, split_type_name};
    let (schema, name) = split_type_name(type_name);
    let message = error.message.as_str();
    let reported = |miss: TypeNameMiss<'_>| miss.error().message.as_str() == message;
    schema.is_some_and(|schema| reported(TypeNameMiss::Schema(schema)))
        || reported(TypeNameMiss::Type { schema, name })
        || reported(TypeNameMiss::Type {
            schema: None,
            name: type_name,
        })
}

/// Positions a missing type or schema raised analysing `expression` at the
/// first cast in it that names that type, as PostgreSQL's analysis of the
/// cast reports it in a statement it analyses. Any other error is returned
/// as it is.
pub(crate) fn type_miss_within(
    error: SqlError,
    expression: &crate::sql::ast::Expr<'_>,
) -> SqlError {
    use crate::sql::type_name_miss::is_type_name_miss;
    if !is_type_name_miss(&error) {
        return error;
    }
    let names = |type_name: &str| names_missed_type(&error, type_name);
    fn find<'e>(
        expression: &'e crate::sql::ast::Expr<'e>,
        names: &dyn Fn(&str) -> bool,
    ) -> Option<&'e str> {
        if let crate::sql::ast::Expr::Cast { type_name, .. } = expression
            && names(type_name)
        {
            return Some(type_name);
        }
        let mut found = None;
        let _ = crate::sql::query::walk_children(expression, &mut |child| {
            if found.is_none() {
                found = find(child, names);
            }
            Ok(())
        });
        found
    }
    match find(expression, &names) {
        Some(type_name) => at_reference(error, type_name),
        None => error,
    }
}

/// Positions an error raised analysing `expression` at the part PostgreSQL
/// names: a cast's unknown type or failed constant, an unknown function or
/// an unknown operator.
pub(crate) fn expression_error(
    error: SqlError,
    expression: &crate::sql::ast::Expr<'_>,
) -> SqlError {
    use crate::sql::ast::Expr;
    use crate::sql::eval::sqlstate;
    let state = error.sqlstate.as_str();
    let message = error.message.as_str();
    match expression {
        Expr::Column { qualifier, name } => column_reference(error, *qualifier, name),
        // An aggregate placed where its query cannot compute it.
        Expr::Call {
            source_position, ..
        } if state == sqlstate::GROUPING_ERROR && message.starts_with("aggregate function") => {
            at_parsed_offset(error, source_position.get())
        }
        Expr::Cast {
            type_name,
            operand,
            source_position,
            ..
        } => {
            if crate::sql::type_name_miss::is_type_name_miss(&error) {
                at_subject(error, type_name)
            } else if state == sqlstate::CANNOT_COERCE
                && message.starts_with("cannot cast type ")
                && type_name.ends_with("[]")
                && let Some(element) = first_array_element(operand)
            {
                // A cast of an `ARRAY[...]` to an array type coerces its
                // elements, the first of which fails.
                at_expression(error, element)
            } else if state == sqlstate::CANNOT_COERCE && message.starts_with("cannot cast type ") {
                at_parsed_offset(error, source_position.get())
            } else if state.starts_with("22")
                && let Some(literal) = failed_array_literal(operand, message)
            {
                // A cast of an `ARRAY[...]` converts each element: the
                // literal whose input failed is the one the message quotes.
                at_subject(error, literal)
            } else if let Expr::Str(literal) = unknown_literal(operand)
                && (state.starts_with("22")
                    // An object-identifier type's input looks the name up:
                    // any failure of it is the literal's.
                    || crate::sql::types::ColType::from_sql_name(type_name)
                        .is_some_and(crate::sql::types::ColType::is_reg_object)
                        && error.sqlstate.internal_control().is_none())
                // A built-in type's and a domain's length coercion run after
                // the input; a composite's and a domain array's input apply
                // their fields' and base type's modifiers themselves.
                && !error.is_type_modifier_coercion()
                && (!is_type_modifier_failure(message)
                    || crate::sql::types::ColType::from_sql_name(
                        type_name.trim_end_matches("[]"),
                    )
                    .is_none())

            {
                at_subject(error, literal)
            } else {
                error
            }
        }
        Expr::Call {
            name,
            source_position,
            args,
            ..
        } if state == sqlstate::UNDEFINED_FUNCTION
            && message.starts_with("operator ")
            && crate::sql::ast::catalog_operator_call(name).is_some() =>
        {
            let hint = if args.len() == 1 {
                UNARY_OPERATOR_HINT
            } else {
                BINARY_OPERATOR_HINT
            };
            annotated(error, source_position.get(), hint)
        }
        Expr::Call {
            name,
            source_position,
            ..
        // A quoted name is a function signature that text input names
        // (`'f()'::regprocedure`), which PostgreSQL reports without a hint.
        } if state == sqlstate::UNDEFINED_FUNCTION
            && message.starts_with("function ")
            && !message.starts_with("function \"") =>
        {
            match source_position.get() {
                Some(at) => annotated(error, Some(at), FUNCTION_HINT),
                None => {
                    let error = at_subject(error, name);
                    annotated(error, None, FUNCTION_HINT)
                }
            }
        }
        // An operator's explicit schema is looked up at the operator.
        Expr::Call {
            name,
            source_position,
            ..
        } if state == sqlstate::INVALID_SCHEMA_NAME
            && crate::sql::ast::catalog_operator_call(name)
                .and_then(|(schema, _)| schema)
                .is_some_and(|schema| {
                    message
                        .strip_prefix("schema \"")
                        .and_then(|rest| rest.strip_suffix("\" does not exist"))
                        == Some(schema)
                }) =>
        {
            at_parsed_offset(error, source_position.get())
        }
        // NULLIF's equality operator is resolved at the call.
        Expr::Call {
            name: "nullif",
            kind: crate::sql::ast::CallKind::SqlSyntax,
            source_position,
            ..
        } if (state == sqlstate::UNDEFINED_FUNCTION
            && message.starts_with("operator does not exist: "))
            || (state == sqlstate::AMBIGUOUS_FUNCTION
                && message.starts_with("operator is not unique: ")) =>
        {
            at_parsed_offset(error, source_position.get())
        }
        // A function call that selected a procedure.
        Expr::Call {
            source_position, ..
        } if state == sqlstate::WRONG_OBJECT_TYPE && message.ends_with(") is a procedure") => {
            at_parsed_offset(error, source_position.get())
        }
        Expr::Call {
            name,
            source_position,
            ..
        } if state == sqlstate::AMBIGUOUS_FUNCTION
            && message.starts_with("function ")
            && message.ends_with(") is not unique") =>
        {
            match source_position.get() {
                Some(at) => annotated(error, Some(at), AMBIGUOUS_FUNCTION_HINT),
                None => {
                    let error = at_subject(error, name);
                    annotated(error, None, AMBIGUOUS_FUNCTION_HINT)
                }
            }
        }
        Expr::Binary {
            source_position, ..
        } if state == sqlstate::UNDEFINED_FUNCTION && message.starts_with("operator ") => {
            annotated(error, source_position.get(), BINARY_OPERATOR_HINT)
        }
        Expr::Binary {
            source_position, ..
        } if state == sqlstate::AMBIGUOUS_FUNCTION
            && message.starts_with("operator is not unique: ") =>
        {
            annotated(error, source_position.get(), AMBIGUOUS_OPERATOR_HINT)
        }
        Expr::Unary {
            source_position, ..
        } if state == sqlstate::UNDEFINED_FUNCTION && message.starts_with("operator ") => {
            annotated(error, source_position.get(), UNARY_OPERATOR_HINT)
        }
        // The operator a pattern match, IN list or quantified comparison
        // resolves.
        Expr::Like {
            source_position, ..
        }
        | Expr::Match {
            source_position, ..
        }
        | Expr::InList {
            source_position, ..
        }
        | Expr::AnyAll {
            source_position, ..
        } if state == sqlstate::UNDEFINED_FUNCTION
            && message.starts_with("operator does not exist: ") =>
        {
            annotated(error, source_position.get(), BINARY_OPERATOR_HINT)
        }
        Expr::InSubquery { .. } | Expr::QuantifiedSubquery { .. }
            if state == sqlstate::UNDEFINED_FUNCTION
                && message.starts_with("operator does not exist: ") =>
        {
            operator_at_node(error, expression)
        }
        Expr::Param(_) if state == sqlstate::UNDEFINED_PARAMETER => {
            at_expression(error, expression)
        }
        Expr::AnyAll {
            source_position, ..
        } if state == sqlstate::WRONG_OBJECT_TYPE
            && message == "op ANY/ALL (array) requires array on right side" =>
        {
            at_parsed_offset(error, source_position.get())
        }
        // An `ARRAY[]` with no type to take, at its `ARRAY`.
        Expr::Array([])
            if state == sqlstate::INDETERMINATE_DATATYPE
                && message == "cannot determine type of empty array" =>
        {
            at_expression(error, expression)
        }
        // A named row type without the field is reported where the row got
        // its type: a cast's `::`, or its literal; a cast to `record`
        // changes nothing.
        Expr::Field { base, .. }
            if state == sqlstate::UNDEFINED_COLUMN
                && message.contains("\" not found in data type ") =>
        {
            let mut typed = *base;
            while let Expr::Cast {
                operand, type_name, ..
            } = typed
                && type_name.eq_ignore_ascii_case("record")
            {
                typed = operand;
            }
            match typed {
                Expr::Cast {
                    operand: Expr::Str(literal),
                    ..
                } => at_subject(error, literal),
                Expr::Cast {
                    source_position, ..
                } => at_parsed_offset(error, source_position.get()),
                _ => at_expression(error, typed),
            }
        }
        // A `.*` outside a target list is reported where its selection
        // starts.
        Expr::Field { field: "*", .. }
            if state == sqlstate::FEATURE_NOT_SUPPORTED
                && message == "row expansion via \"*\" is not supported here" =>
        {
            at_expression(error, expression)
        }
        // A field selection PostgreSQL cannot resolve is reported at its
        // base expression.
        Expr::Field { base, field }
            if (state == sqlstate::WRONG_OBJECT_TYPE
                && message.starts_with("column notation ."))
                || (state == sqlstate::UNDEFINED_COLUMN
                    && (message.starts_with("could not identify column ")
                        || message.ends_with(
                            crate::stack_format!(80, ".{} does not exist", field).as_str(),
                        ))) =>
        {
            at_expression(error, base)
        }
        _ => error,
    }
}

/// A literal through casts to `unknown`, which leave it an untyped literal.
fn unknown_literal<'e, 'a>(
    mut expression: &'e crate::sql::ast::Expr<'a>,
) -> &'e crate::sql::ast::Expr<'a> {
    while let crate::sql::ast::Expr::Cast {
        operand, type_name, ..
    } = expression
        && type_name.eq_ignore_ascii_case("unknown")
    {
        expression = operand;
    }
    expression
}

/// The first literal element of an `ARRAY[...]` constructor, looking through
/// nested constructors, that an input failure's `message` quotes.
fn failed_array_literal<'e>(
    expression: &'e crate::sql::ast::Expr<'_>,
    message: &str,
) -> Option<&'e str> {
    let crate::sql::ast::Expr::Array(elements) = expression else {
        return None;
    };
    elements.iter().find_map(|element| match element {
        crate::sql::ast::Expr::Str(literal)
            if message.match_indices(*literal).any(|(at, _)| {
                message[..at].ends_with('"') && message[at + literal.len()..].starts_with('"')
            }) =>
        {
            Some(*literal)
        }
        nested => failed_array_literal(nested, message),
    })
}

/// The first scalar element of an `ARRAY[...]` constructor, looking through
/// nested constructors.
fn first_array_element<'e, 'a>(
    expression: &'e crate::sql::ast::Expr<'a>,
) -> Option<&'e crate::sql::ast::Expr<'a>> {
    match expression {
        crate::sql::ast::Expr::Array([first, ..]) => first_array_element(first).or(Some(*first)),
        _ => None,
    }
}

/// Records `position` and `hint` for `error`; the innermost analysis site
/// that saw it names its subject, so an existing record keeps its parts.
fn record(error: &SqlError, position: Option<usize>, hint: Option<&'static str>) {
    if error.sqlstate.internal_control().is_some() || (position.is_none() && hint.is_none()) {
        return;
    }
    let message_hash = message_hash(&error.message);
    PENDING.with(|pending| {
        let mut pending = pending.borrow_mut();
        let known = pending
            .take()
            .filter(|known| known.sqlstate == error.sqlstate && known.message_hash == message_hash);
        *pending = Some(Pending {
            sqlstate: error.sqlstate,
            message_hash,
            position: known.as_ref().and_then(|known| known.position).or(position),
            hint: known.as_ref().and_then(|known| known.hint).or(hint),
            suggested: known.as_ref().is_some_and(|known| known.suggested),
            note: known.and_then(|known| known.note),
        })
    });
}

/// Removes the cursor position recorded for `error`, keeping its hint, so an
/// internal query can report it instead.
pub(crate) fn take_position(error: &SqlError) -> Option<usize> {
    let message_hash = message_hash(&error.message);
    PENDING.with(|pending| {
        let mut pending = pending.borrow_mut();
        let known = pending.as_mut().filter(|known| {
            known.sqlstate == error.sqlstate && known.message_hash == message_hash
        })?;
        known.position.take()
    })
}

/// `error` as PostgreSQL raises it outside parse analysis: without the
/// position or notes an earlier analysis of the same name recorded.
pub(crate) fn unannotated(error: SqlError) -> SqlError {
    let message_hash = message_hash(&error.message);
    PENDING.with(|pending| {
        let mut pending = pending.borrow_mut();
        if pending.as_ref().is_some_and(|known| {
            known.sqlstate == error.sqlstate && known.message_hash == message_hash
        }) {
            *pending = None;
        }
    });
    error
}

/// Positions a syntax error at byte `cursor` of a query a routine runs, the
/// text it was parsed from. Client statements report their syntax error
/// cursor directly.
pub(crate) fn internal_parse_cursor(error: &SqlError, cursor: usize) {
    let source = SOURCE.with(Cell::get);
    if source.internal && cursor <= source.len {
        record(error, Some(character_position(source, cursor)), None);
    }
}

/// Runs `probe`, an evaluation whose own errors are discarded, keeping the
/// position, hint, diagnostic and context recorded for the error being
/// reported.
pub(crate) fn preserving_pending<R>(probe: impl FnOnce() -> R) -> R {
    let pending = PENDING.with(|pending| pending.borrow().clone());
    let diagnostic = crate::sql::eval::take_diagnostic();
    let result = crate::sql::error_context::without_recording(probe);
    PENDING.with(|slot| *slot.borrow_mut() = pending);
    let _ = crate::sql::eval::take_diagnostic();
    if let Some(diagnostic) = diagnostic {
        crate::sql::eval::stash_full_diagnostic(diagnostic);
    }
    result
}

/// The analysis error recorded so far, for [`restore_pending`] to put back
/// when a lookup that failed is answered elsewhere: its position and notes
/// belong to no error the statement reports.
#[must_use]
pub(crate) struct SavedPending(Option<Pending>);

pub(crate) fn save_pending() -> SavedPending {
    SavedPending(PENDING.with(|pending| pending.borrow().clone()))
}

pub(crate) fn restore_pending(saved: SavedPending) {
    PENDING.with(|pending| *pending.borrow_mut() = saved.0);
}

/// Restores a position [`take_position`] removed.
pub(crate) fn restore_position(error: &SqlError, position: usize) {
    record(error, Some(position), None);
}

/// Runs `run` with `text`, a query a routine runs, as the source its
/// analysis errors are positioned in.
pub(crate) fn with_internal_source<R>(text: &str, run: impl FnOnce() -> R) -> R {
    with_internal_parsed_source(text, &[], run)
}

/// [`with_internal_source`] for `text` of which `parsed` was parsed on its
/// own: an assignment's expression, whose parse offsets count from the
/// expression. An expression that is not a part of `text` keeps `text`'s
/// offsets.
pub(crate) fn with_internal_part_source<R>(text: &str, parsed: &str, run: impl FnOnce() -> R) -> R {
    let offset = (parsed.as_ptr() as usize)
        .checked_sub(text.as_ptr() as usize)
        .filter(|offset| *offset + parsed.len() <= text.len())
        .unwrap_or(0);
    with_internal_source_from(text, &[], offset, run)
}

/// [`with_internal_source`] for `text` parsed with its node positions
/// recorded in `copies`, so [`at_node`] can position an error at a node.
pub(crate) fn with_internal_parsed_source<R>(
    text: &str,
    copies: &[SourceCopy],
    run: impl FnOnce() -> R,
) -> R {
    with_internal_source_from(text, copies, 0, run)
}

fn with_internal_source_from<R>(
    text: &str,
    copies: &[SourceCopy],
    offset_base: usize,
    run: impl FnOnce() -> R,
) -> R {
    let _scope = SourceScope(
        SOURCE.with(|source| {
            source.replace(Source {
                text: text.as_ptr(),
                len: text.len(),
                copies: copies.as_ptr(),
                copies_len: copies.len(),
                offset_base,
                copies_base: 0,
                internal: true,
            })
        }),
        ANALYZED.with(|flag| flag.replace(true)),
    );
    run()
}

/// Runs `run` with `text`, a catalog definition a statement parses again
/// (an index `ALTER COLUMN TYPE` defines again), parsed with `copies`, as
/// the source analysis errors are positioned in. PostgreSQL reports such a
/// position as the statement's cursor, though it counts in `text`.
pub(crate) fn with_redefinition_source<R>(
    text: &str,
    copies: &[SourceCopy],
    run: impl FnOnce() -> R,
) -> R {
    let _scope = SourceScope(
        SOURCE.with(|source| {
            source.replace(Source {
                text: text.as_ptr(),
                len: text.len(),
                copies: copies.as_ptr(),
                copies_len: copies.len(),
                offset_base: 0,
                copies_base: 0,
                internal: false,
            })
        }),
        ANALYZED.with(|flag| flag.replace(true)),
    );
    run()
}

/// Where a verbatim copy of a piece of statement text lives. Positioning
/// compares addresses only, so the copy need not be borrowed meanwhile.
#[derive(Clone, Copy)]
pub(crate) struct CopiedText {
    address: usize,
    len: usize,
}

impl CopiedText {
    pub(crate) fn of(copy: &str) -> Self {
        Self {
            address: copy.as_ptr() as usize,
            len: copy.len(),
        }
    }
}

/// Runs `run` positioning subjects inside `copy`, a verbatim copy of
/// `written`, where `written` appears in the installed statement text.
pub(crate) fn with_copied_source<R>(written: &str, copy: CopiedText, run: impl FnOnce() -> R) -> R {
    let Some((at, current)) = locate(written) else {
        return run();
    };
    let copies = [SourceCopy {
        address: copy.address,
        len: copy.len,
        at,
    }];
    let _scope = SourceScope(
        SOURCE.with(|installed| {
            installed.replace(Source {
                copies: copies.as_ptr(),
                copies_len: copies.len(),
                // The copy was parsed on its own: its parsed offsets start
                // where `written` does.
                offset_base: at,
                ..current
            })
        }),
        ANALYZED.with(Cell::get),
    );
    run()
}

/// Runs `run` positioning relation and column lookups in the installed
/// statement text, for a utility statement that analyses queries written
/// inside it (`CREATE RULE`).
pub(crate) fn with_analysis<R>(run: impl FnOnce() -> R) -> R {
    let _scope = SourceScope(
        SOURCE.with(Cell::get),
        ANALYZED.with(|flag| flag.replace(true)),
    );
    run()
}

/// Runs `run` positioning relation and column lookups in the installed
/// statement text, for queries parsed from `text`, a slice of it written
/// inside a utility statement (a `CREATE FUNCTION ... BEGIN ATOMIC` body):
/// their parsed offsets count from the slice's start.
pub(crate) fn with_analysis_in<R>(text: &str, run: impl FnOnce() -> R) -> R {
    with_analysis_of_parsed(text, None, run)
}

/// [`with_analysis_in`] for a statement parsed on its own from `text`, whose
/// parser recorded `copies` relative to `text`.
pub(crate) fn with_analysis_of_parsed<R>(
    text: &str,
    copies: Option<&[SourceCopy]>,
    run: impl FnOnce() -> R,
) -> R {
    let current = SOURCE.with(Cell::get);
    let start = current.text as usize;
    let address = text.as_ptr() as usize;
    let mut source = current;
    if !current.text.is_null() && address >= start && address + text.len() <= start + current.len {
        source.offset_base = address - start;
        if let Some(copies) = copies {
            source.copies = copies.as_ptr();
            source.copies_len = copies.len();
            source.copies_base = address - start;
        }
    }
    let _scope = SourceScope(
        SOURCE.with(|installed| installed.replace(source)),
        ANALYZED.with(|flag| flag.replace(true)),
    );
    run()
}

/// Names `text`, a dynamic query a routine has just built, as the internal
/// source of the enclosing [`with_internal_source`] scope.
pub(crate) fn set_internal_source(text: &str) {
    SOURCE.with(|source| {
        let mut current = source.get();
        if current.internal {
            current.text = text.as_ptr();
            current.len = text.len();
            source.set(current);
        }
    });
}

/// Installs `copies`, the parser's record of tokens copied from `text`, for
/// the internal query `text` while it is the installed source, so its
/// folded names and constants can be positioned. The copies live in the
/// arena with the statement parsed from `text`, which runs inside the
/// internal source's scope.
pub(crate) fn set_internal_copies(text: &str, copies: &[SourceCopy]) {
    SOURCE.with(|source| {
        let mut current = source.get();
        if current.internal && current.text == text.as_ptr() && current.len == text.len() {
            current.copies = copies.as_ptr();
            current.copies_len = copies.len();
            current.copies_base = 0;
            source.set(current);
        }
    });
}

/// [`set_internal_copies`] for `text` parsed from its own copy of the
/// installed internal query (a cursor keeps its query in its own arena):
/// the whole copy is recorded as written at the query's start, ahead of the
/// parser's copies, all in `arena`, which outlives the query's run.
pub(crate) fn set_copied_internal_copies(
    text: &str,
    copies: &[SourceCopy],
    arena: &Arena,
) -> Result<(), SqlError> {
    let installed = SOURCE.with(Cell::get);
    if !installed.internal || installed.text.is_null() {
        return Ok(());
    }
    if installed.text == text.as_ptr() && installed.len == text.len() {
        set_internal_copies(text, copies);
        return Ok(());
    }
    // The installed text outlives its scope's statements.
    let installed_text = unsafe { core::slice::from_raw_parts(installed.text, installed.len) };
    if installed_text != text.as_bytes() {
        return Ok(());
    }
    let whole = SourceCopy {
        address: text.as_ptr() as usize,
        len: text.len(),
        at: 0,
    };
    let recorded = arena
        .alloc_slice_with(copies.len() + 1, |index| {
            if index == 0 { whole } else { copies[index - 1] }
        })
        .map_err(|_| crate::sql::eval::arena_full())?;
    SOURCE.with(|source| {
        let mut current = source.get();
        current.copies = recorded.as_ptr();
        current.copies_len = recorded.len();
        current.copies_base = 0;
        source.set(current);
    });
    Ok(())
}

/// The position and hint recorded for the error being reported, if it is
/// the error they were computed for.
pub(crate) fn take_annotation(sqlstate: &str, message: &dyn core::fmt::Display) -> Annotation {
    let Some(pending) = PENDING.with(|pending| pending.borrow_mut().take()) else {
        return Annotation::default();
    };
    if pending.sqlstate == sqlstate && pending.message_hash == message_hash(message) {
        Annotation {
            position: pending.position,
            hint: pending.hint,
            note: pending.note,
        }
    } else {
        Annotation::default()
    }
}

/// The DETAIL and HINT analysis recorded for an error that a PL/pgSQL
/// handler may catch, held apart while cleanup runs other SQL. A caught
/// error shows them to `GET STACKED DIAGNOSTICS`; [`HeldAnnotation::restore`]
/// returns them for the client when the error propagates.
pub(crate) struct HeldAnnotation(Option<Pending>);

pub(crate) fn hold_annotation(error: &SqlError) -> HeldAnnotation {
    let message_hash = message_hash(&error.message);
    PENDING.with(|pending| {
        let mut pending = pending.borrow_mut();
        if pending.as_ref().is_some_and(|known| {
            known.sqlstate == error.sqlstate && known.message_hash == message_hash
        }) {
            HeldAnnotation(pending.take())
        } else {
            HeldAnnotation(None)
        }
    })
}

impl HeldAnnotation {
    /// The `54000` reported instead of a note that did not fit.
    pub(crate) fn exhaustion(&self) -> Option<SqlError> {
        match self.0.as_ref()?.note {
            Some(AnalysisNote::Exhausted(exhausted)) => Some(exhausted.error()),
            _ => None,
        }
    }

    pub(crate) fn detail(&self) -> Option<&str> {
        match &self.0.as_ref()?.note {
            Some(AnalysisNote::Detail(detail)) => Some(detail.as_str()),
            _ => None,
        }
    }

    /// The hint the client would see: a fixed hint before a computed one.
    pub(crate) fn hint(&self) -> Option<&str> {
        let pending = self.0.as_ref()?;
        pending.hint.or(match &pending.note {
            Some(AnalysisNote::Hint(hint)) => Some(hint.as_str()),
            Some(AnalysisNote::Suggestion(hint)) => Some(hint.as_str()),
            _ => None,
        })
    }

    pub(crate) fn restore(self) {
        if let Some(held) = self.0 {
            PENDING.with(|pending| *pending.borrow_mut() = Some(held));
        }
    }
}

/// Positions a failed column reference `qualifier.name` at its start, for
/// the errors PostgreSQL positions there: an unknown, ambiguous or ungrouped
/// column and a missing or invalid FROM-clause entry.
pub(crate) fn column_reference(error: SqlError, qualifier: Option<&str>, name: &str) -> SqlError {
    use crate::sql::eval::sqlstate;
    if is_record_field_failure(&error) {
        return error;
    }
    if matches!(
        error.sqlstate.as_str(),
        sqlstate::UNDEFINED_COLUMN
            | sqlstate::UNDEFINED_TABLE
            | sqlstate::AMBIGUOUS_COLUMN
            | sqlstate::GROUPING_ERROR
    ) {
        // An INSERT source naming its target, which is in the range table
        // but out of the query's reach.
        let error = match qualifier {
            Some(qualifier)
                if error.sqlstate.as_str() == sqlstate::UNDEFINED_TABLE
                    && error
                        .message
                        .as_str()
                        .starts_with("missing FROM-clause entry")
                    && crate::sql::column_suggestion::hidden_target_named(qualifier) =>
            {
                crate::sql::query::unreachable_entry(qualifier)
            }
            _ => error,
        };
        let error = at_reference(error, qualifier.unwrap_or(name));
        // A reference no FROM item answers still searches the earlier
        // branches of an enclosing set operation and an INSERT's hidden
        // target for a suggestion.
        if crate::sql::column_suggestion::enclosing_entries_in_reach() && !has_pending_note(&error)
        {
            with_column_suggestion(
                error,
                &crate::sql::column_suggestion::ColumnSuggestion::new(qualifier, name),
            )
        } else {
            error
        }
    } else {
        error
    }
}

/// A procedural record's missing field: PostgreSQL resolves the field while
/// planning the expression that names it and reports it without a position.
pub(crate) fn is_record_field_failure(error: &SqlError) -> bool {
    let message = error.message.as_str();
    error.sqlstate == crate::sql::eval::sqlstate::UNDEFINED_COLUMN
        && message.starts_with("record \"")
        && message.contains("\" has no field \"")
}

/// A cast's type modifier is applied after the constant's input, when the
/// statement runs, so PostgreSQL reports these failures without a position.
fn is_type_modifier_failure(message: &str) -> bool {
    message == "numeric field overflow"
        || message.starts_with("value too long for type")
        || message.starts_with("bit string length")
        || message.starts_with("bit string too long")
}

/// An error whose message `write` writes, kept whole (see
/// [`crate::sql::error_text`]). `write` may fail with an error of its own.
pub(crate) fn full_message_error(
    sqlstate: impl Into<crate::sql::eval::SqlState>,
    write: impl FnOnce(&mut dyn core::fmt::Write) -> Result<(), SqlError>,
) -> SqlError {
    let mut text = crate::sql::error_text::TextWriter::new();
    if let Err(error) = write(&mut text) {
        return error;
    }
    match text.finish() {
        Ok(message) => SqlError {
            sqlstate: sqlstate.into(),
            message,
        },
        Err(exhausted) => exhausted.error(),
    }
}

/// A syntax error in a routine body written in the statement text, at its
/// place in that text, as PostgreSQL's `function_parse_error_transpose`
/// reports it. `body` is the parsed body and `error` indexes it.
pub(crate) fn body_parse_error(error: &crate::sql::parser::ParseError, body: &str) -> SqlError {
    let sql_error = crate::sql::parse_error_to_sql(error);
    let position = error.cursor.and_then(|cursor| body_position(cursor, body));
    record(&sql_error, position, error.hint);
    sql_error
}

/// An analysis error positioned in a routine body (the internal source it
/// was analysed under), moved to the body's place in the statement text.
/// `body` is the body as written in that text.
pub(crate) fn body_analysis_error(error: SqlError, analysed: &str, body: &str) -> SqlError {
    let Some(position) = take_position(&error) else {
        return error;
    };
    let cursor = analysed
        .char_indices()
        .nth(position.saturating_sub(1))
        .map_or(analysed.len(), |(at, _)| at);
    if let Some(position) = body_position(cursor, body) {
        record(&error, Some(position), None);
    }
    error
}

/// The one-based character position in the statement text of byte `cursor`
/// of `body`, a string constant written in it.
fn body_position(cursor: usize, body: &str) -> Option<usize> {
    {
        let (token_at, source) = locate(body)?;
        let text = unsafe { core::slice::from_raw_parts(source.text, source.len) };
        let at = match text.get(token_at) {
            // A dollar-quoted body is written verbatim after its tag.
            Some(b'$') => {
                let tag = text[token_at + 1..].iter().position(|byte| *byte == b'$')?;
                token_at + tag + 2 + cursor
            }
            // A plain string literal: each doubled quote is one body quote.
            Some(b'\'') => {
                let mut at = token_at + 1;
                for _ in 0..cursor {
                    at += if text.get(at) == Some(&b'\'') { 2 } else { 1 };
                }
                at
            }
            _ => return None,
        };
        (at <= source.len).then(|| character_position(source, at))
    }
}
