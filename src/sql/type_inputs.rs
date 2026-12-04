//! Once-bound SQL type inputs, owned by the SQL source that was analyzed.

use super::{
    ast::{Collation, Expr},
    eval::{SqlError, sqlstate},
    types::Datum,
};
use crate::mem::{arena::Arena, buffer::FixedBuf};
use crate::sql_err;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoutineInputKind {
    Sql,
    Plpgsql,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssignmentNode {
    Values { row: usize, value: usize },
    Update { assignment: usize },
    OnConflict { assignment: usize },
    Merge { when: usize, value: usize },
    SelectOutput { output: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AssignmentSite {
    pub statement_position: usize,
    pub node: AssignmentNode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    CreateRoutineValidation {
        statement: Option<usize>,
    },
    RootCommand {
        statement: usize,
    },
    SqlProcedureBody {
        routine_oid: i32,
        definition_version: u64,
    },
    RuntimeRoutineInstance {
        kind: RoutineInputKind,
        routine_oid: i32,
        definition_version: u64,
        specialization: u64,
    },
    SqlRoutineCallSite {
        routine_oid: i32,
        definition_version: u64,
        callsite: usize,
    },
    ArrayElementRoutineCallSite {
        routine_oid: i32,
        definition_version: u64,
        position: usize,
        element: usize,
    },
    SqlInlineAttempt {
        routine_oid: i32,
        definition_version: u64,
        site: super::query::InvocationSite,
    },
    AssignmentRoutineCallSite {
        routine_oid: i32,
        definition_version: u64,
        site: AssignmentSite,
    },
    PlpgsqlBodyExpression {
        routine_oid: i32,
        definition_version: u64,
        expression: usize,
    },
    PlpgsqlAnonymousExpression {
        expression: usize,
    },
    UnlocatedRoutineBody {
        routine_oid: i32,
        definition_version: u64,
    },
}

impl Source {
    pub(crate) fn routine_definition(self) -> Option<(i32, u64)> {
        match self {
            Self::SqlProcedureBody {
                routine_oid,
                definition_version,
            }
            | Self::RuntimeRoutineInstance {
                routine_oid,
                definition_version,
                ..
            }
            | Self::SqlRoutineCallSite {
                routine_oid,
                definition_version,
                ..
            }
            | Self::ArrayElementRoutineCallSite {
                routine_oid,
                definition_version,
                ..
            }
            | Self::SqlInlineAttempt {
                routine_oid,
                definition_version,
                ..
            }
            | Self::AssignmentRoutineCallSite {
                routine_oid,
                definition_version,
                ..
            }
            | Self::PlpgsqlBodyExpression {
                routine_oid,
                definition_version,
                ..
            }
            | Self::UnlocatedRoutineBody {
                routine_oid,
                definition_version,
            } => Some((routine_oid, definition_version)),
            Self::RootCommand { .. }
            | Self::CreateRoutineValidation { .. }
            | Self::PlpgsqlAnonymousExpression { .. } => None,
        }
    }
}

#[derive(Clone, Copy)]
struct ActiveSource {
    source: Source,
    text: *const str,
    bindings: *const (),
    binding_count: usize,
}

thread_local! {
    static ACTIVE_SOURCE: core::cell::Cell<Option<ActiveSource>> = const { core::cell::Cell::new(None) };
}

struct ActiveSourceGuard<'a> {
    previous: Option<ActiveSource>,
    _borrow: core::marker::PhantomData<(&'a str, &'a [Binding<'a>])>,
    _not_send: core::marker::PhantomData<*mut ()>,
}

impl Drop for ActiveSourceGuard<'_> {
    fn drop(&mut self) {
        ACTIVE_SOURCE.with(|active| active.set(self.previous));
    }
}

fn enter_source<'a>(
    source: Source,
    text: &'a str,
    bindings: &'a [Binding<'a>],
) -> ActiveSourceGuard<'a> {
    let previous = ACTIVE_SOURCE.with(|active| {
        active.replace(Some(ActiveSource {
            source,
            text: text as *const str,
            bindings: bindings.as_ptr().cast(),
            binding_count: bindings.len(),
        }))
    });
    ActiveSourceGuard {
        previous,
        _borrow: core::marker::PhantomData,
        _not_send: core::marker::PhantomData,
    }
}

pub(crate) fn with_source<R>(
    source: Source,
    text: &str,
    bindings: &[Binding<'_>],
    execute: impl FnOnce() -> R,
) -> R {
    let _source = enter_source(source, text, bindings);
    execute()
}

#[cfg(test)]
fn active_source() -> Option<Source> {
    ACTIVE_SOURCE.with(|active| active.get().map(|source| source.source))
}

pub(crate) fn inspect_active_source<R>(inspect: impl FnOnce(Source, &str) -> R) -> Option<R> {
    let active = ACTIVE_SOURCE.with(core::cell::Cell::get)?;
    // SAFETY: the source guard retains this text for the entire callback.
    Some(inspect(active.source, unsafe { &*active.text }))
}

pub(crate) fn active_source_position(fragment: &str) -> Result<Option<(Source, usize)>, SqlError> {
    let Some(active) = ACTIVE_SOURCE.with(core::cell::Cell::get) else {
        return Ok(None);
    };
    // The closure-only source scope owns this text; only copied identities leave.
    let text = unsafe { &*active.text };
    let Some(start) = (fragment.as_ptr() as usize).checked_sub(text.as_ptr() as usize) else {
        return Ok(None);
    };
    let end = start.checked_add(fragment.len()).ok_or_else(invalid)?;
    if end > text.len() {
        return Ok(None);
    }
    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return Err(invalid());
    }
    Ok(Some((active.source, start)))
}

/// An active source is borrowed only while its guard is on this thread.
/// Returned descriptors and payloads are copied into the destination owner.
pub(crate) fn bindings_for_active_source<'a>(
    source_slice: &str,
    arena: &'a Arena,
) -> Result<Option<&'a [Binding<'a>]>, SqlError> {
    let Some(active) = ACTIVE_SOURCE.with(core::cell::Cell::get) else {
        return Ok(None);
    };
    // SAFETY: enter_source borrows these values until its non-Send guard is
    // dropped. No reference into that scoped owner escapes this function.
    let (text, bindings) = unsafe {
        (
            &*active.text,
            core::slice::from_raw_parts(
                active.bindings.cast::<Binding<'_>>(),
                active.binding_count,
            ),
        )
    };
    let start = text.as_ptr() as usize;
    let end = start.checked_add(text.len()).ok_or_else(invalid)?;
    let selected_start = source_slice.as_ptr() as usize;
    let selected_end = selected_start
        .checked_add(source_slice.len())
        .ok_or_else(invalid)?;
    if selected_start < start || selected_end > end {
        return Ok(None);
    }
    let converted = active_converted_bindings(text, arena)?;
    let bindings = if converted.is_empty() {
        bindings
    } else {
        // A definition the statement stores keeps the constants its
        // analysis made, beside the inputs the statement was admitted with.
        let merged = arena
            .alloc_slice_with(bindings.len() + converted.len(), |index| {
                bindings
                    .get(index)
                    .copied()
                    .unwrap_or(converted[index - bindings.len()])
            })
            .map_err(|_| super::query::arena_full_pub())?;
        let mut count = bindings.len();
        for index in bindings.len()..merged.len() {
            let candidate = merged[index];
            if !merged[..bindings.len()]
                .iter()
                .any(|binding| binding.start < candidate.end && candidate.start < binding.end)
            {
                merged[count] = candidate;
                count += 1;
            }
        }
        let merged = &mut merged[..count];
        merged.sort_unstable_by_key(|binding| (binding.start, binding.end, binding.kind));
        &*merged
    };
    let selected = bindings_for_source(text, bindings, source_slice, arena)?;
    let output = arena
        .alloc_slice_with(selected.len(), |_| Binding {
            kind: InputKind::ExplicitCast,
            start: 0,
            end: 0,
            type_oid: 0,
            type_mod: -1,
            collation: None,
            encoded: &[],
        })
        .map_err(|_| super::query::arena_full_pub())?;
    for (output, binding) in output.iter_mut().zip(selected) {
        let encoded = arena
            .alloc_slice_copy(binding.encoded)
            .map_err(|_| super::query::arena_full_pub())?;
        *output = Binding {
            encoded,
            ..*binding
        };
    }
    Ok(Some(output))
}

/// The built-in type each UNKNOWN literal of a statement converts to, as
/// the statement's analysis finds it. `PREPARE` converts those literals once.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiteralTarget {
    Unseen,
    Type(i32),
    /// Analysis converted the literal to two different types.
    Conflicting,
}

pub(crate) struct LiteralTargets<'a> {
    /// The statement source whose spans `literals` and `candidates` give.
    pub text: &'a str,
    pub literals: &'a [(&'a Expr<'a>, super::parser::NamespaceSource)],
    pub candidates: &'a [Candidate<'a>],
    pub targets: &'a [core::cell::Cell<LiteralTarget>],
    /// The encoded value analysis made of each literal it converted to its
    /// `Type` target, which binding uses rather than converting it again.
    pub values: &'a [core::cell::Cell<Option<&'a [u8]>>],
    /// Holds the encoded values.
    pub arena: &'a Arena,
}

impl<'a> LiteralTargets<'a> {
    /// A recorder for `literals`, with every literal unseen.
    pub(crate) fn new(
        text: &'a str,
        literals: &'a [(&'a Expr<'a>, super::parser::NamespaceSource)],
        candidates: &'a [Candidate<'a>],
        arena: &'a Arena,
    ) -> Result<Self, SqlError> {
        let targets = arena
            .alloc_slice_with(literals.len(), |_| LiteralTarget::Unseen)
            .map_err(|_| super::query::arena_full_pub())?;
        let values = arena
            .alloc_slice_with(literals.len(), |_| None)
            .map_err(|_| super::query::arena_full_pub())?;
        Ok(Self {
            text,
            literals,
            candidates,
            targets: core::cell::Cell::from_mut(targets).as_slice_of_cells(),
            values: core::cell::Cell::from_mut(values).as_slice_of_cells(),
            arena,
        })
    }
}

impl<'a> LiteralTargets<'a> {
    /// The cast candidate whose operand is `literal`.
    pub(crate) fn cast_of(&self, literal: &Expr<'_>) -> Option<&Candidate<'a>> {
        self.candidates.iter().find(|candidate| {
            matches!(candidate.expression, Expr::Cast { operand, .. }
                if core::ptr::eq(*operand, literal))
        })
    }

    /// A binding for each literal analysis converted and kept the value of,
    /// in the spans of `text`: an explicit cast binds its whole cast.
    /// PostgreSQL's analysed definition holds these constants, so restoring
    /// the definition from them never runs the input function again.
    pub(crate) fn converted_bindings<'b>(&self, arena: &'b Arena) -> Result<&'b [Binding<'b>], SqlError> {
        let empty = Binding {
            kind: InputKind::ExplicitCast,
            start: 0,
            end: 0,
            type_oid: 0,
            type_mod: -1,
            collation: None,
            encoded: &[],
        };
        let output = arena
            .alloc_slice_with(self.literals.len(), |_| empty)
            .map_err(|_| super::query::arena_full_pub())?;
        let mut count = 0;
        for (index, (literal, span)) in self.literals.iter().enumerate() {
            let (LiteralTarget::Type(type_oid), Some(encoded)) =
                (self.targets[index].get(), self.values[index].get())
            else {
                continue;
            };
            let encoded = arena
                .alloc_slice_copy(encoded)
                .map_err(|_| super::query::arena_full_pub())?;
            output[count] = match self.cast_of(literal) {
                // `interval` input reads the cast's modifier, which the
                // conversion analysis made did not pass.
                Some(cast)
                    if cast.kind == InputKind::ExplicitCast
                        && (type_oid != super::types::oid::INTERVAL || cast.type_mod == -1) =>
                {
                    Binding {
                        kind: cast.kind,
                        start: cast.start,
                        end: cast.end,
                        type_oid,
                        type_mod: cast.type_mod,
                        collation: None,
                        encoded,
                    }
                }
                Some(_) => continue,
                None => Binding {
                    kind: InputKind::ImplicitLiteral,
                    start: span.start,
                    end: span.end,
                    type_oid,
                    type_mod: -1,
                    collation: None,
                    encoded,
                },
            };
            count += 1;
        }
        Ok(&output[..count])
    }

    /// The value analysis recorded for the literal `text` converted to
    /// `target`.
    pub(crate) fn recorded_value(&self, text: &str, target: i32) -> Option<&'a [u8]> {
        let index = self.literals.iter().position(|(literal, _)| {
            matches!(literal, Expr::Str(source)
                if source.len() == text.len() && core::ptr::eq(source.as_ptr(), text.as_ptr()))
        })?;
        (self.targets[index].get() == LiteralTarget::Type(target))
            .then(|| self.values[index].get())
            .flatten()
    }
}

/// How analysis converts a literal: see [`literal_recording`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiteralRecording {
    /// No recorder tracks the literal; its conversion is only checked.
    Unrecorded,
    /// Analysis already converted it to this target and kept the value.
    Converted,
    /// The conversion runs now and its value is recorded with
    /// [`record_literal_value`].
    Record,
}

thread_local! {
    static LITERAL_TARGETS: core::cell::Cell<*const ()> = const { core::cell::Cell::new(core::ptr::null()) };
}

/// Records, while `analyze` runs, the target of each literal in `targets`;
/// with none, no literal is recorded.
pub(crate) fn record_literal_targets<R>(
    targets: Option<&LiteralTargets<'_>>,
    analyze: impl FnOnce() -> R,
) -> R {
    struct Restore(*const ());
    impl Drop for Restore {
        fn drop(&mut self) {
            LITERAL_TARGETS.with(|active| active.set(self.0));
        }
    }
    let _restore = Restore(LITERAL_TARGETS.with(|active| {
        active.replace(targets.map_or(core::ptr::null(), |targets| {
            (targets as *const LiteralTargets<'_>).cast()
        }))
    }));
    analyze()
}

/// Runs `inspect` on the active recorder and the index of the literal
/// `text` in it, when one tracks that literal of the statement it analyses.
fn with_recorded_literal<R>(
    text: &str,
    inspect: impl FnOnce(&LiteralTargets<'_>, usize) -> R,
) -> Option<R> {
    let active = LITERAL_TARGETS.with(core::cell::Cell::get);
    if active.is_null() {
        return None;
    }
    // SAFETY: `record_literal_targets` keeps the recorder borrowed until it
    // restores the previous pointer.
    let targets = unsafe { &*active.cast::<LiteralTargets<'_>>() };
    // The literals are the parsed statement's own nodes, so a literal is the
    // one whose text is this very slice of it.
    let index = targets.literals.iter().position(|(literal, _)| {
        matches!(literal, Expr::Str(source)
            if source.len() == text.len() && core::ptr::eq(source.as_ptr(), text.as_ptr()))
    })?;
    Some(inspect(targets, index))
}

/// The [`LiteralTargets::converted_bindings`] of the active recorder, when
/// it records the statement whose source is `text`.
fn active_converted_bindings<'b>(
    text: &str,
    arena: &'b Arena,
) -> Result<&'b [Binding<'b>], SqlError> {
    let active = LITERAL_TARGETS.with(core::cell::Cell::get);
    if active.is_null() {
        return Ok(&[]);
    }
    // SAFETY: as in `with_recorded_literal`.
    let targets = unsafe { &*active.cast::<LiteralTargets<'_>>() };
    if !core::ptr::eq(targets.text, text) {
        return Ok(&[]);
    }
    targets.converted_bindings(arena)
}

/// Notes that analysis converts the literal `text` to the built-in `target`.
pub(crate) fn note_literal_target(text: &str, target: i32) {
    with_recorded_literal(text, |targets, index| {
        let cell = &targets.targets[index];
        cell.set(match cell.get() {
            LiteralTarget::Unseen => LiteralTarget::Type(target),
            LiteralTarget::Type(prior) if prior == target => LiteralTarget::Type(target),
            _ => LiteralTarget::Conflicting,
        });
    });
}

/// Whether analysis converting the literal `text` to the built-in `target`
/// runs its input function and records the value, or already did: as
/// PostgreSQL's parse analysis makes one constant of each literal, a literal
/// two analysis steps reach converts once.
pub(crate) fn literal_recording(text: &str, target: i32) -> LiteralRecording {
    with_recorded_literal(text, |targets, index| {
        match (targets.targets[index].get(), targets.values[index].get()) {
            (LiteralTarget::Type(prior), Some(_)) if prior == target => {
                LiteralRecording::Converted
            }
            _ => LiteralRecording::Record,
        }
    })
    .unwrap_or(LiteralRecording::Unrecorded)
}

/// Records `value`, analysis's conversion of the literal `text` to the
/// built-in `target`, for binding; `None` is an input analysis cannot run.
pub(crate) fn record_literal_value(
    text: &str,
    target: i32,
    value: Option<Datum<'_>>,
) -> Result<(), SqlError> {
    note_literal_target(text, target);
    let Some(value) = value.filter(|_| is_builtin_oid(target)) else {
        return Ok(());
    };
    with_recorded_literal(text, |targets, index| {
        if targets.targets[index].get() != LiteralTarget::Type(target)
            || targets.values[index].get().is_some()
        {
            return Ok(());
        }
        let encoded = encode_converted_value(value, target, targets.arena)?;
        targets.values[index].set(Some(encoded));
        Ok(())
    })
    .unwrap_or(Ok(()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum InputKind {
    ExplicitCast,
    ImplicitLiteral,
}

impl InputKind {
    const fn code(self) -> u32 {
        match self {
            Self::ExplicitCast => 0,
            Self::ImplicitLiteral => 1,
        }
    }
    const fn from_code(code: u32) -> Option<Self> {
        match code {
            0 => Some(Self::ExplicitCast),
            1 => Some(Self::ImplicitLiteral),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CandidateTarget<'a> {
    TypeName(&'a str),
    ContextualOid(i32),
}

#[derive(Clone, Copy)]
pub(crate) struct Candidate<'a> {
    pub start: usize,
    pub end: usize,
    pub target: CandidateTarget<'a>,
    pub kind: InputKind,
    pub type_mod: i32,
    pub expression: &'a Expr<'a>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Binding<'a> {
    pub kind: InputKind,
    pub start: usize,
    pub end: usize,
    pub type_oid: i32,
    pub type_mod: i32,
    pub collation: Option<Collation>,
    pub encoded: &'a [u8],
}

/// Whether PostgreSQL's parse analysis runs `ctype`'s input function on an
/// UNKNOWN literal it converts: a built-in type other than a pseudo-type.
pub(crate) fn builtin_input_type(ctype: super::types::ColType) -> bool {
    use super::types::ColType;
    is_builtin_oid(ctype.oid())
        && !matches!(
            ctype,
            ColType::Pseudo(_)
                | ColType::Record
                | ColType::Void
                | ColType::Internal
                | ColType::AnyArray
                | ColType::PgDdlCommand
        )
}

pub(crate) const fn is_builtin_oid(oid: i32) -> bool {
    oid > 0 && oid < FIRST_USER_OID
}

const FIRST_USER_OID: i32 = 16_384;

/// The type a prepared statement converts an explicitly cast literal to at
/// `PREPARE`: an array domain, as [`target_oid`], or a built-in type.
pub(crate) fn prepared_target_oid(
    storage: &crate::storage::Storage,
    txid: u32,
    type_name: &str,
) -> Option<i32> {
    target_oid(storage, txid, type_name).or_else(|| {
        super::types::ColType::from_sql_name(type_name)
            .filter(|ctype| builtin_input_type(*ctype))
            .map(super::types::ColType::oid)
    })
}

/// What a wait while checked inputs bind means for the caller. Binding a
/// domain's input can call the routines of its checks, and in a shared step
/// the first such call waits for the exclusive step before it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputWait {
    /// The caller runs its statement again from the start; inside a
    /// retained write frame, which cannot, an evaluation that waits is
    /// refused.
    Statement,
    /// A retained write frame resumes its statement or expression at this
    /// binding, which then runs again from its start. A wait before any
    /// routine call of the binding completed repeats nothing, so it parks;
    /// a later one is refused, as with [`Self::Statement`].
    Restart,
}

/// A failure converting `candidate`'s literal, at the literal: PostgreSQL
/// runs the input under the literal's error position callback, so a domain
/// element's check or its base type's modifier points there too.
pub(crate) fn input_failure(error: SqlError, candidate: &Candidate<'_>) -> SqlError {
    if error.sqlstate.internal_control().is_some() {
        return error;
    }
    match candidate.expression {
        Expr::Str(literal)
        | Expr::Cast {
            operand: Expr::Str(literal),
            ..
        } => super::error_position::at_subject(error, literal),
        _ => error,
    }
}

/// Array input invokes each domain element's input conversion during SQL
/// analysis. A scalar domain cast instead checks its constraints at runtime.
pub(crate) fn target_oid(
    storage: &crate::storage::Storage,
    txid: u32,
    type_name: &str,
) -> Option<i32> {
    let oid = super::catalog::user_type_oid(storage, txid, type_name)?;
    matches!(
        crate::storage::NamedTypeKind::from_oid(oid),
        Some((crate::storage::NamedTypeKind::Domain, _, true))
    )
    .then_some(oid)
}

pub(crate) fn candidate_target_oid(
    storage: &crate::storage::Storage,
    txid: u32,
    candidate: &Candidate<'_>,
) -> Option<i32> {
    match candidate.target {
        CandidateTarget::TypeName(name) => target_oid(storage, txid, name),
        CandidateTarget::ContextualOid(oid) => match crate::storage::NamedTypeKind::from_oid(oid) {
            Some((crate::storage::NamedTypeKind::Domain, creation, true))
                if storage
                    .domain_base_type_for_oid(super::types::oid::domain_oid(creation), txid)
                    .is_some() =>
            {
                Some(oid)
            }
            _ => None,
        },
    }
}

pub(crate) fn contextual_candidate<'a>(
    literals: &[(&'a Expr<'a>, super::parser::NamespaceSource)],
    expression: &Expr<'_>,
    type_oid: i32,
    type_mod: i32,
) -> Result<Option<Candidate<'a>>, SqlError> {
    let Expr::Str(value) = expression else {
        return Ok(None);
    };
    let (expression, source) = literals
        .iter()
        .find_map(|(literal, source)| {
            let Expr::Str(candidate) = literal else {
                return None;
            };
            (core::ptr::eq(value.as_ptr(), candidate.as_ptr()) && value.len() == candidate.len())
                .then_some((*literal, *source))
        })
        .ok_or_else(|| {
            sql_err!(
                sqlstate::DATA_EXCEPTION,
                "SQL type input has no source occurrence"
            )
        })?;
    Ok(Some(Candidate {
        start: source.start,
        end: source.end,
        target: CandidateTarget::ContextualOid(type_oid),
        kind: InputKind::ImplicitLiteral,
        type_mod,
        expression,
    }))
}

/// Read-only consumers restore a complete admitted image, never re-evaluate
/// a missing input or silently accept an image from another type lifetime.
pub(crate) fn validate_restored(
    parser: &super::parser::Parser<'_>,
    storage: &crate::storage::Storage,
    txid: u32,
) -> Result<(), SqlError> {
    validate_restored_with(parser, |name| Ok(target_oid(storage, txid, name)))
}

/// [`validate_restored`] for a prepared statement, whose map also binds
/// literals cast to built-in types.
pub(crate) fn validate_prepared(
    parser: &super::parser::Parser<'_>,
    storage: &crate::storage::Storage,
    txid: u32,
) -> Result<(), SqlError> {
    validate_restored_with(parser, |name| Ok(prepared_target_oid(storage, txid, name)))
}

pub(crate) fn validate_restored_with(
    parser: &super::parser::Parser<'_>,
    mut resolve: impl FnMut(&str) -> Result<Option<i32>, SqlError>,
) -> Result<(), SqlError> {
    validate_restored_candidates(parser, |candidate| match candidate.target {
        CandidateTarget::TypeName(name) => resolve(name),
        CandidateTarget::ContextualOid(oid) => Ok(Some(oid)),
    })
}

pub(crate) fn validate_restored_candidates(
    parser: &super::parser::Parser<'_>,
    mut resolve: impl FnMut(&Candidate<'_>) -> Result<Option<i32>, SqlError>,
) -> Result<(), SqlError> {
    if !parser.type_inputs_complete() {
        return Err(invalid());
    }
    for candidate in parser.type_input_candidates() {
        if resolve(candidate)?.is_some() {
            return Err(sql_err!(
                sqlstate::DATA_EXCEPTION,
                "SQL type input has no admitted value"
            ));
        }
    }
    for (candidate, binding) in parser.restored_type_inputs() {
        // A converted value keeps the built-in type its analysis gave it,
        // however its definition spells that type later.
        if is_converted_value(binding.encoded) && is_builtin_oid(binding.type_oid) {
            continue;
        }
        if resolve(candidate)? != Some(binding.type_oid) {
            return Err(sql_err!(
                sqlstate::DATA_EXCEPTION,
                "bound SQL type input target identity changed"
            ));
        }
    }
    Ok(())
}

const MAGIC: &[u8; 4] = b"TIP3";
/// A prepared statement's in-memory map, which also holds built-in values
/// converted at `PREPARE`. It is never stored durably.
const SESSION_MAGIC: &[u8; 4] = b"TIPS";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    Durable,
    Session,
}
const HEADER: usize = 8;
const RECORD: usize = 44;

fn full() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "bound SQL type inputs exceed their fixed owner capacity"
    )
}
fn invalid() -> SqlError {
    sql_err!(
        sqlstate::DATA_EXCEPTION,
        "invalid bound SQL type input image"
    )
}

/// Whether `encoded` is a null or array value, which the checked input
/// path validates before decoding; a prepared statement's session map also
/// holds scalar values of built-in types.
pub(crate) fn checked_input_value(encoded: &[u8]) -> bool {
    matches!(encoded.get(2), Some(0 | 200))
}

/// Marks a built-in type's value that analysis converted from a literal,
/// held in the row encoding that storage validates rather than as a
/// projected value. Stored definitions keep such values, so reading them
/// never runs the input function again.
const CONVERTED_TAG: u8 = 255;

/// Whether `encoded` is a value analysis converted, see [`converted_value`].
pub(crate) fn is_converted_value(encoded: &[u8]) -> bool {
    encoded.get(..3) == Some(&[1, 0, CONVERTED_TAG])
}

/// Encodes `value`, analysis's conversion of a literal to a built-in type,
/// in `arena`'s persistent tail: analysis rewinds its scratch, and the value
/// lives until the statement resets its arena.
pub(crate) fn encode_converted_value<'a>(
    value: Datum<'_>,
    type_oid: i32,
    arena: &'a Arena,
) -> Result<&'a [u8], SqlError> {
    let length = crate::storage::rowenc::encoded_len(&[value])
        .checked_add(3)
        .ok_or_else(full)?;
    let encoded = arena
        .retention_owner()
        .alloc_persistent_slice_with(length, |_| 0u8)
        .map_err(|_| super::query::arena_full_pub())?;
    encoded[..3].copy_from_slice(&[1, 0, CONVERTED_TAG]);
    crate::storage::rowenc::encode(&[value], &mut encoded[3..]);
    // The type's row decoding must read back what its value encoded.
    converted_value(encoded, type_oid)?;
    Ok(encoded)
}

/// Decodes a converted value of the built-in `type_oid`, checking every
/// byte: stored definitions hold these values.
pub(crate) fn converted_value(encoded: &[u8], type_oid: i32) -> Result<Datum<'_>, SqlError> {
    let ctype = super::types::ColType::from_oid(type_oid)
        .filter(|_| is_builtin_oid(type_oid))
        .ok_or_else(invalid)?;
    if !is_converted_value(encoded) {
        return Err(invalid());
    }
    let row = &encoded[3..];
    if row.get(..3) != Some(&[1, 0, 0]) {
        return Err(invalid());
    }
    let length =
        crate::storage::rowenc::encoded_value_len(&row[3..], ctype).map_err(|_| invalid())?;
    if length.checked_add(3) != Some(row.len()) {
        return Err(invalid());
    }
    let mut value = [Datum::Null];
    crate::storage::rowenc::decode(row, &[ctype], &mut value).map_err(|_| invalid())?;
    Ok(value[0])
}

// The current input boundary binds serialized arrays. Validate the existing
// projected payload before its trusted decoder can inspect any byte offsets.
fn validate_value(encoded: &[u8]) -> Result<(), SqlError> {
    if encoded.len() < 3 || encoded[..2] != [1, 0] {
        return Err(invalid());
    }
    match encoded[2] {
        0 if encoded.len() == 3 => Ok(()),
        200 if encoded.len() >= 7 + crate::storage::CACHED_ARRAY_ELEMENT_BYTES => {
            let descriptor = crate::storage::CachedArrayElement::from_bytes(
                encoded[3..3 + crate::storage::CACHED_ARRAY_ELEMENT_BYTES]
                    .try_into()
                    .expect("checked array descriptor"),
            )
            .ok_or_else(invalid)?;
            let length = u32::from_le_bytes(
                encoded[3 + crate::storage::CACHED_ARRAY_ELEMENT_BYTES
                    ..7 + crate::storage::CACHED_ARRAY_ELEMENT_BYTES]
                    .try_into()
                    .expect("checked array header"),
            ) as usize;
            let raw = encoded
                .get(7 + crate::storage::CACHED_ARRAY_ELEMENT_BYTES..)
                .filter(|raw| raw.len() == length)
                .ok_or_else(invalid)?;
            super::array::shape(raw).ok_or_else(invalid)?;
            let ctype = descriptor.element().to_coltype();
            for payload in super::array::element_payloads(raw) {
                if payload.len() < 3 || payload[..2] != [1, 0] || payload[2] & !1 != 0 {
                    return Err(invalid());
                }
                let length = if payload[2] == 1 {
                    0
                } else {
                    crate::storage::rowenc::encoded_value_len(&payload[3..], ctype)
                        .map_err(|_| invalid())?
                };
                if length.checked_add(3) != Some(payload.len()) {
                    return Err(invalid());
                }
                crate::storage::rowenc::decode(payload, &[ctype], &mut [Datum::Null])
                    .map_err(|_| invalid())?;
            }
            Ok(())
        }
        _ => Err(invalid()),
    }
}

fn validate_binding(binding: Binding<'_>, owner: Owner) -> Result<(), SqlError> {
    if binding.start >= binding.end || binding.type_oid <= 0 {
        return Err(invalid());
    }
    if is_converted_value(binding.encoded) {
        return converted_value(binding.encoded, binding.type_oid).map(|_| ());
    }
    if owner == Owner::Session && is_builtin_oid(binding.type_oid) {
        // The session encoded this one projected value itself.
        return if binding.encoded.len() >= 3 && binding.encoded[..2] == [1, 0] {
            Ok(())
        } else {
            Err(invalid())
        };
    }
    validate_value(binding.encoded)?;
    if binding.encoded[2] == 200 {
        let descriptor = crate::storage::CachedArrayElement::from_bytes(
            binding.encoded[3..3 + crate::storage::CACHED_ARRAY_ELEMENT_BYTES]
                .try_into()
                .expect("validated array descriptor"),
        )
        .ok_or_else(invalid)?;
        if descriptor.element().array_oid() != binding.type_oid {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(crate) fn encoded_len(bindings: &[Binding<'_>]) -> Result<usize, SqlError> {
    encoded_len_for(bindings, Owner::Durable)
}

/// [`encoded_len`] of a prepared statement's session map.
pub(crate) fn session_encoded_len(bindings: &[Binding<'_>]) -> Result<usize, SqlError> {
    encoded_len_for(bindings, Owner::Session)
}

fn encoded_len_for(bindings: &[Binding<'_>], owner: Owner) -> Result<usize, SqlError> {
    let _ = u32::try_from(bindings.len()).map_err(|_| full())?;
    let mut length = HEADER;
    let mut previous = None;
    for binding in bindings {
        let key = (binding.start, binding.end, binding.kind);
        if binding.start >= binding.end
            || binding.type_oid <= 0
            || binding.encoded.len() < 3
            || binding.encoded[..2] != [1, 0]
            || previous.is_some_and(|prior| prior >= key)
        {
            return Err(invalid());
        }
        validate_binding(*binding, owner)?;
        previous = Some(key);
        length = length
            .checked_add(RECORD)
            .and_then(|n| n.checked_add(binding.encoded.len()))
            .ok_or_else(full)?;
    }
    Ok(length)
}

#[cfg(test)]
fn capture_value<'a>(
    candidate: Candidate<'_>,
    type_oid: i32,
    collation: Option<Collation>,
    value: Datum<'_>,
    arena: &'a Arena,
) -> Result<Binding<'a>, SqlError> {
    let length = super::exec::projected_row_len(&[value])?;
    let encoded = arena
        .alloc_slice_with(length, |_| 0u8)
        .map_err(|_| super::query::arena_full_pub())?;
    super::exec::encode_projected_into(&[value], encoded)?;
    Ok(Binding {
        kind: candidate.kind,
        start: candidate.start,
        end: candidate.end,
        type_oid,
        type_mod: candidate.type_mod,
        collation,
        encoded,
    })
}

/// Appends atomically; the source owner's configured buffer bounds all values.
pub(crate) fn encode(bindings: &[Binding<'_>], output: &mut FixedBuf) -> Result<(), SqlError> {
    let length = encoded_len(bindings)?;
    if length > output.capacity() - output.len() {
        return Err(full());
    }
    encode_into(bindings, output.writable())?;
    output.advance(length);
    Ok(())
}

pub(crate) fn encode_into(bindings: &[Binding<'_>], output: &mut [u8]) -> Result<usize, SqlError> {
    encode_for(bindings, output, Owner::Durable)
}

/// Encodes a prepared statement's session map, see [`session_encoded_len`].
pub(crate) fn encode_session_into(
    bindings: &[Binding<'_>],
    output: &mut [u8],
) -> Result<usize, SqlError> {
    encode_for(bindings, output, Owner::Session)
}

fn encode_for(
    bindings: &[Binding<'_>],
    output: &mut [u8],
    owner: Owner,
) -> Result<usize, SqlError> {
    let length = encoded_len_for(bindings, owner)?;
    let bytes = output.get_mut(..length).ok_or_else(full)?;
    bytes[..4].copy_from_slice(match owner {
        Owner::Durable => MAGIC,
        Owner::Session => SESSION_MAGIC,
    });
    bytes[4..8].copy_from_slice(&(bindings.len() as u32).to_le_bytes());
    let mut at = HEADER;
    for binding in bindings {
        bytes[at..at + 8].copy_from_slice(&(binding.start as u64).to_le_bytes());
        bytes[at + 8..at + 16].copy_from_slice(&(binding.end as u64).to_le_bytes());
        bytes[at + 16..at + 20].copy_from_slice(&binding.type_oid.to_le_bytes());
        bytes[at + 20..at + 24].copy_from_slice(&binding.type_mod.to_le_bytes());
        bytes[at + 24..at + 28].copy_from_slice(&binding.kind.code().to_le_bytes());
        bytes[at + 28..at + 32]
            .copy_from_slice(&u32::from(binding.collation.is_some()).to_le_bytes());
        bytes[at + 32..at + 36]
            .copy_from_slice(&binding.collation.map_or(0, Collation::code).to_le_bytes());
        bytes[at + 36..at + 44].copy_from_slice(&(binding.encoded.len() as u64).to_le_bytes());
        at += RECORD;
        bytes[at..at + binding.encoded.len()].copy_from_slice(binding.encoded);
        at += binding.encoded.len();
    }
    Ok(length)
}

fn read_record<'a>(bytes: &'a [u8], at: &mut usize) -> Result<Binding<'a>, SqlError> {
    let record_end = at.checked_add(RECORD).ok_or_else(invalid)?;
    let record = bytes.get(*at..record_end).ok_or_else(invalid)?;
    let number = |offset| {
        u64::from_le_bytes(
            record[offset..offset + 8]
                .try_into()
                .expect("checked record"),
        )
    };
    let start = usize::try_from(number(0)).map_err(|_| invalid())?;
    let end = usize::try_from(number(8)).map_err(|_| invalid())?;
    let type_oid = i32::from_le_bytes(record[16..20].try_into().expect("checked record"));
    let type_mod = i32::from_le_bytes(record[20..24].try_into().expect("checked record"));
    let kind = InputKind::from_code(u32::from_le_bytes(
        record[24..28].try_into().expect("checked record"),
    ))
    .ok_or_else(invalid)?;
    let present = u32::from_le_bytes(record[28..32].try_into().expect("checked record"));
    let code = u32::from_le_bytes(record[32..36].try_into().expect("checked record"));
    let collation = match present {
        0 if code == 0 => None,
        1 => Some(Collation::from_code(code).ok_or_else(invalid)?),
        _ => return Err(invalid()),
    };
    let length = usize::try_from(number(36)).map_err(|_| invalid())?;
    let end_at = record_end.checked_add(length).ok_or_else(invalid)?;
    let encoded = bytes.get(record_end..end_at).ok_or_else(invalid)?;
    *at = end_at;
    Ok(Binding {
        kind,
        start,
        end,
        type_oid,
        type_mod,
        collation,
        encoded,
    })
}

fn validate_image(bytes: &[u8]) -> Result<usize, SqlError> {
    validate_image_for(bytes, Owner::Durable)
}

fn validate_image_for(bytes: &[u8], owner: Owner) -> Result<usize, SqlError> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let magic = match owner {
        Owner::Durable => MAGIC,
        Owner::Session => SESSION_MAGIC,
    };
    if bytes.len() < HEADER || &bytes[..4] != magic {
        return Err(invalid());
    }
    let count = u32::from_le_bytes(bytes[4..8].try_into().expect("checked header")) as usize;
    if count > (bytes.len() - HEADER) / RECORD {
        return Err(invalid());
    }
    let mut previous = None;
    let mut at = HEADER;
    for _ in 0..count {
        let binding = read_record(bytes, &mut at)?;
        validate_binding(binding, owner)?;
        let key = (binding.start, binding.end, binding.kind);
        if previous.is_some_and(|prior| prior >= key) {
            return Err(invalid());
        }
        previous = Some(key);
    }
    if at != bytes.len() {
        return Err(invalid());
    }
    Ok(count)
}

/// A statement's bound input map and what it holds. Admission binds only
/// array domain inputs; a prepared statement whose parse analysis ran also
/// holds the built-in literals it converted, as PostgreSQL's analysis does.
#[derive(Clone, Copy)]
pub(crate) enum BoundInputs<'a> {
    Admitted(&'a [u8]),
    Prepared(&'a [u8]),
}

impl<'a> BoundInputs<'a> {
    pub(crate) fn image(self) -> InputImage {
        match self {
            Self::Admitted(_) => InputImage::Admitted,
            Self::Prepared(_) => InputImage::Prepared,
        }
    }

    pub(crate) fn decode(self, arena: &'a Arena) -> Result<&'a [Binding<'a>], SqlError> {
        match self {
            Self::Admitted(bytes) | Self::Prepared(bytes) => self.image().decode(bytes, arena),
        }
    }

    /// Copies the map into the statement arena, ending its owner's borrow.
    pub(crate) fn copy_into<'b>(self, arena: &'b Arena) -> Result<BoundInputs<'b>, SqlError> {
        let (Self::Admitted(bytes) | Self::Prepared(bytes)) = self;
        let bytes = arena
            .alloc_slice_copy(bytes)
            .map_err(|_| super::query::arena_full_pub())?;
        Ok(match self {
            Self::Admitted(_) => BoundInputs::Admitted(bytes),
            Self::Prepared(_) => BoundInputs::Prepared(bytes),
        })
    }

    /// Checks that a parser restored from this map bound every input it must.
    pub(crate) fn validate(
        self,
        parser: &super::parser::Parser<'_>,
        storage: &crate::storage::Storage,
        txid: u32,
    ) -> Result<(), SqlError> {
        self.image().validate(parser, storage, txid)
    }
}

/// What an input map holds, which decides its encoding and the inputs a
/// parser restored from it must have bound: see [`BoundInputs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputImage {
    Admitted,
    Prepared,
}

impl InputImage {
    fn owner(self) -> Owner {
        match self {
            Self::Admitted => Owner::Durable,
            Self::Prepared => Owner::Session,
        }
    }

    pub(crate) fn encoded_len(self, bindings: &[Binding<'_>]) -> Result<usize, SqlError> {
        encoded_len_for(bindings, self.owner())
    }

    pub(crate) fn encode_into(
        self,
        bindings: &[Binding<'_>],
        output: &mut [u8],
    ) -> Result<usize, SqlError> {
        encode_for(bindings, output, self.owner())
    }

    pub(crate) fn decode<'a>(
        self,
        bytes: &'a [u8],
        arena: &'a Arena,
    ) -> Result<&'a [Binding<'a>], SqlError> {
        decode_for(bytes, arena, self.owner())
    }

    pub(crate) fn validate(
        self,
        parser: &super::parser::Parser<'_>,
        storage: &crate::storage::Storage,
        txid: u32,
    ) -> Result<(), SqlError> {
        match self {
            Self::Admitted => validate_restored(parser, storage, txid),
            Self::Prepared => validate_prepared(parser, storage, txid),
        }
    }
}

/// Validate the complete image before invoking any consumer. Catalog recovery
/// can inspect source/type identities without reserving temporary descriptors.
pub(crate) fn visit<'a>(
    bytes: &'a [u8],
    mut each: impl FnMut(Binding<'a>) -> Result<(), SqlError>,
) -> Result<(), SqlError> {
    let count = validate_image(bytes)?;
    let mut at = HEADER;
    for _ in 0..count {
        each(read_record(bytes, &mut at)?)?;
    }
    Ok(())
}

/// Payload bytes borrow the owner; only actual binding descriptors use arena.
pub(crate) fn decode<'a>(bytes: &'a [u8], arena: &'a Arena) -> Result<&'a [Binding<'a>], SqlError> {
    decode_for(bytes, arena, Owner::Durable)
}

fn decode_for<'a>(
    bytes: &'a [u8],
    arena: &'a Arena,
    owner: Owner,
) -> Result<&'a [Binding<'a>], SqlError> {
    let count = validate_image_for(bytes, owner)?;
    if count == 0 {
        return Ok(&[]);
    }
    let bindings = arena
        .alloc_slice_with(count, |_| Binding {
            kind: InputKind::ExplicitCast,
            start: 0,
            end: 0,
            type_oid: 0,
            type_mod: -1,
            collation: None,
            encoded: &[],
        })
        .map_err(|_| super::query::arena_full_pub())?;
    let mut at = HEADER;
    for binding in bindings.iter_mut() {
        *binding = read_record(bytes, &mut at)?;
    }
    Ok(bindings)
}

/// Project only bindings whose original syntax belongs to this exact source
/// slice. Equal SQL text in a different allocation is a different source.
pub(crate) fn bindings_for_source<'a>(
    root_text: &str,
    bindings: &[Binding<'a>],
    source_slice: &str,
    arena: &'a Arena,
) -> Result<&'a [Binding<'a>], SqlError> {
    let start = (source_slice.as_ptr() as usize)
        .checked_sub(root_text.as_ptr() as usize)
        .ok_or_else(invalid)?;
    let end = start
        .checked_add(source_slice.len())
        .filter(|end| *end <= root_text.len())
        .ok_or_else(invalid)?;
    if !root_text.is_char_boundary(start) || !root_text.is_char_boundary(end) {
        return Err(invalid());
    }
    for binding in bindings {
        if binding.end > root_text.len()
            || !root_text.is_char_boundary(binding.start)
            || !root_text.is_char_boundary(binding.end)
        {
            return Err(invalid());
        }
        if binding.start < end
            && binding.end > start
            && !(binding.start >= start && binding.end <= end)
        {
            return Err(invalid());
        }
    }
    let count = bindings
        .iter()
        .filter(|binding| binding.start >= start && binding.end <= end)
        .count();
    let mut selected = bindings
        .iter()
        .filter(|binding| binding.start >= start && binding.end <= end);
    arena
        .alloc_slice_with(count, |_| {
            let binding = *selected.next().expect("counted source bindings");
            Binding {
                start: binding.start - start,
                end: binding.end - start,
                ..binding
            }
        })
        .map(|bindings| &*bindings)
        .map_err(|_| super::query::arena_full_pub())
}

/// A syntax-only rename can move occurrences but cannot execute their input
/// functions again. Match raw grammar occurrences before publishing new text.
pub(crate) fn rebase<'a>(
    old_source: &str,
    new_source: &str,
    kind: super::parser::StoredSqlKind,
    bindings: &[Binding<'a>],
    mut resolve: impl FnMut(&str) -> Result<Option<i32>, SqlError>,
    arena: &'a Arena,
) -> Result<&'a [Binding<'a>], SqlError> {
    if bindings.is_empty() {
        return Ok(&[]);
    }
    encoded_len(bindings)?;
    let old_source = arena
        .alloc_str(old_source)
        .map_err(|_| super::query::arena_full_pub())?;
    let new_source = arena
        .alloc_str(new_source)
        .map_err(|_| super::query::arena_full_pub())?;
    let old = super::parser::type_input_sources(old_source, kind, arena)?;
    let new = super::parser::type_input_sources(new_source, kind, arena)?;
    if old.literals.len() != new.literals.len() {
        return Err(invalid());
    }
    let output = arena
        .alloc_slice_copy(bindings)
        .map_err(|_| super::query::arena_full_pub())?;
    for binding in output.iter_mut() {
        match binding.kind {
            InputKind::ExplicitCast => {
                let prior = old
                    .casts
                    .iter()
                    .find(|candidate| {
                        (candidate.start, candidate.end) == (binding.start, binding.end)
                    })
                    .ok_or_else(invalid)?;
                let Expr::Cast { operand, .. } = prior.expression else {
                    return Err(invalid());
                };
                let literal = old
                    .literals
                    .iter()
                    .position(|(literal, _)| core::ptr::eq(*literal, *operand))
                    .ok_or_else(invalid)?;
                let next_literal = new.literals[literal].0;
                let next = new.casts.iter().find(|candidate|
                    matches!(candidate.expression, Expr::Cast { operand, .. } if core::ptr::eq(*operand, next_literal)))
                    .ok_or_else(invalid)?;
                let (
                    Expr::Cast {
                        operand: Expr::Str(old_value),
                        ..
                    },
                    Expr::Cast {
                        operand: Expr::Str(new_value),
                        ..
                    },
                ) = (prior.expression, next.expression)
                else {
                    return Err(invalid());
                };
                let target = if prior.target == next.target
                    || (is_converted_value(binding.encoded) && is_builtin_oid(binding.type_oid))
                {
                    // An unchanged written name belongs to the captured type,
                    // even after that name has been renamed or reused; a
                    // converted value keeps the built-in type analysis gave it.
                    Some(binding.type_oid)
                } else {
                    match next.target {
                        CandidateTarget::TypeName(name) => resolve(name)?,
                        CandidateTarget::ContextualOid(oid) => Some(oid),
                    }
                };
                if old_value != new_value
                    || prior.type_mod != binding.type_mod
                    || next.type_mod != binding.type_mod
                    || target != Some(binding.type_oid)
                {
                    return Err(invalid());
                }
                binding.start = next.start;
                binding.end = next.end;
            }
            InputKind::ImplicitLiteral => {
                let index = old
                    .literals
                    .iter()
                    .position(|(_, span)| (span.start, span.end) == (binding.start, binding.end))
                    .ok_or_else(invalid)?;
                let (old_value, _) = old.literals[index];
                let (new_value, span) = new.literals[index];
                let (Expr::Str(old_value), Expr::Str(new_value)) = (old_value, new_value) else {
                    return Err(invalid());
                };
                if old_value != new_value {
                    return Err(invalid());
                }
                binding.start = span.start;
                binding.end = span.end;
            }
        }
    }
    encoded_len(output)?;
    Ok(output)
}

pub(crate) fn value<'a>(encoded: &'a [u8], arena: &'a Arena) -> Result<Datum<'a>, SqlError> {
    validate_value(encoded)?;
    let mut output = [Datum::Null];
    super::exec::decode_projected_row_into(encoded, arena, &mut output)?;
    Ok(output[0])
}

#[cfg(all(test, not(feature = "sql-fixture-suite")))]
mod tests {
    use super::*;
    use crate::mem::budget::Budget;
    use crate::sql::{
        ast::{SelectItem, Stmt},
        parser::Parser,
        types::{ArrElem, ColType},
    };

    #[test]
    fn source_rebase_keeps_captured_types_when_uncached_casts_are_inserted() {
        let mut budget = Budget::new(64 << 10);
        let arena = Arena::new(&mut budget, "rebase captured type input", 64 << 10).unwrap();
        crate::mem::guard::forbid_alloc(|| {
            let old = "SELECT 'a', '{7}'::integer[]";
            let kind = super::super::parser::StoredSqlKind::Statements;
            let syntax = super::super::parser::type_input_sources(old, kind, &arena).unwrap();
            let raw = super::super::array::build(&[Datum::Int4(7)], &arena).unwrap();
            let binding = capture_value(
                syntax.casts[0],
                ColType::Array(ArrElem::Int4).oid(),
                None,
                Datum::Array {
                    element: ArrElem::Int4,
                    raw,
                },
                &arena,
            )
            .unwrap();
            let new = "SELECT 'a'::text, '{7}'::integer[]";
            let rebased = rebase(
                old,
                new,
                kind,
                &[binding],
                |_| panic!("unchanged target uses captured lifetime"),
                &arena,
            )
            .unwrap();
            let syntax = super::super::parser::type_input_sources(new, kind, &arena).unwrap();
            assert_eq!(rebased[0].start, syntax.casts[1].start);
            assert_eq!(rebased[0].end, syntax.casts[1].end);
            assert_eq!(rebased[0].type_oid, binding.type_oid);
            assert_eq!(rebased[0].encoded, binding.encoded);
            let changed = "SELECT 'a'::text, '{8}'::integer[]";
            assert_eq!(
                rebase(old, changed, kind, &[binding], |_| Ok(None), &arena)
                    .unwrap_err()
                    .sqlstate,
                sqlstate::DATA_EXCEPTION
            );
        });
    }

    #[test]
    fn input_images_restore_distinct_occurrences_and_nominal_metadata_without_allocating() {
        let mut budget = Budget::new(65536);
        let source = Arena::new(&mut budget, "source", 8192).unwrap();
        let values = Arena::new(&mut budget, "values", 8192).unwrap();
        let restored = Arena::new(&mut budget, "restored", 8192).unwrap();
        let mut owner = FixedBuf::new(&mut budget, "prepared_bytes", 4096).unwrap();
        let sql = "SELECT '{11}'::integer[], CAST(E'{11}' AS integer[])";
        crate::mem::guard::forbid_alloc(|| {
            let mut parser = Parser::new(sql, &source).unwrap();
            parser.capture_type_inputs();
            parser.next_stmt().unwrap().unwrap();
            let candidates = parser.type_input_candidates();
            assert_eq!(candidates.len(), 2);
            assert!(candidates[0].start < candidates[1].start);
            let bindings = [
                capture_value(
                    candidates[0],
                    ColType::Array(ArrElem::Int4).oid(),
                    None,
                    Datum::Array {
                        element: ArrElem::Int4,
                        raw: super::super::array::build(&[Datum::Int4(11)], &values).unwrap(),
                    },
                    &values,
                )
                .unwrap(),
                capture_value(
                    candidates[1],
                    ColType::Array(ArrElem::Int4).oid(),
                    Some(Collation::None),
                    Datum::Array {
                        element: ArrElem::Int4,
                        raw: super::super::array::build(&[Datum::Int4(22)], &values).unwrap(),
                    },
                    &values,
                )
                .unwrap(),
            ];
            encode(&bindings, &mut owner).unwrap();
            let bound = decode(owner.readable(), &restored).unwrap();
            assert_eq!(bound.len(), 2);
            let mut parser = Parser::new(sql, &restored).unwrap();
            parser.set_type_inputs(bound);
            let Some(Stmt::Select(select)) = parser.next_stmt().unwrap() else {
                panic!("SELECT")
            };
            assert!(parser.type_input_candidates().is_empty());
            for (index, item) in select.items.iter().enumerate() {
                let SelectItem::Expr { expression, .. } = item else {
                    panic!("expression")
                };
                let Expr::BoundLiteral {
                    value: crate::sql::ast::BoundLiteralValue::CheckedArrayInput(encoded),
                    type_oid,
                    type_mod,
                    collation,
                    source,
                } = expression
                else {
                    panic!("bound input")
                };
                assert_eq!(*type_oid, ColType::Array(ArrElem::Int4).oid());
                assert_eq!(*type_mod, -1);
                assert_eq!(*collation, bindings[index].collation);
                assert!(matches!(source, Expr::Cast { .. }));
                let Datum::Array { element, raw } = value(encoded, &restored).unwrap() else {
                    panic!("array")
                };
                let Some(Datum::Int4(actual)) = super::super::array::get(raw, element, 0) else {
                    panic!("int4")
                };
                assert_eq!(actual, if index == 0 { 11 } else { 22 });
            }
        });
    }

    #[test]
    fn implicit_literal_restore_keeps_explicit_casts_and_copied_origins_distinct() {
        let mut budget = Budget::new(32768);
        let arena = Arena::new(&mut budget, "input", 8192).unwrap();
        let restored = Arena::new(&mut budget, "restored", 8192).unwrap();
        let sql = "SELECT '{11}', '{11}'::integer[]";
        crate::mem::guard::forbid_alloc(|| {
            let mut parser = Parser::new(sql, &arena).unwrap();
            parser.capture_type_inputs();
            parser.next_stmt().unwrap().unwrap();
            let literals = parser.string_literals();
            let copied =
                super::super::ast::duplicate_expression(literals[0].0, &arena, &[]).unwrap();
            let candidate =
                contextual_candidate(literals, copied, ColType::Array(ArrElem::Int4).oid(), -1)
                    .unwrap()
                    .unwrap();
            assert_eq!(candidate.kind, InputKind::ImplicitLiteral);
            let datum = Datum::Array {
                element: ArrElem::Int4,
                raw: super::super::array::build(&[Datum::Int4(11)], &arena).unwrap(),
            };
            let bindings = [
                capture_value(
                    candidate,
                    ColType::Array(ArrElem::Int4).oid(),
                    None,
                    datum,
                    &arena,
                )
                .unwrap(),
                capture_value(
                    parser.type_input_candidates()[0],
                    ColType::Array(ArrElem::Int4).oid(),
                    None,
                    datum,
                    &arena,
                )
                .unwrap(),
            ];
            let mut parser = Parser::new(sql, &restored).unwrap();
            parser.set_type_inputs(&bindings);
            let Some(Stmt::Select(select)) = parser.next_stmt().unwrap() else {
                panic!("SELECT")
            };
            assert!(parser.type_inputs_complete());
            assert!(parser.type_input_candidates().is_empty());
            let SelectItem::Expr {
                expression: first, ..
            } = select.items[0]
            else {
                panic!("literal")
            };
            let SelectItem::Expr {
                expression: second, ..
            } = select.items[1]
            else {
                panic!("cast")
            };
            assert!(matches!(
                first,
                Expr::BoundLiteral {
                    source: Expr::Str(_),
                    ..
                }
            ));
            assert!(matches!(
                second,
                Expr::BoundLiteral {
                    source: Expr::Cast { .. },
                    ..
                }
            ));
        });
    }

    #[test]
    fn source_projection_requires_the_exact_owner_and_rebases_occurrences() {
        let mut budget = Budget::new(16384);
        let arena = Arena::new(&mut budget, "input", 4096).unwrap();
        let root = "FIRST; SECOND";
        let source = &root[7..];
        let unrelated = arena.alloc_str(source).unwrap();
        let raw = super::super::array::build(&[Datum::Int4(1)], &arena).unwrap();
        let datum = Datum::Array {
            element: ArrElem::Int4,
            raw,
        };
        let length = super::super::exec::projected_row_len(&[datum]).unwrap();
        let encoded = arena.alloc_slice_with(length, |_| 0u8).unwrap();
        super::super::exec::encode_projected_into(&[datum], encoded).unwrap();
        let first = Binding {
            kind: InputKind::ExplicitCast,
            start: 0,
            end: 5,
            type_oid: ColType::Array(ArrElem::Int4).oid(),
            type_mod: -1,
            collation: None,
            encoded,
        };
        let second = Binding {
            start: 7,
            end: 13,
            ..first
        };
        crate::mem::guard::forbid_alloc(|| {
            let projected = bindings_for_source(root, &[first, second], source, &arena).unwrap();
            assert_eq!(projected.len(), 1);
            assert_eq!((projected[0].start, projected[0].end), (0, 6));
            assert_eq!(projected[0].encoded, encoded);
            let Err(error) = bindings_for_source(root, &[first, second], unrelated, &arena) else {
                panic!("different source owner accepted")
            };
            assert_eq!(error.sqlstate, sqlstate::DATA_EXCEPTION);
        });
    }

    #[test]
    fn active_source_projection_detaches_payload_and_restores_nested_authority() {
        let mut budget = Budget::new(16384);
        let mut source = Arena::new(&mut budget, "source", 4096).unwrap();
        let destination = Arena::new(&mut budget, "destination", 4096).unwrap();
        let root = Source::RootCommand { statement: 2 };
        let nested = Source::SqlRoutineCallSite {
            routine_oid: 62001,
            definition_version: 3,
            callsite: 1,
        };
        let text = "SELECT input";
        let raw = super::super::array::build(&[Datum::Int4(7)], &source).unwrap();
        let datum = Datum::Array {
            element: ArrElem::Int4,
            raw,
        };
        let length = super::super::exec::projected_row_len(&[datum]).unwrap();
        let encoded = source.alloc_slice_with(length, |_| 0u8).unwrap();
        super::super::exec::encode_projected_into(&[datum], encoded).unwrap();
        let bindings = [Binding {
            kind: InputKind::ExplicitCast,
            start: 7,
            end: 12,
            type_oid: ColType::Array(ArrElem::Int4).oid(),
            type_mod: -1,
            collation: None,
            encoded,
        }];
        let detached = crate::mem::guard::forbid_alloc(|| {
            with_source(root, text, &bindings, || {
                assert_eq!(active_source(), Some(root));
                with_source(nested, "nested", &[], || {
                    assert_eq!(active_source(), Some(nested))
                });
                assert_eq!(active_source(), Some(root));
                let foreign = destination.alloc_str(text).unwrap();
                assert!(
                    bindings_for_active_source(foreign, &destination)
                        .unwrap()
                        .is_none()
                );
                bindings_for_active_source(&text[7..], &destination)
                    .unwrap()
                    .unwrap()
            })
        });
        assert_eq!(active_source(), None);
        source.reset();
        crate::mem::guard::forbid_alloc(|| {
            let Datum::Array { element, raw } = value(detached[0].encoded, &destination).unwrap()
            else {
                panic!("array")
            };
            assert!(matches!(
                super::super::array::get(raw, element, 0),
                Some(Datum::Int4(7))
            ));
            assert!(
                bindings_for_active_source(text, &destination)
                    .unwrap()
                    .is_none()
            );
        });
    }

    #[test]
    fn encoded_input_capacity_refusal_preserves_existing_owner_bytes() {
        let mut budget = Budget::new(16384);
        let arena = Arena::new(&mut budget, "input", 4096).unwrap();
        let mut owner = FixedBuf::new(&mut budget, "prepared_bytes", 32).unwrap();
        assert!(owner.append(b"prior"));
        let raw = super::super::array::build(&[Datum::Int4(1)], &arena).unwrap();
        let datum = Datum::Array {
            element: ArrElem::Int4,
            raw,
        };
        let length = super::super::exec::projected_row_len(&[datum]).unwrap();
        let encoded = arena.alloc_slice_with(length, |_| 0u8).unwrap();
        super::super::exec::encode_projected_into(&[datum], encoded).unwrap();
        let binding = Binding {
            kind: InputKind::ExplicitCast,
            start: 1,
            end: 8,
            type_oid: ColType::Array(ArrElem::Int4).oid(),
            type_mod: -1,
            collation: None,
            encoded,
        };
        crate::mem::guard::forbid_alloc(|| {
            assert_eq!(
                encode(&[binding], &mut owner).unwrap_err().sqlstate,
                sqlstate::PROGRAM_LIMIT_EXCEEDED
            );
            assert_eq!(owner.readable(), b"prior");
        });
    }

    #[test]
    fn input_images_reject_duplicate_occurrence_keys_and_truncated_records() {
        let mut budget = Budget::new(16384);
        let arena = Arena::new(&mut budget, "input", 4096).unwrap();
        let mut owner = FixedBuf::new(&mut budget, "prepared_bytes", 256).unwrap();
        let raw = super::super::array::build(&[Datum::Int4(1)], &arena).unwrap();
        let datum = Datum::Array {
            element: ArrElem::Int4,
            raw,
        };
        let length = super::super::exec::projected_row_len(&[datum]).unwrap();
        let encoded = arena.alloc_slice_with(length, |_| 0u8).unwrap();
        super::super::exec::encode_projected_into(&[datum], encoded).unwrap();
        let binding = Binding {
            kind: InputKind::ExplicitCast,
            start: 1,
            end: 8,
            type_oid: ColType::Array(ArrElem::Int4).oid(),
            type_mod: -1,
            collation: None,
            encoded,
        };
        crate::mem::guard::forbid_alloc(|| {
            assert_eq!(
                encode(&[binding, binding], &mut owner)
                    .unwrap_err()
                    .sqlstate,
                sqlstate::DATA_EXCEPTION
            );
            assert!(owner.is_empty());
            encode(&[binding], &mut owner).unwrap();
            for end in 1..owner.len() {
                assert!(decode(&owner.readable()[..end], &arena).is_err());
            }
        });
    }
}
