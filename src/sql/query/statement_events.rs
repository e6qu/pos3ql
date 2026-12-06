//! What a utility statement's attempts keep besides routine results: the
//! event trigger firings it stopped for, and the volatile built-in values its
//! table rewrites computed.
//!
//! A utility statement that needs the engine (a PL/pgSQL index key, a
//! PL/pgSQL default) rolls its attempt back and runs again. An event trigger
//! runs on the engine too, so the statement stops where PostgreSQL fires it
//! (`ddl_command_start` before the command, `table_rewrite` before each
//! table's rows are copied), the trigger runs, and later attempts pass that
//! point. A volatile built-in's value (`random()`, `clock_timestamp()`,
//! `gen_random_uuid()`) cannot be computed again identically, so a rewrite
//! keeps each value it computed, in evaluation order, and later attempts
//! read them: every row's value is computed once per statement.

use super::*;
use crate::mem::arena::{FrozenArenaSliceHandle, RetainedList};

/// An event trigger firing a statement stops for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventFiring {
    DdlCommandStart,
    TableRewrite { relation_oid: i32, reason: i32 },
}

#[derive(Clone, Copy)]
pub(super) struct EventFirings {
    /// The statement's owner fires the events its attempts stop for.
    armed: bool,
    /// Some `table_rewrite` trigger fires for this statement.
    rewrite_triggers: bool,
    /// Firings completed, in the order the attempts reach them.
    fired: u32,
    /// Firings the running attempt passed.
    next: u32,
    pending: Option<EventFiring>,
    /// Where the pending firing's sequence effects start.
    pending_replay: Option<super::super::sequence::StatementReplayStart>,
    /// Where each completed firing's sequence effects end: an attempt
    /// passing it replays the statement's own effects after them.
    replays: RetainedList<super::super::sequence::StatementReplayCursor>,
}

impl EventFirings {
    pub(super) const UNARMED: Self = Self {
        armed: false,
        rewrite_triggers: false,
        fired: 0,
        next: 0,
        pending: None,
        pending_replay: None,
        replays: RetainedList::new(),
    };
}

/// What reaching an event firing found.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FiringReached {
    /// No owner fires events at this point; the caller fires them itself.
    Unarmed,
    /// The firing ran in an earlier attempt, or no trigger fires for it.
    Done,
}

/// A kept volatile value: the call it answers, where the values computed
/// while evaluating its arguments end, and its encoded value.
#[derive(Clone, Copy)]
struct KeptVolatileValue {
    call: u64,
    end: u32,
    /// `None` while its arguments are evaluated.
    value: Option<FrozenArenaSliceHandle<u8>>,
}

pub(super) struct KeptVolatileValues {
    values: RetainedList<KeptVolatileValue>,
    next: usize,
}

impl KeptVolatileValues {
    pub(super) const fn new() -> Self {
        Self {
            values: RetainedList::new(),
            next: 0,
        }
    }

    /// Where the next value is read or kept.
    pub(super) fn position(&self) -> usize {
        self.next
    }

    pub(super) fn seek(&mut self, position: usize) {
        self.next = position;
    }

    /// These values, kept in `target`'s retained tail instead of `source`'s.
    pub(super) fn relocate(&self, source: &Arena, target: &Arena) -> Result<Self, SqlError> {
        let mut values = RetainedList::new();
        for index in 0..self.values.len() {
            let kept = self
                .values
                .get(source, index)
                .map_err(|_| kept_value_changed())?
                .ok_or_else(kept_value_changed)?;
            let value = match kept.value {
                Some(handle) => {
                    let bytes = source
                        .retained_slice(handle)
                        .map_err(|_| kept_value_changed())?;
                    let copy = target
                        .retain_slice_with(bytes.len(), |index| bytes[index])
                        .map_err(|_| kept_value_full())?;
                    Some(
                        target
                            .freeze_retained_slice(copy)
                            .map_err(|_| kept_value_changed())?,
                    )
                }
                None => None,
            };
            values
                .push(target, KeptVolatileValue { value, ..kept })
                .map_err(|_| kept_value_full())?;
        }
        Ok(Self {
            values,
            next: self.next,
        })
    }
}

fn kept_value_full() -> SqlError {
    sql_err!(
        sqlstate::PROGRAM_LIMIT_EXCEEDED,
        "kept volatile values exceed statement memory"
    )
}

fn kept_value_changed() -> SqlError {
    sql_err!(
        sqlstate::INTERNAL_ERROR,
        "a restarted statement evaluated different volatile calls"
    )
}

impl RoutineInvocationState {
    /// Makes the statement's attempts stop at each event firing for its
    /// owner to run; `rewrite_triggers` says whether any `table_rewrite`
    /// trigger fires for it.
    pub(crate) fn arm_event_firings(&self, rewrite_triggers: bool) {
        let mut events = self.events.get();
        events.armed = true;
        events.rewrite_triggers = rewrite_triggers;
        self.events.set(events);
    }

    /// The firing the last attempt stopped for, consumed.
    pub(crate) fn take_pending_event(&self) -> Option<EventFiring> {
        let mut events = self.events.get();
        let pending = events.pending.take();
        self.events.set(events);
        pending
    }

    /// Records that the pending firing ran; `rewrite_triggers` is read again,
    /// since a trigger body may have created or dropped one.
    pub(crate) fn complete_event(
        &self,
        arena: &Arena,
        scratch: &Arena,
        rewrite_triggers: bool,
    ) -> Result<(), SqlError> {
        self.require_arena(arena)?;
        let mut events = self.events.get();
        let replay =
            super::super::sequence::finish_replay_cursor(events.pending_replay.take(), scratch)?;
        events.replays.push(arena, replay).map_err(|_| {
            sql_err!(
                sqlstate::PROGRAM_LIMIT_EXCEEDED,
                "event trigger firings exceed statement memory"
            )
        })?;
        events.fired += 1;
        events.rewrite_triggers = rewrite_triggers;
        self.events.set(events);
        Ok(())
    }

    pub(super) fn begin_statement_events_attempt(&self) {
        let mut events = self.events.get();
        events.next = 0;
        events.pending = None;
        self.events.set(events);
    }
}

/// Whether the active statement's owner fires its event triggers where its
/// attempts stop for them.
pub(crate) fn event_firings_armed() -> bool {
    with_active_routine_invocations(|context| {
        context.is_some_and(|(calls, _)| calls.events.get().armed)
    })
}

/// The running attempt reaches `firing`: it passes a firing an earlier
/// attempt completed, and otherwise stops with the firing pending.
pub(crate) fn reach_event_firing(firing: EventFiring) -> Result<FiringReached, SqlError> {
    with_active_routine_invocations(|context| {
        let Some((calls, arena)) = context else {
            return Ok(FiringReached::Unarmed);
        };
        let mut events = calls.events.get();
        if !events.armed {
            return Ok(FiringReached::Unarmed);
        }
        if matches!(firing, EventFiring::TableRewrite { .. }) && !events.rewrite_triggers {
            return Ok(FiringReached::Done);
        }
        if events.next < events.fired {
            let replay = events
                .replays
                .get(arena, events.next as usize)
                .map_err(|_| inactive_pending_call())?
                .ok_or_else(inactive_pending_call)?;
            super::super::sequence::restore_replay_cursor(
                replay,
                super::super::sequence::ReplayInputPosition::KeepConsumed,
            )?;
            events.next += 1;
            calls.events.set(events);
            return Ok(FiringReached::Done);
        }
        events.pending = Some(firing);
        events.pending_replay = super::super::sequence::begin_replay_cursor()?;
        calls.events.set(events);
        Err(sql_err!(
            sqlstate::INTERNAL_ROUTINE_INVOCATION,
            "event trigger firing is pending"
        ))
    })
}

thread_local! {
    static KEEPING_VOLATILE_VALUES: Cell<bool> = const { Cell::new(false) };
}

/// Volatile built-in values computed while this scope is held are kept by
/// the active utility statement's log, until dropped.
pub(crate) struct KeepVolatileValues {
    previous: bool,
}

impl Drop for KeepVolatileValues {
    fn drop(&mut self) {
        KEEPING_VOLATILE_VALUES.with(|keeping| keeping.set(self.previous));
    }
}

pub(crate) fn keep_volatile_values() -> KeepVolatileValues {
    KeepVolatileValues {
        previous: KEEPING_VOLATILE_VALUES.with(|keeping| keeping.replace(true)),
    }
}

/// The value of a volatile built-in call no journal replays, identified by
/// `call`. Under [`keep_volatile_values`] in a utility statement's log, or in
/// a log that runs its statement again keeping them, an attempt reads the
/// value an earlier attempt kept at the same position; elsewhere the value
/// is computed, and a later restart of the expression runs the statement
/// again keeping its values (or is refused once a routine has run).
pub(crate) fn volatile_value<'a>(
    call: u64,
    arena: &'a Arena,
    evaluate: impl FnOnce() -> Result<Datum<'a>, SqlError>,
) -> Result<Datum<'a>, SqlError> {
    let keeping = KEEPING_VOLATILE_VALUES.with(Cell::get);
    let log = with_active_routine_invocations(|context| {
        context
            .filter(|(calls, _)| (keeping && calls.engine_calls_only) || calls.keeps_volatile.get())
            .map(|(calls, statement_arena)| {
                (
                    calls as *const RoutineInvocationState,
                    statement_arena as *const Arena,
                )
            })
    });
    let Some((calls, statement_arena)) = log else {
        record_statement_random()?;
        let value = evaluate()?;
        // Deferred engine calls have no value yet. Only a completed,
        // unsaved value makes a later expression restart unsafe.
        record_unowned_value();
        return Ok(value);
    };
    // The installing scope outlives this synchronous evaluation.
    let (calls, statement_arena) = unsafe { (&*calls, &*statement_arena) };
    let position = calls.volatile.borrow().next;
    let kept = calls
        .volatile
        .borrow()
        .values
        .get(statement_arena, position)
        .map_err(|_| kept_value_changed())?;
    match kept {
        Some(kept) if kept.call != call => return Err(kept_value_changed()),
        Some(KeptVolatileValue {
            end,
            value: Some(value),
            ..
        }) => {
            calls.volatile.borrow_mut().next = end as usize;
            let bytes = statement_arena
                .retained_slice(value)
                .map_err(|_| kept_value_changed())?;
            let bytes = arena
                .alloc_slice_copy(bytes)
                .map_err(|_| kept_value_full())?;
            return super::super::exec::decode_projected_col_record(bytes, 0, arena);
        }
        // An attempt stopped while evaluating this call's arguments: its
        // value and theirs are computed now.
        Some(_) => calls.volatile.borrow_mut().values.truncate(position),
        None if position != calls.volatile.borrow().values.len() => {
            return Err(kept_value_changed());
        }
        None => {}
    }
    // The value's place comes before the values its arguments compute, so
    // an attempt reading it skips theirs.
    {
        let mut volatile = calls.volatile.borrow_mut();
        volatile
            .values
            .push(
                statement_arena,
                KeptVolatileValue {
                    call,
                    end: 0,
                    value: None,
                },
            )
            .map_err(|_| kept_value_full())?;
        volatile.next = position + 1;
    }
    let value = evaluate()?;
    let length = super::super::exec::projected_row_len(&[value])?;
    let handle = statement_arena
        .retain_slice_with(length, |_| 0u8)
        .map_err(|_| kept_value_full())?;
    {
        let mut bytes = statement_arena
            .retained_slice_mut(handle)
            .map_err(|_| kept_value_changed())?;
        super::super::exec::encode_projected_into(&[value], &mut bytes)?;
    }
    let frozen = statement_arena
        .freeze_retained_slice(handle)
        .map_err(|_| kept_value_changed())?;
    let mut volatile = calls.volatile.borrow_mut();
    let end = u32::try_from(volatile.next).map_err(|_| kept_value_full())?;
    volatile
        .values
        .with_mut_slice(statement_arena, |entries| {
            entries[position] = KeptVolatileValue {
                call,
                end,
                value: Some(frozen),
            };
        })
        .map_err(|_| kept_value_changed())?;
    drop(volatile);
    Ok(value)
}
